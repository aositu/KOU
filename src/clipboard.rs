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
    // Windows 上必须显式把 PowerShell 的输出编码钉成 UTF-8，否则中文会变成 `?`：
    // 默认走的是控制台代码页（中文系统是 GBK），拿到的是已经损坏的字节。
    #[cfg(target_os = "windows")]
    // 关键：不能靠 `[Console]::OutputEncoding`——管道被重定向时它并不稳定生效，
    // 实测会把 UTF-8 字节按 CP437 解一遍再编码，中文到手就成 `σêåµö»` 这种怪字符。
    // 这里直接把 UTF-8 字节写到标准输出流，绕开所有代码页。
    let (cmd, args): (&str, &[&str]) = (
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$t=Get-Clipboard -Raw; $b=[Text.Encoding]::UTF8.GetBytes($t); [Console]::OpenStandardOutput().Write($b,0,$b.Length)",
        ],
    );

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
    // `clip.exe` 按控制台代码页转码，中文会被替换成 `?`，所以 Win 上改走 PowerShell：
    // 标准输入按 UTF-8 读，直接喂给 Set-Clipboard。
    #[cfg(target_os = "windows")]
    // 同理：从标准输入流读原始字节，自己按 UTF-8 解码，不经过控制台代码页。
    let (cmd, args): (&str, &[&str]) = (
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$i=[Console]::OpenStandardInput(); $m=New-Object System.IO.MemoryStream; $i.CopyTo($m); Set-Clipboard -Value ([Text.Encoding]::UTF8.GetString($m.ToArray()))",
        ],
    );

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
