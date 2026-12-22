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
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;

/// 默认端口，与主控 `crate::agent::AGENT_PORT` 保持一致。
pub const AGENT_PORT: u16 = 7799;

mod clipboard;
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

/// 让 Windows 控制台按 UTF-8 显示：默认代码页是 GBK，日志里的中文会全变成 `?`。
#[cfg(windows)]
fn fix_console_encoding() {
    extern "system" {
        fn SetConsoleOutputCP(cp: u32) -> i32;
        fn SetConsoleCP(cp: u32) -> i32;
    }
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
    }
}

#[cfg(not(windows))]
fn fix_console_encoding() {}

fn main() {
    fix_console_encoding();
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
        .unwrap_or(AGENT_PORT);
    let token = get("--token").unwrap_or_default();
    let name = get("--name").unwrap_or_else(hostname);
    let no_write = args.iter().any(|a| a == "--no-write");
    let once = args.iter().any(|a| a == "--once");
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");
    let allow_shell = args.iter().any(|a| a == "--allow-shell");
    let allow_fs = args.iter().any(|a| a == "--allow-fs");
    let allow_fix = args.iter().any(|a| a == "--allow-fix");

    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "kou-agent —— 被控机剪贴板直通\n\n\
             {bin} --host <主控IP> --port {port} --token <token> [--name 本机名] [--no-write] [--once] [-q]\n\n\
             --no-write     只接收并打印，不写本机剪贴板（排查用）\n\
             --once         把本机剪贴板推一次就退出\n\
             --allow-shell  允许主控远程执行命令（默认关闭）\n\
             --allow-fs     允许主控收发文件（默认关闭）\n\
             --allow-fix    允许主控修复本机输入法（改注册表，默认关闭）\n",
            bin = env!("CARGO_PKG_NAME"),
            port = AGENT_PORT
        );
        return;
    }
    if token.is_empty() {
        eprintln!("缺少 --token（就是主控网页地址里的 ?t=…）");
        std::process::exit(2);
    }

    if once {
        let _ = run_once(&host, port, &token, &name, no_write, true, quiet, allow_shell, allow_fs, allow_fix);
        return;
    }
    // 被控机常比主控先开机，连不上就等，别让用户手工反复敲命令
    let mut first = true;
    loop {
        let ok = run_once(
            &host, port, &token, &name, no_write, false, quiet && !first, allow_shell, allow_fs,
            allow_fix,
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
    allow_fix: bool,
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
                if let Some(text) = clipboard::read() {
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
                let Some(text) = clipboard::read() else {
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
                } else if clipboard::write(text) {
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
            Some("type") => {
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let enter = msg.get("enter").and_then(|v| v.as_bool()).unwrap_or(false);
                if !text.is_empty() {
                    let writer = Arc::clone(&writer);
                    std::thread::spawn(move || match type_unicode(&text, enter) {
                        Ok(()) => send(&writer, json!({"ev": "type", "ok": true, "chars": text.chars().count()})),
                        Err(e) => send(&writer, json!({"ev": "type", "ok": false, "err": e})),
                    });
                }
            }
            Some("ime_check") => {
                let lines = ime_diag();
                send(&writer, json!({"ev": "ime", "lines": lines, "fixed": false}));
            }
            Some("ime_fix") => {
                if !allow_fix {
                    send(&writer, json!({"ev":"ime","lines":["被控机未开启修复权限，请用 --allow-fix 启动 kou-agent"],"fixed":false}));
                    continue;
                }
                let lines = ime_fix();
                send(&writer, json!({"ev": "ime", "lines": lines, "fixed": true}));
            }
            Some("info") => {
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || {
                    let mut v = sys_info();
                    if let Some(o) = v.as_object_mut() {
                        o.insert("allow_shell".into(), json!(allow_shell));
                        o.insert("allow_fs".into(), json!(allow_fs));
                        o.insert("allow_fix".into(), json!(allow_fix));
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
            Some("ls") => {
                // 列目录：给主控一个能"点进去"的文件浏览器，而不是让人手打绝对路径
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !allow_fs {
                    send(&writer, json!({"ev":"ls","id":id,"path":path,"entries":[],"err":"被控机未开启文件权限，请用 --allow-fs 启动 kou-agent"}));
                    continue;
                }
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || send_ls(id, &path, writer));
            }
            Some("mkdir") => {
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let parent = msg.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !allow_fs {
                    send(&writer, json!({"ev":"mkdir","id":id,"ok":false,"err":"被控机未开启文件权限，请用 --allow-fs 启动 kou-agent"}));
                    continue;
                }
                let target = join_path(&parent, &name);
                let ok = std::fs::create_dir_all(&target).is_ok();
                if !ok {
                    eprintln!("新建文件夹失败：{target}");
                }
                send(&writer, json!({"ev":"mkdir","id":id,"ok":ok,"path":target}));
            }
            Some("rm") => {
                // 删除：文件直接删；目录只删空的，避免一条命令误删整棵树
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !allow_fs || path.trim().is_empty() {
                    send(&writer, json!({"ev":"rm","id":id,"ok":false,"err":"没有权限或路径为空"}));
                    continue;
                }
                let p = std::path::Path::new(&path);
                let res = if p.is_dir() {
                    std::fs::remove_dir(p).map_err(|e| format!("{e}（目录非空时请先清空）"))
                } else {
                    std::fs::remove_file(p).map_err(|e| e.to_string())
                };
                match &res {
                    Ok(()) => send(&writer, json!({"ev":"rm","id":id,"ok":true,"path":path})),
                    Err(e) => send(&writer, json!({"ev":"rm","id":id,"ok":false,"err":e,"path":path})),
                }
            }
            Some("rename") => {
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let new_name = msg.get("new_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !allow_fs || path.trim().is_empty() || new_name.trim().is_empty() {
                    send(&writer, json!({"ev":"rename","id":id,"ok":false,"err":"参数不全"}));
                    continue;
                }
                let src = std::path::Path::new(&path);
                let dst = src.with_file_name(&new_name);
                match std::fs::rename(src, &dst) {
                    Ok(()) => send(&writer, json!({"ev":"rename","id":id,"ok":true,"path":dst.to_string_lossy()})),
                    Err(e) => send(&writer, json!({"ev":"rename","id":id,"ok":false,"err":e.to_string()})),
                }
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
            Some("file_probe") => {
                // 续传探针：问被控机"这个文件已经收到多少了"。
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = msg
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("file")
                    .to_string();
                let size = msg.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                if !allow_fs {
                    send(&writer, json!({"ev":"file_probe","id":id,"name":name,"got":0,"complete":false,"err":"被控机未开启文件权限，请用 --allow-fs 启动 kou-agent"}));
                    continue;
                }
                match probe_upload(&name, size) {
                    Ok((got, complete)) => send(
                        &writer,
                        json!({"ev":"file_probe","id":id,"name":name,"got":got,"complete":complete,"size":size}),
                    ),
                    Err(e) => send(
                        &writer,
                        json!({"ev":"file_probe","id":id,"name":name,"got":0,"complete":false,"err":e}),
                    ),
                }
            }
            Some("file_put") => {
                let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = msg
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("file")
                    .to_string();
                let last = msg.get("last").and_then(|v| v.as_bool()).unwrap_or(false);
                // 带 offset 的片走"直写临时文件"路径，天然支持断点续传
                if let Some(off) = msg.get("offset").and_then(|v| v.as_u64()) {
                    let data = msg
                        .get("data")
                        .and_then(|v| v.as_str())
                        .map(|d| base64::engine::general_purpose::STANDARD.decode(d).unwrap_or_default())
                        .unwrap_or_default();
                    if !allow_fs {
                        send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":"被控机未开启文件权限，请用 --allow-fs 启动 kou-agent"}));
                        continue;
                    }
                    let target = match resolve_target(&name) {
                        Ok(t) => t,
                        Err(e) => {
                            send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":e}));
                            continue;
                        }
                    };
                    if let Some(dir) = target.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let part = part_path(&target);
                    match append_chunk(&part, off, &data) {
                        Err(e) => send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":e})),
                        Ok(written) => {
                            if last {
                                match finish_part(&part, &target) {
                                    Ok(path) => {
                                        if !quiet {
                                            println!("↓ 已保存 {path}（{written} 字节）");
                                        }
                                        send(&writer, json!({"ev":"file_ack","id":id,"name":path,"bytes":written}));
                                    }
                                    Err(e) => send(&writer, json!({"ev":"file","id":id,"name":name,"seq":0,"data":"","last":true,"err":e})),
                                }
                            } else {
                                // 中间片不用回包：主控自己算得到进度，省一半流量
                                let _ = written;
                            }
                        }
                    }
                    continue;
                }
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

/// 被控机侧"拼路径"：Windows 用反斜杠，其它用斜杠；目录已经以分隔符结尾就不再补。
fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    let sep = if dir.contains('\\') || dir.contains(':') { "\\" } else { "/" };
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// 被控机用户主目录（列目录的起点）。
fn home_dir() -> Option<String> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .filter(|s| !s.is_empty())
}

/// 把本地目录读成 JSON 条目列表回给主控。
fn send_ls(id: u64, path: &str, w: Arc<Mutex<TcpStream>>) {
    let path = if path.trim().is_empty() {
        home_dir().unwrap_or_else(|| ".".into())
    } else {
        path.to_string()
    };
    let rd = match std::fs::read_dir(&path) {
        Ok(r) => r,
        Err(e) => {
            send(
                &w,
                json!({"ev":"ls","id":id,"path":path,"entries":[],"err":format!("打不开目录：{e}")}),
            );
            return;
        }
    };
    let mut entries = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        let meta = ent.metadata().ok();
        let dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        entries.push(json!({"name": name, "dir": dir, "size": size}));
    }
    entries.sort_by(|a, b| {
        let ad = a["dir"].as_bool().unwrap_or(false);
        let bd = b["dir"].as_bool().unwrap_or(false);
        bd.cmp(&ad).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    let parent = std::path::Path::new(&path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|p| !p.is_empty());
    send(
        &w,
        json!({"ev":"ls","id":id,"path":path,"parent":parent,"entries":entries}),
    );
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
/// 收文件落到哪：绝对路径就按给定的写，否则落用户 Downloads。
fn resolve_target(name: &str) -> Result<std::path::PathBuf, String> {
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
    Ok(target)
}

/// 续传用的临时文件：目标名后加 .koupart（传完才改名成正式文件）。
fn part_path(target: &std::path::Path) -> std::path::PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(".koupart");
    std::path::PathBuf::from(s)
}

/// 把一片数据写到临时文件的 offset 位置；返回写完后临时文件的总长度。
fn append_chunk(part: &std::path::Path, off: u64, data: &[u8]) -> Result<u64, String> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(part)
        .map_err(|e| format!("打开临时文件 {} 失败：{e}", part.display()))?;
    let len = f
        .metadata()
        .map_err(|e| format!("读取临时文件长度失败：{e}"))?
        .len();
    if off > len {
        return Err(format!("续传点不一致：已有 {len} 字节，却要写第 {off} 字节"));
    }
    if off < len {
        // 重复片或半片：截掉这一段重写，保证幂等
        f.set_len(off).map_err(|e| format!("截断临时文件失败：{e}"))?;
    }
    f.seek(SeekFrom::Start(off))
        .map_err(|e| format!("定位写入点失败：{e}"))?;
    f.write_all(data).map_err(|e| format!("写入失败：{e}"))?;
    f.flush().map_err(|e| format!("刷盘失败：{e}"))?;
    Ok(off + data.len() as u64)
}

/// 收齐后把临时文件转正（Windows 上 rename 不能覆盖已存在文件，先删）。
fn finish_part(part: &std::path::Path, target: &std::path::Path) -> Result<String, String> {
    if target.exists() {
        let _ = std::fs::remove_file(target);
    }
    std::fs::rename(part, target)
        .map_err(|e| format!("改名 {} 失败：{e}", target.display()))?;
    Ok(target.to_string_lossy().to_string())
}

/// 续传探针：临时文件已收多少、目标是否已经完整存在。
fn probe_upload(name: &str, size: u64) -> Result<(u64, bool), String> {
    let target = resolve_target(name)?;
    let part = part_path(&target);
    let part_len = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let have = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    if have > 0 && (size == 0 || have == size) {
        return Ok((have, true));
    }
    let mut got = part_len;
    if size > 0 && got > size {
        let _ = std::fs::remove_file(&part);
        got = 0;
    }
    if got > 0 {
        println!("↺ 续传 {}：被控机已有 {got} 字节，从这里接着收", target.display());
    }
    Ok((got, false))
}

/// 老式整包写入（不带 offset 的调用还走这里）。
fn write_incoming(_id: u64, name: &str, bytes: &[u8]) -> Result<String, String> {
    let target = resolve_target(name)?;
    if let Some(dir) = target.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&target, bytes).map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
    Ok(target.to_string_lossy().to_string())
}

// ————————————————— 中文输入（不走输入法） —————————————————
//
// KVM 卡只能敲 HID 键码，中文必须依赖被控机自己的输入法；精简版 Windows 一旦删掉微软拼音
// 就彻底打不出中文。这里换个思路：让被控机上的 agent 直接把 Unicode 字符注入到前台窗口，
// 完全绕开输入法（Windows 用 SendInput + KEYEVENTF_UNICODE）。

#[cfg(windows)]
fn type_unicode(text: &str, enter: bool) -> Result<(), String> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }
    #[repr(C)]
    union InputU {
        ki: KeybdInput,
        mi: MouseInput,
    }
    #[repr(C)]
    struct Input {
        type_: u32,
        u: InputU,
    }
    #[link(name = "user32")]
    extern "system" {
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
    }
    const KEYEVENTF_UNICODE: u32 = 0x0004;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const INPUT_KEYBOARD: u32 = 1;

    fn mk(scan: u16, flags: u32) -> Input {
        Input {
            type_: INPUT_KEYBOARD,
            u: InputU {
                ki: KeybdInput {
                    w_vk: 0,
                    w_scan: scan,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        }
    }

    let mut units: Vec<u16> = text.encode_utf16().collect();
    if enter {
        units.push(0x000D);
    }
    // 分批发：一次贴太多字符，某些前台程序（比如浏览器地址栏）会丢
    for chunk in units.chunks(64) {
        let mut inputs: Vec<Input> = Vec::with_capacity(chunk.len() * 2);
        for &u in chunk {
            inputs.push(mk(u, KEYEVENTF_UNICODE));
            inputs.push(mk(u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
        let size = std::mem::size_of::<Input>() as i32;
        let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size) };
        if sent == 0 {
            return Err("SendInput 失败（可能被 UIPI/前台窗口权限挡住，试试点一下目标窗口）".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn type_unicode(text: &str, enter: bool) -> Result<(), String> {
    // macOS 上 osascript keystroke 需要"辅助功能"权限；有权限就能直接敲中文
    let mut script = format!(
        "tell application \"System Events\" to keystroke \"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    );
    if enter {
        script.push_str("\ntell application \"System Events\" to key code 36");
    }
    let out = Command::new("osascript").arg("-e").arg(&script).output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!(
            "osascript 失败：{}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Err(format!("跑不了 osascript：{e}")),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn type_unicode(text: &str, enter: bool) -> Result<(), String> {
    let mut t = text.to_string();
    if enter {
        t.push('\n');
    }
    let out = Command::new("xdotool")
        .args(["type", "--clearmodifiers", "--delay", "20", "--"])
        .arg(&t)
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!("xdotool 失败：{}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("没装 xdotool：{e}")),
    }
}

// ————————————————— 输入法体检 / 修复 —————————————————

#[cfg(windows)]
fn ime_diag() -> Vec<String> {
    let mut lines = Vec::new();
    let preload = cmd_out("reg", &["query", "HKCU\\Keyboard Layout\\Preload"]);
    let mut klids: Vec<String> = Vec::new();
    for line in preload.lines() {
        if let Some(k) = line.split_whitespace().last() {
            if k.len() >= 4 && k.chars().all(|c| c.is_ascii_hexdigit()) {
                klids.push(k.to_ascii_lowercase());
            }
        }
    }
    lines.push(format!(
        "键盘布局 Preload：{}",
        if klids.is_empty() { "（空）".into() } else { klids.join(" ") }
    ));
    let has_cn = klids.iter().any(|k| k.ends_with("0804") || k.starts_with("e0"));
    let has_pinyin = klids.iter().any(|k| k == "e0080404" || k.ends_with("0804"));
    lines.push(format!(
        "中文键盘布局：{}",
        if has_cn { "有" } else { "没有" }
    ));

    let chsime = "C:\\Windows\\System32\\InputMethod\\CHS\\ChsIME.exe";
    let has_file = std::path::Path::new(chsime).exists();
    lines.push(format!("微软拼音程序 ChsIME.exe：{}", if has_file { "在" } else { "缺失" }));

    let ctf = cmd_out("cmd", &["/C", "tasklist /FI \"IMAGENAME eq ctfmon.exe\" /NH"]);
    let ctf_on = ctf.to_lowercase().contains("ctfmon");
    lines.push(format!("ctfmon 输入法框架进程：{}", if ctf_on { "在跑" } else { "没跑" }));

    let lang = cmd_out(
        "powershell",
        &["-NoProfile", "-Command", "(Get-WinUserLanguageList).LanguageTag -join ','"],
    );
    let lang = lang.trim();
    lines.push(format!(
        "已装语言：{}",
        if lang.is_empty() { "（读不到）" } else { lang }
    ));

    // 结论
    let verdict = if !has_file {
        "结论：微软拼音的程序文件被精简掉了 → 键盘布局怎么修都没用，只能装第三方输入法，或让主控走「Unicode 直输」（本 agent 已支持，不需要输入法）".to_string()
    } else if !has_cn || !has_pinyin {
        "结论：程序文件在，但键盘布局没注册 → 可以一键修复（写 Preload + 启动 ctfmon）".to_string()
    } else if !ctf_on {
        "结论：布局和文件都在，但 ctfmon 没跑 → 启动它即可".to_string()
    } else {
        "结论：被控机输入法环境看起来是完整的，敲不出中文要查前台程序的输入法状态（Win+空格 切一下）".to_string()
    };
    lines.push(verdict);
    lines
}

#[cfg(windows)]
fn ime_fix() -> Vec<String> {
    let mut lines = ime_diag();
    let chsime = "C:\\Windows\\System32\\InputMethod\\CHS\\ChsIME.exe";
    if !std::path::Path::new(chsime).exists() {
        lines.push("修复：程序文件缺失，不做注册表修补（会把输入法切成一个不存在的项）".into());
        lines.push("修复：可试 DISM /Online /Add-Capability /CapabilityName:Language.IME.Pinyin~~~zh-CN~0.0.1.0（需联网或 ISO 源）".into());
        return lines;
    }
    // 找出空闲槽位，写入 00000804
    let preload = cmd_out("reg", &["query", "HKCU\\Keyboard Layout\\Preload"]);
    let mut used: Vec<u32> = Vec::new();
    for line in preload.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 3 {
            if let (Ok(k), Some(_)) = (f[1].parse::<u32>(), f.get(2)) {
                used.push(k);
            }
        }
    }
    let mut slot = 1u32;
    while used.contains(&slot) {
        slot += 1;
    }
    let add = cmd_out(
        "reg",
        &[
            "add",
            "HKCU\\Keyboard Layout\\Preload",
            "/v",
            &slot.to_string(),
            "/t",
            "REG_SZ",
            "/d",
            "00000804",
            "/f",
        ],
    );
    if add.to_lowercase().contains("error") || add.contains("错误") {
        lines.push(format!("修复：写注册表失败 → {}", add.trim()));
    } else {
        lines.push(format!("修复：已在 Preload 槽位 {slot} 写入 00000804（中文-美式键盘）"));
    }
    let _ = cmd_out("cmd", &["/C", "start \"\" ctfmon.exe"]);
    std::thread::sleep(Duration::from_millis(600));
    lines.push("修复：已尝试启动 ctfmon.exe".into());
    lines.push("下一步：在被控机上按 Win+空格 切到「中文(简体，中国)」，或注销重登让布局生效".into());
    lines
}

#[cfg(not(windows))]
fn ime_diag() -> Vec<String> {
    vec![
        format!("已装输入法：{}", ime_list()),
        "结论：输入法体检只对 Windows 有意义；非 Windows 请让主控用「Unicode 直输」".into(),
    ]
}

#[cfg(not(windows))]
fn ime_fix() -> Vec<String> {
    vec!["该平台不支持自动修复输入法".into()]
}
