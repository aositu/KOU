//! macOS 全局热键：KOU 不在前台时，⌘⇧V / ⌘⇧P 这些也能用。
//!
//! 参考软件也走 CGEventTap（"系统钩子"），区别是它连本机键鼠都拦下来转发；
//! 这里只做**只读监听**（kCGEventTapOptionListenOnly），一个键都不吞，
//! 别处的快捷键该怎么用还怎么用。
//!
//! 两个必须知道的约束：
//! 1. 需要「辅助功能」授权。没授权 CGEventTapCreate 返回 null，不能崩。
//! 2. 回调跑在主线程的 runloop 上，所以要装到 CFRunLoopGetMain()；
//!    回调里只做"识别 + 投递"，真正的动作丢回 winit 事件循环执行。
//!
//! 去重：KOU 在前台时一律跳过，交给应用内的 handle_hotkey，
//! 否则同一次按键会被处理两遍（比如全屏开了又关）。

use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

/// 能被全局热键触发的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalHotkey {
    Paste,
    Pause,
    Fullscreen,
    Immersive,
    Hud,
    Sidebar,
    Shot,
    Record,
}

type Handler = Arc<dyn Fn(GlobalHotkey) + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();
/// tap 的地址（保活用；不释放，进程退出由系统回收）。
static TAP: Mutex<Option<usize>> = Mutex::new(None);

const KCG_SESSION_EVENT_TAP: u32 = 1;
const KCG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const KCG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
const KCG_EVENT_KEY_DOWN: u32 = 10;
/// 键盘事件里的 keycode 字段（kCGKeyboardEventKeycode）。
const KCG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

const FLAG_SHIFT: u64 = 1 << 17;
const FLAG_CONTROL: u64 = 1 << 18;
const FLAG_OPTION: u64 = 1 << 19;
const FLAG_COMMAND: u64 = 1 << 20;

type TapCallback = extern "C" fn(i32, u32, *mut c_void, *mut c_void) -> *mut c_void;

extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: Option<TapCallback>,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    fn CFMachPortCreateRunLoopSource(
        alloc: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn AXIsProcessTrusted() -> bool;
    static kCFRunLoopCommonModes: *const c_void;
}

/// macOS 虚拟键码（跟 HID 键码不是一回事，这里只是监听用）。
fn hotkey_for(keycode: i64) -> Option<GlobalHotkey> {
    Some(match keycode {
        9 => GlobalHotkey::Paste,      // V
        35 => GlobalHotkey::Pause,     // P
        3 => GlobalHotkey::Fullscreen, // F
        34 => GlobalHotkey::Immersive, // I
        2 => GlobalHotkey::Hud,        // D
        11 => GlobalHotkey::Sidebar,   // B
        1 => GlobalHotkey::Shot,       // S
        15 => GlobalHotkey::Record,    // R
        _ => return None,
    })
}

/// 本应用是否是前台应用：是的话让应用内热键处理，避免一次按键触发两遍。
fn app_is_active() -> bool {
    use objc2_app_kit::NSApplication;
    match objc2::MainThreadMarker::new() {
        Some(mtm) => NSApplication::sharedApplication(mtm).isActive(),
        // 不在主线程就无法安全问 AppKit；保守起来当作"在前台"，不抢
        None => true,
    }
}

extern "C" fn tap_callback(_proxy: i32, _ty: u32, event: *mut c_void, _info: *mut c_void) -> *mut c_void {
    if event.is_null() {
        return event;
    }
    unsafe {
        let flags = CGEventGetFlags(event);
        let combo = flags & (FLAG_COMMAND | FLAG_SHIFT);
        let others = flags & (FLAG_CONTROL | FLAG_OPTION);
        if combo == (FLAG_COMMAND | FLAG_SHIFT) && others == 0 && !app_is_active() {
            let keycode = CGEventGetIntegerValueField(event, KCG_KEYBOARD_EVENT_KEYCODE);
            if let Some(hk) = hotkey_for(keycode) {
                if let Some(handler) = HANDLER.get() {
                    handler(hk);
                }
            }
        }
    }
    // 原样放行：只监听，不改写、不吞键
    event
}

/// 系统是否已给「辅助功能」授权。
pub fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// 打开系统设置的辅助功能页，让用户自己去勾。
pub fn open_accessibility_settings() {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

/// 安装（或重新启用）全局热键。必须在主线程、NSApp 起来之后调用。
pub fn install(handler: impl Fn(GlobalHotkey) + Send + Sync + 'static) -> Result<(), String> {
    if !trusted() {
        return Err("系统还没给「辅助功能」权限".into());
    }
    let _ = HANDLER.set(Arc::new(handler));
    let mut tap = TAP.lock().map_err(|_| "热键锁失效".to_string())?;
    if let Some(addr) = *tap {
        unsafe { CGEventTapEnable(addr as *mut c_void, true) };
        return Ok(());
    }
    unsafe {
        let port = CGEventTapCreate(
            KCG_SESSION_EVENT_TAP,
            KCG_HEAD_INSERT_EVENT_TAP,
            KCG_EVENT_TAP_OPTION_LISTEN_ONLY,
            1u64 << KCG_EVENT_KEY_DOWN,
            Some(tap_callback),
            std::ptr::null_mut(),
        );
        if port.is_null() {
            return Err("CGEventTapCreate 失败（可能权限被拒）".into());
        }
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
        if source.is_null() {
            return Err("创建 runloop source 失败".into());
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
        CGEventTapEnable(port, true);
        *tap = Some(port as usize);
    }
    log::info!("全局热键已开启（只监听，不吞键）");
    Ok(())
}

/// 开关：已经不装的情况下调用 enable(true) 没有意义，调用方需先 install。
pub fn set_enabled(on: bool) {
    if let Ok(tap) = TAP.lock() {
        if let Some(addr) = *tap {
            unsafe { CGEventTapEnable(addr as *mut c_void, on) };
            log::info!("全局热键：{}", if on { "开" } else { "关" });
        }
    }
}

/// 是否已经装上了 tap。
pub fn installed() -> bool {
    TAP.lock().map(|t| t.is_some()).unwrap_or(false)
}
