//! kvm-agent —— 跑在**被控机**上的小客户端。
//!
//! 装上它，主控那边的剪贴板就能双向直通（中文、emoji、长文本都不丢），不需要浏览器中转页，
//! 也不受 HID 只能敲 ASCII 的限制。它只做一件事：连主控、同步剪贴板，不采集屏幕、不装服务。
//!
//! 用法：
//! ```text
//! kvm-agent --host 192.168.1.10 --port 7799 --token <主控网页 token>
//! kvm-agent --host … --token … --no-write      只收不写（排查用，内容打印到终端）
//! kvm-agent --host … --token … --once          推一次本机剪贴板就退出
//! ```
//!
//! 编译：`cargo build --release --bin kvm-agent`

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
        .unwrap_or(kvm_card_mini::agent::AGENT_PORT);
    let token = get("--token").unwrap_or_default();
    let name = get("--name").unwrap_or_else(hostname);
    let no_write = args.iter().any(|a| a == "--no-write");
    let once = args.iter().any(|a| a == "--once");
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");

    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "kvm-agent —— 被控机剪贴板直通\n\n\
             {bin} --host <主控IP> --port {port} --token <token> [--name 本机名] [--no-write] [--once] [-q]\n\n\
             --no-write  只接收并打印，不写本机剪贴板（排查用）\n\
             --once      把本机剪贴板推一次就退出\n",
            bin = env!("CARGO_PKG_NAME"),
            port = kvm_card_mini::agent::AGENT_PORT
        );
        return;
    }
    if token.is_empty() {
        eprintln!("缺少 --token（就是主控网页地址里的 ?t=…）");
        std::process::exit(2);
    }

    if once {
        let _ = run_once(&host, port, &token, &name, no_write, true, quiet);
        return;
    }
    // 被控机常比主控先开机，连不上就等，别让用户手工反复敲命令
    let mut first = true;
    loop {
        let ok = run_once(&host, port, &token, &name, no_write, false, quiet && !first);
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
        eprintln!("握手发送失败");
        std::process::exit(1);
    }
    let Ok(read_half) = stream.try_clone() else {
        eprintln!("socket clone 失败");
        return false;
    };
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        eprintln!("主控没回握手响应");
        std::process::exit(1);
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
                if let Some(text) = kvm_card_mini::clipboard::read() {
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
                let Some(text) = kvm_card_mini::clipboard::read() else {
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
                } else if kvm_card_mini::clipboard::write(text) {
                    if !quiet {
                        println!("↓ 已写入本机剪贴板 {} 字", text.chars().count());
                    }
                } else {
                    eprintln!("↓ 写本机剪贴板失败");
                }
            }
            Some("ping") => {
                if let Ok(mut w) = writer.lock() {
                    let _ = writeln!(w, "{}", json!({"ev": "pong"}));
                    let _ = w.flush();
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
