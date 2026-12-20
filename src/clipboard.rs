//! 系统剪贴板读写（主控机这一侧）。
//!
//! 三家系统各用自带的命令行工具，避免引入原生绑定：macOS 的 `pbpaste`/`pbcopy`
//! 从 10.x 就一直在，Linux 用 `xclip`（Wayland 下也常装），Windows 用 PowerShell。

/// 读系统剪贴板；读不到（工具缺失、权限、空内容）返回 None。
pub fn read() -> Option<String> {
    #[cfg(target_os = "macos")]
    let (cmd, args): (&str, &[&str]) = ("pbpaste", &[]);
    #[cfg(target_os = "linux")]
    let (cmd, args): (&str, &[&str]) = ("xclip", &["-selection", "clipboard", "-o"]);
    #[cfg(target_os = "windows")]
    let (cmd, args): (&str, &[&str]) = ("powershell", &["-NoProfile", "-Command", "Get-Clipboard"]);

    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// 写系统剪贴板。
pub fn write(text: &str) -> bool {
    use std::io::Write as _;
    #[cfg(target_os = "macos")]
    let (cmd, args): (&str, &[&str]) = ("pbcopy", &[]);
    #[cfg(target_os = "linux")]
    let (cmd, args): (&str, &[&str]) = ("xclip", &["-selection", "clipboard"]);
    #[cfg(target_os = "windows")]
    let (cmd, args): (&str, &[&str]) = ("clip", &[]);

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
