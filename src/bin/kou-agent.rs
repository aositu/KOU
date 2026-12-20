//! kou-agent —— 跑在**被控机**上的小客户端。
//!
//! 装上它，主控那边的剪贴板就能双向直通（中文、emoji、长文本都不丢），不需要浏览器中转页，
//! 也不受 HID 只能敲 ASCII 的限制。它只做一件事：连主控、同步剪贴板，不采集屏幕、不装服务。
//!
//! 用法：
//! ```text
//! kou-agent --host 192.168.1.10 --port 7799 --token <主控网页 token>
//! kou-agent --host … --token … --no-write      只收不写（排查用，内容打印到终端）
//! kou-agent --host … --token … --once          推一次本机剪贴板就退出
//! ```
//!
//! 编译：`cargo build --release --bin kou-agent`

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

fn hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return v.trim().to_string();
            }
        }
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "target".into())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |key: &str| -> Option<String> {
        args.iter()
            .position(|a| a == key)
            .and_then(|i| args.get(i + 1))
            .map(|s| s.trim().to_string())
    };
    let host = get("--host").unwrap_or_else(|| "127.0.0.1".into());
    let port = get("--port")
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(kou::agent::AGENT_PORT);
    let token = get("--token").unwrap_or_default();
    let name = get("--name").unwrap_or_else(hostname);
    let no_write = args.iter().any(|a| a == "--no-write");
    let once = args.iter().any(|a| a == "--once");
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");
    let allow_shell = args.iter().any(|a| a == "--allow-shell");
    let allow_fs = args.iter().any(|a| a == "--allow-fs");

    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "kou-agent —— 被控机剪贴板直通\n\n\
             {bin} --host <主控IP> --port {port} --token <token> [--name 本机名] [--no-write] [--once] [-q]\n\n\
             --no-write     只接收并打印，不写本机剪贴板（排查用）\n\
             --once         把本机剪贴板推一次就退出\n\
             --allow-shell  允许主控远程执行命令（默认关闭）\n\
             --allow-fs     允许主控收发文件（默认关闭）\n",
            bin = env!("CARGO_PKG_NAME"),
            port = kou::agent::AGENT_PORT
        );
        return;
    }
    if token.is_empty() {
        eprintln!("缺少 --token（就是主控网页地址里的 ?t=…）");
        std::process::exit(2);
    }

    if once {
        let _ = run_once(&host, port, &token, &name, no_write, true, quiet, allow_shell, allow_fs);
        return;
    }
    // 被控机常比主控先开机，连不上就等，别让用户手工反复敲命令
    let mut first = true;
    loop {
        let ok = run_once(
            &host, port, &token, &name, no_write, false, quiet && !first, allow_shell, allow_fs,
        );
        first = false;
        if !ok {
            if !quiet {
                eprintln!("3 秒后重连…（Ctrl+C 退出）");
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    }
}

/// 跑一次会话。返回 false 表示"值得重连"（网络断开），token 错误直接退出。
fn run_once(
    host: &str,
    port: u16,
    token: &str,
    name: &str,
    no_write: bool,
    once: bool,
    quiet: bool,
    allow_shell: bool,
    allow_fs: bool,
) -> bool {
    let addr = format!("{host}:{port}");
    let mut stream = match TcpStream::connect(&addr) {
        Ok(s) => s,
        Err(e) => {
            if !quiet {
                eprintln!("连不上主控 {addr}：{e}");
            }
            return false;
        }
    };
    let _ = stream.set_nodelay(true);
    let os = std::env::consts::OS;

    // —— 握手 ——
    if writeln!(
        stream,
        "{}",
        json!({"hello": {"token": token, "name": name, "os": os}})
    )
    .is_err()
    {
        // 主控刚重启、端口还没监听时会走到这里，属于"值得重连"，不能直接退出
        if !quiet {
            eprintln!("握手发送失败（主控可能刚重启），稍后重试");
        }
        return false;
    }
    let Ok(read_half) = stream.try_clone() else {
        eprintln!("socket clone 失败");
        return false;
    };
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        if !quiet {
            eprintln!("主控没回握手响应，稍后重试");
        }
        return false;
    }
    match serde_json::from_str::<Value>(&line) {
        Ok(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => {
            if !quiet {
                println!("已连上主控 {addr}（本机名 {name}）");
            }
        }
        Ok(v) => {
            eprintln!(
                "主控拒绝：{}",
                v.get("error").and_then(|e| e.as_str()).unwrap_or("未知原因")
            );
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("握手响应解析失败：{e}（{line}）");
            std::process::exit(1);
        }
    }

    // 本机剪贴板 → 主控：轮询（各系统没有统一的通知接口，400ms 够用且开销很小）
    let running = Arc::new(AtomicBool::new(true));
    let last_sent = Arc::new(Mutex::new(String::new()));
    let writer = Arc::new(Mutex::new(stream));
    {
        let running = Arc::clone(&running);
        let last_sent = Arc::clone(&last_sent);
        let writer = Arc::clone(&writer);
        std::thread::spawn(move || {
            if once {
                if let Some(text) = kou::clipboard::read() {
                    if !text.is_empty() {
                        let msg = json!({"ev": "clip", "text": text}).to_string();
                        if let Ok(mut w) = writer.lock() {
                            let _ = writeln!(w, "{msg}");
                            let _ = w.flush();
                        }
                        if !quiet {
                            println!("已推送本机剪贴板 {} 字", text.chars().count());
                        }
                    }
                }
                running.store(false, Ordering::Relaxed);
                return;
            }
            while running.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(400));
                let Some(text) = kou::clipboard::read() else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                let mut last = match last_sent.lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if *last == text {
                    continue;
                }
                *last = text.clone();
                let msg = json!({"ev": "clip", "text": text}).to_string();
                if let Ok(mut w) = writer.lock() {
                    if writeln!(w, "{msg}").is_err() || w.flush().is_err() {
                        break;
                    }
                }
                if !quiet {
                    println!("↑ 本机剪贴板 {} 字", text.chars().count());
                }
            }
        });
    }

    let file_rx: Arc<Mutex<HashMap<u64, (String, Vec<u8>)>>> = Arc::new(Mutex::new(HashMap::new()));

    // —— 主控 → 本机 ——
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match msg.get("cmd").and_then(|v| v.as_str()) {
            Some("clip") => {
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                // 记下来，避免本机剪贴板 watcher 又把同一份内容推回去
                if let Ok(mut g) = last_sent.lock() {
                    *g = text.to_string();
                }
                if no_write {
                    println!("↓ 收到 {} 字（--no-write）：{text}", text.chars().count());
                } else if kou::clipboard::write(text) {
                    if !quiet {
                        println!("↓ 已写入本机剪贴板 {} 字", text.chars().count());
                    }
                } else {
                    eprintln!("↓ 写本机剪贴板失败");
                }
            }
            Some("ping") => {
                send(&writer, json!({"ev": "pong"}));
            }
            Some("info") => {
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || {
                    let mut v = sys_info();
                    if let Some(o) = v.as_object_mut() {
                        o.insert("allow_shell".into(), json!(allow_shell));
                        o.insert("allow_fs".into(), json!(allow_fs));
                    }
                    send(&writer, v);
                });
            }
            Some("chat") => {
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if !text.is_empty() {
                    println!("【主控说】{text}");
                    send(&writer, json!({"ev": "chat", "text": format!("收到：{text}")}));
                }
            }
            Some("block") => {
                let on = msg.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                match set_block(on) {
                    Ok(()) => {
                        if !quiet {
                            println!("本机键鼠{}", if on { "已屏蔽" } else { "已恢复" });
                        }
                        send(&writer, json!({"ev": "chat", "text": format!("本机键鼠已{}", if on {"屏蔽"} else {"恢复"})}));
                    }
                    Err(e) => send(&writer, json!({"ev": "shell", "id": 0, "err": e, "done": true})),
                }
            }
            Some("shell") => {
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let cmdline = msg
                    .get("cmdline")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !allow_shell {
                    send(&writer, json!({"ev":"shell","id":id,"err":"被控机未开启 shell 权限，请用 --allow-shell 启动 kou-agent","done":true}));
                    continue;
                }
                if cmdline.trim().is_empty() {
                    continue;
                }
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || run_shell(id, &cmdline, writer));
            }
            Some("file_get") => {
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = msg
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !allow_fs {
                    send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":"被控机未开启文件权限，请用 --allow-fs 启动 kou-agent"}));
                    continue;
                }
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || send_file(id, &name, writer));
            }
            Some("file_put") => {
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = msg
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("file")
                    .to_string();
                let last = msg.get("last").and_then(|v| v.as_bool()).unwrap_or(false);
                let data = msg
                    .get("data")
                    .and_then(|v| v.as_str())
                    .map(|d| base64::engine::general_purpose::STANDARD.decode(d).unwrap_or_default())
                    .unwrap_or_default();
                if !allow_fs {
                    send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":"被控机未开启文件权限，请用 --allow-fs 启动 kou-agent"}));
                    continue;
                }
                let mut done = None;
                if let Ok(mut g) = file_rx.lock() {
                    let slot = g.entry(id).or_insert_with(|| (name.clone(), Vec::new()));
                    slot.1.extend_from_slice(&data);
                    if last {
                        done = g.remove(&id);
                    }
                }
                if let Some((name, bytes)) = done {
                    match write_incoming(id, &name, &bytes) {
                        Ok(path) => {
                            if !quiet {
                                println!("↓ 已保存 {path}（{} 字节）", bytes.len());
                            }
                            send(&writer, json!({"ev":"file_ack","id":id,"name":path,"bytes":bytes.len()}));
                        }
                        Err(e) => send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":e})),
                    }
                }
            }
            _ => {}
        }
    }
    running.store(false, Ordering::Relaxed);
    if !quiet {
        println!("连接已断开");
    }
    true
}

// ————————————————— 被控机能力（B 档） —————————————————

fn send(w: &Arc<Mutex<TcpStream>>, v: Value) {
    if let Ok(mut g) = w.lock() {
        let _ = writeln!(g, "{v}");
        let _ = g.flush();
    }
}

fn cmd_out(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
        .map(|o| {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            s
        })
        .unwrap_or_default()
}

fn os_version() -> String {
    if cfg!(windows) {
        cmd_out("cmd", &["/C", "ver"]).trim().to_string()
    } else if cfg!(target_os = "macos") {
        cmd_out("sw_vers", &["-productVersion"]).trim().to_string()
    } else {
        cmd_out("uname", &["-sr"]).trim().to_string()
    }
}

/// 已装输入法 / 键盘布局。用于诊断"被控机敲不出中文"这类问题。
fn ime_list() -> String {
    if cfg!(windows) {
        let raw = cmd_out("reg", &["query", "HKCU\\Keyboard Layout\\Preload"]);
        let mut names: Vec<String> = Vec::new();
        for line in raw.lines() {
            let Some(klid) = line.split_whitespace().last() else { continue };
            if klid.len() < 4 || !klid.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let lower = klid.to_ascii_lowercase();
            let label = match lower.as_str() {
                s if s.ends_with("0804") => "中文(简体)".to_string(),
                "e0080404" => "微软拼音".to_string(),
                "e0200804" => "搜狗拼音".to_string(),
                s if s.ends_with("0409") => "英语(美式)".to_string(),
                _ => lower.clone(),
            };
            names.push(label);
        }
        names.dedup();
        if names.is_empty() {
            "（未发现任何键盘布局，可能就是敲不出中文的原因）".into()
        } else {
            names.join(" / ")
        }
    } else if cfg!(target_os = "macos") {
        let raw = cmd_out("defaults", &["read", "-g", "AppleEnabledInputSources"]);
        let mut names = Vec::new();
        for line in raw.lines() {
            if let Some(i) = line.find("KeyboardLayout Name = ") {
                let rest = &line[i + 20..];
                let name: String = rest.chars().take_while(|c| *c != ';').collect();
                if !name.trim().is_empty() {
                    names.push(name.trim().to_string());
                }
            }
        }
        if names.is_empty() { "（未读取到）".into() } else { names.join(" / ") }
    } else {
        cmd_out("sh", &["-c", "echo $XMODIFIERS $GTK_IM_MODULE"]).trim().to_string()
    }
}

/// 第一块网卡 MAC，给主控发 WOL 魔术包用。
fn mac_addr() -> String {
    let raw = if cfg!(windows) {
        cmd_out("getmac", &["/fo", "csv", "/nh"])
    } else if cfg!(target_os = "macos") {
        cmd_out("ifconfig", &[])
    } else {
        cmd_out("ip", &["link"])
    };
    let bytes: Vec<char> = raw.chars().collect();
    let is_hex = |c: char| c.is_ascii_hexdigit();
    let sep = |c: char| c == ':' || c == '-';
    for i in 0..bytes.len().saturating_sub(16) {
        // 形如 xx:xx:xx:xx:xx:xx / xx-xx-xx-xx-xx-xx
        if (0..6).all(|k| is_hex(bytes[i + k * 3]) && is_hex(bytes[i + k * 3 + 1]) && (k == 5 || sep(bytes[i + k * 3 + 2]))) {
            let s: String = bytes[i..i + 17].iter().collect();
            let norm = s.replace('-', ":").to_ascii_lowercase();
            if norm != "00:00:00:00:00:00" && norm != "ff:ff:ff:ff:ff:ff" {
                return norm;
            }
        }
    }
    String::new()
}

fn sys_info() -> Value {
    json!({
        "ev": "info",
        "host": hostname(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "ver": os_version(),
        "ime": ime_list(),
        "mac": mac_addr(),
    })
}

#[cfg(windows)]
fn set_block(on: bool) -> Result<(), String> {
    #[link(name = "user32")]
    extern "system" {
        fn BlockInput(block: i32) -> i32;
    }
    let ok = unsafe { BlockInput(if on { 1 } else { 0 }) } != 0;
    if ok {
        Ok(())
    } else {
        Err("BlockInput 调用失败（Windows 需要管理员权限）".into())
    }
}

#[cfg(not(windows))]
fn set_block(_on: bool) -> Result<(), String> {
    Err("该平台不支持屏蔽本机键鼠（只有 Windows 有 BlockInput）".into())
}

fn run_shell(id: u64, cmdline: &str, w: Arc<Mutex<TcpStream>>) {
    let mut c = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", &format!("{cmdline} 2>&1")]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &format!("{cmdline} 2>&1")]);
        c
    };
    c.stdin(Stdio::null()).stdout(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(x) => x,
        Err(e) => {
            send(&w, json!({"ev":"shell","id":id,"err":format!("启动失败：{e}"),"done":true}));
            return;
        }
    };
    if let Some(out) = child.stdout.take() {
        let mut br = BufReader::new(out);
        let mut buf = String::new();
        loop {
            buf.clear();
            match br.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => send(&w, json!({"ev":"shell","id":id,"out":buf,"done":false})),
            }
        }
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    send(&w, json!({"ev":"shell","id":id,"out":"","done":true,"code":code}));
}

fn send_file(id: u64, name: &str, w: Arc<Mutex<TcpStream>>) {
    let bytes = match std::fs::read(name) {
        Ok(b) => b,
        Err(e) => {
            send(&w, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":format!("读取失败：{e}")}));
            return;
        }
    };
    let base = std::path::Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let chunk = 32 * 1024;
    let total = bytes.len().div_ceil(chunk).max(1);
    for (i, part) in bytes.chunks(chunk).enumerate() {
        let v = json!({
            "ev": "file",
            "id": id,
            "name": base,
            "seq": i,
            "total": total,
            "data": base64::engine::general_purpose::STANDARD.encode(part),
            "last": i + 1 == total,
        });
        send(&w, v);
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// 主控推来的文件落到本机：给了绝对路径就按路径写，否则落到 Downloads。
fn write_incoming(_id: u64, name: &str, bytes: &[u8]) -> Result<String, String> {
    let path = std::path::Path::new(name);
    let target = if path.is_absolute() && path.parent().is_some_and(|p| p.exists()) {
        path.to_path_buf()
    } else {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .map_err(|_| "找不到用户目录".to_string())?;
        let base = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "kou-file.bin".into());
        std::path::Path::new(&home).join("Downloads").join(base)
    };
    if let Some(dir) = target.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&target, bytes).map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
    Ok(target.to_string_lossy().to_string())
}
