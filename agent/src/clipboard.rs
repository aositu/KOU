//! 系统剪贴板读写。
//!
//! macOS / Linux 走系统自带的命令行工具（`pbpaste`/`pbcopy`、`xclip`），不引原生绑定。
//! Windows 直接调 `user32` 的剪贴板 API：命令行工具那条路是坑——`clip.exe` 会按控制台
//! 代码页把中文转成 `?`，`powershell Get-Clipboard` 在管道重定向时又会把 UTF-8 字节按
//! CP437 解一遍（中文到手变成 `σêåµö»` 这种乱码），而且每次都要起一个几百毫秒的进程。
//! 直接读 `CF_UNICODETEXT` 既正确又快。

/// 读系统剪贴板；读不到（工具缺失、权限、空内容、被别的程序占着）返回 None。
pub fn read() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        win_clip::read()
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let (cmd, args): (&str, &[&str]) = ("pbpaste", &[]);
        #[cfg(target_os = "linux")]
        let (cmd, args): (&str, &[&str]) = ("xclip", &["-selection", "clipboard", "-o"]);

        let out = std::process::Command::new(cmd).args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

/// 写系统剪贴板。
pub fn write(text: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        win_clip::write(text)
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::io::Write as _;
        #[cfg(target_os = "macos")]
        let (cmd, args): (&str, &[&str]) = ("pbcopy", &[]);
        #[cfg(target_os = "linux")]
        let (cmd, args): (&str, &[&str]) = ("xclip", &["-selection", "clipboard"]);

        let Ok(mut child) = std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            if stdin.write_all(text.as_bytes()).is_err() {
                return false;
            }
        }
        child.wait().map(|s| s.success()).unwrap_or(false)
    }
}

/// Windows 剪贴板：直接 FFI 调 `user32!OpenClipboard` / `GetClipboardData(CF_UNICODETEXT)`。
#[cfg(target_os = "windows")]
mod win_clip {
    use std::ffi::c_void;
    use std::ptr;

    type Handle = *mut c_void;
    type Bool = i32;
    type Uint = u32;

    const CF_UNICODETEXT: Uint = 13;
    const GMEM_MOVEABLE: Uint = 0x0002;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: Handle) -> Bool;
        fn CloseClipboard() -> Bool;
        fn EmptyClipboard() -> Bool;
        fn GetClipboardData(format: Uint) -> Handle;
        fn SetClipboardData(format: Uint, mem: Handle) -> Handle;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: Uint, bytes: usize) -> Handle;
        fn GlobalFree(mem: Handle) -> Handle;
        fn GlobalLock(mem: Handle) -> *mut c_void;
        fn GlobalUnlock(mem: Handle) -> Bool;
        fn GlobalSize(mem: Handle) -> usize;
    }

    /// 剪贴板是全局独占资源，别的程序正开着时 `OpenClipboard` 会直接失败，
    /// 所以这里重试十几次（每次 20ms），而不是一次失败就当读不到。
    fn open() -> bool {
        for _ in 0..15 {
            unsafe {
                if OpenClipboard(ptr::null_mut()) != 0 {
                    return true;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    pub fn read() -> Option<String> {
        if !open() {
            return None;
        }
        let mut out = None;
        unsafe {
            let h = GetClipboardData(CF_UNICODETEXT);
            if !h.is_null() {
                let p = GlobalLock(h) as *const u16;
                if !p.is_null() {
                    let units = GlobalSize(h) / 2;
                    let mut v: Vec<u16> = Vec::with_capacity(units.min(1 << 24));
                    let mut i = 0usize;
                    while i < units {
                        let c = *p.add(i);
                        if c == 0 {
                            break;
                        }
                        v.push(c);
                        i += 1;
                    }
                    out = Some(String::from_utf16_lossy(&v));
                    GlobalUnlock(h);
                }
            }
            CloseClipboard();
        }
        out.filter(|s| !s.is_empty())
    }

    pub fn write(text: &str) -> bool {
        if !open() {
            return false;
        }
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * 2;
        unsafe {
            let _ = EmptyClipboard();
            let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if mem.is_null() {
                CloseClipboard();
                return false;
            }
            let dst = GlobalLock(mem) as *mut u16;
            if dst.is_null() {
                GlobalFree(mem);
                CloseClipboard();
                return false;
            }
            ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            GlobalUnlock(mem);
            if SetClipboardData(CF_UNICODETEXT, mem).is_null() {
                GlobalFree(mem);
                CloseClipboard();
                return false;
            }
            // SetClipboardData 成功后所有权归系统，不能再 free。
            CloseClipboard();
        }
        true
    }
}
