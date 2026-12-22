//! macOS 顶部菜单栏：给沉浸 / 全屏 / 侧栏这些"画面里没有入口"的功能留一条退路。
//!
//! 为什么需要它：沉浸模式会把顶栏、状态条、侧栏全部收掉，只剩画面。
//! 屏幕上没有可按的地方，只能记快捷键。macOS 的 app 菜单始终在，
//! 所以这里补一个原生菜单：视图 → 沉浸模式 / 全屏 / 设置侧栏。
//!
//! 点击不直接操作界面（菜单回调在 AppKit 的 runloop 里，碰不到 egui 状态），
//! 而是通过 `install` 传进来的闭包把动作丢回 winit 的事件队列。

use std::sync::{Arc, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, AllocAnyThread, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::{NSObject, NSString};

pub use crate::MenuAction;

type Handler = Arc<dyn Fn(MenuAction) + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();
/// 菜单项对 target 是弱引用（assign），必须自己保活，否则点一下就野指针。
static TARGET: OnceLock<Retained<MenuTarget>> = OnceLock::new();

struct TargetIvars {
    _private: (),
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "KOUMenuTarget"]
    #[ivars = TargetIvars]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(toggleImmersive:))]
        fn toggle_immersive(&self, _sender: Option<&AnyObject>) {
            fire(MenuAction::ToggleImmersive);
        }

        #[unsafe(method(toggleFullscreen:))]
        fn toggle_fullscreen(&self, _sender: Option<&AnyObject>) {
            fire(MenuAction::ToggleFullscreen);
        }

        #[unsafe(method(toggleSidebar:))]
        fn toggle_sidebar(&self, _sender: Option<&AnyObject>) {
            fire(MenuAction::ToggleSidebar);
        }

        #[unsafe(method(toWindow:))]
        fn to_window(&self, _sender: Option<&AnyObject>) {
            fire(MenuAction::ToWindow);
        }

        #[unsafe(method(toggleHud:))]
        fn toggle_hud(&self, _sender: Option<&AnyObject>) {
            fire(MenuAction::ToggleHud);
        }

        #[unsafe(method(toggleAlwaysOnTop:))]
        fn toggle_always_on_top(&self, _sender: Option<&AnyObject>) {
            fire(MenuAction::ToggleAlwaysOnTop);
        }
    }
);

impl MenuTarget {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(TargetIvars { _private: () });
        unsafe { msg_send![super(this), init] }
    }
}

fn fire(action: MenuAction) {
    if let Some(h) = HANDLER.get() {
        h(action);
    }
}

/// 安装菜单栏。只能在主线程、NSApp 起来之后调用（winit 的 resumed 里最合适）。
pub fn install(handler: impl Fn(MenuAction) + Send + Sync + 'static) {
    let _ = HANDLER.set(Arc::new(handler));
    let Some(mtm) = MainThreadMarker::new() else {
        log::warn!("菜单栏安装失败：不在主线程");
        return;
    };
    let target = TARGET.get_or_init(MenuTarget::new);
    let ns = |s: &str| NSString::from_str(s);

    unsafe {
        let app = NSApplication::sharedApplication(mtm);
        let main = NSMenu::new(mtm);

        // ---- 第一个菜单：应用名（保留标准的退出）----
        let app_item = NSMenuItem::new(mtm);
        let app_menu = NSMenu::new(mtm);
        app_item.setSubmenu(Some(&app_menu));
        let quit = NSMenuItem::new(mtm);
        quit.setTitle(&ns("退出 KOU"));
        quit.setAction(Some(sel!(terminate:)));
        app_menu.addItem(&quit);

        // ---- 视图 ----
        let view_item = NSMenuItem::new(mtm);
        view_item.setTitle(&ns("视图"));
        let view_menu = NSMenu::new(mtm);
        view_item.setSubmenu(Some(&view_menu));

        let add = |title: &str, action: objc2::runtime::Sel| {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&ns(title));
            item.setAction(Some(action));
            // 不设 key equivalent：应用内已经有全局热键，重复挂会被触发两次
            item.setTarget(Some(target.as_ref() as &AnyObject));
            view_menu.addItem(&item);
        };
        add("窗口（回普通窗口态）", sel!(toWindow:));
        add("沉浸模式（⌘⇧I）· 只剩画面", sel!(toggleImmersive:));
        add("全屏（⌘⇧F）", sel!(toggleFullscreen:));
        view_menu.addItem(&NSMenuItem::separatorItem(mtm));
        add("显示 / 隐藏设置侧栏（⌘⇧B）", sel!(toggleSidebar:));
        add("窗口置顶", sel!(toggleAlwaysOnTop:));
        add("帧率 / 画质 HUD（⌘⇧D）", sel!(toggleHud:));

        main.addItem(&app_item);
        main.addItem(&view_item);
        app.setMainMenu(Some(&main));
    }
    log::info!("macOS 菜单栏已安装：视图 → 窗口 / 沉浸 / 全屏 / 侧栏 / 画质 HUD");
}
