//! 被控机 agent 的会话层（主控这一侧）。
//!
//! 为什么需要它：KVM 卡只有"主控 → 被控机"的 HID 报文，物理上没有回传通道，中文也只能
//! 逐字符键码敲。被控机上跑一个几 MB 的小程序，双方走一条 TCP，就能做真正的双向剪贴板
//! （中文、emoji、大段文本都不丢），顺带为以后的文件传输/画面通道留了口子。
//!
//! 协议（一行一个 JSON，UTF-8）：
//!
//! ```text
//! 客户端 → 服务端  {"hello":{"token":"…","name":"DESKTOP-XXX","os":"windows"}}
//! 服务端 → 客户端  {"ok":true}                      或 {"ok":false,"error":"token"}
//! 服务端 → 客户端  {"cmd":"clip","text":"…"}         把主控剪贴板推进被控机
//! 服务端 → 客户端  {"cmd":"ping"}
//! 客户端 → 服务端  {"ev":"clip","text":"…"}          被控机剪贴板变了
//! 客户端 → 服务端  {"ev":"pong"}
//! ```
//!
//! 客户端程序是同一个 crate 的另一个 bin：`cargo build --release --bin kvm-agent`。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
use serde_json::{json, Value};

/// 默认监听端口。放在网页端口（7788）之后，避开常见冲突。
pub const AGENT_PORT: u16 = 7799;

/// 一台已连上的被控机。
#[derive(Clone, Debug, Default)]
pub struct PeerInfo {
    pub name: String,
    pub os: String,
    pub addr: String,
    pub since: f64,
    pub clips_in: u64,
    pub clips_out: u64,
}

/// 给 UI / 网页看的状态快照。
#[derive(Clone, Debug, Default)]
pub struct AgentInfo {
    pub on: bool,
    pub port: u16,
    pub auto_sync: bool,
    pub peers: Vec<PeerInfo>,
    pub last_from_target: String,
    pub error: Option<String>,
}

struct Peer {
    info: PeerInfo,
    tx: Sender<String>,
}

pub struct AgentHub {
    pub port: u16,
    pub token: String,
    pub auto_sync: AtomicBool,
    last_from_target: Mutex<String>,
    peers: Mutex<Vec<Peer>>,
    error: Mutex<Option<String>>,
    clips_in: AtomicU64,
    clips_out: AtomicU64,
    /// 上一次推给被控机的内容，用来避免"主控复制 → 推过去 → 被控机回报 → 又推回来"的回环。
    last_pushed: Mutex<String>,
}

impl AgentHub {
    pub fn new(token: String, port: u16, auto_sync: bool) -> Arc<Self> {
        Arc::new(Self {
            port,
            token,
            auto_sync: AtomicBool::new(auto_sync),
            last_from_target: Mutex::new(String::new()),
            peers: Mutex::new(Vec::new()),
            error: Mutex::new(None),
            clips_in: AtomicU64::new(0),
            clips_out: AtomicU64::new(0),
            last_pushed: Mutex::new(String::new()),
        })
    }

    pub fn set_auto_sync(&self, on: bool) {
        self.auto_sync.store(on, Ordering::Relaxed);
    }

    pub fn auto_sync(&self) -> bool {
        self.auto_sync.load(Ordering::Relaxed)
    }

    pub fn has_peer(&self) -> bool {
        self.peers.lock().map(|g| !g.is_empty()).unwrap_or(false)
    }

    pub fn info(&self) -> AgentInfo {
        let peers = self
            .peers
            .lock()
            .map(|g| g.iter().map(|p| p.info.clone()).collect())
            .unwrap_or_default();
        AgentInfo {
            on: self
                .error
                .lock()
                .map(|g| g.is_none())
                .unwrap_or(false),
            port: self.port,
            auto_sync: self.auto_sync(),
            peers,
            last_from_target: self.last_from_target.lock().map(|g| g.clone()).unwrap_or_default(),
            error: self.error.lock().ok().and_then(|g| g.clone()),
        }
    }

    /// 起监听线程。失败（端口占用）把原因记进 `error`，不阻塞调用方。
    pub fn start(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        std::thread::Builder::new()
            .name("kvm-agent-listen".into())
            .spawn(move || {
                let listener = match TcpListener::bind(("0.0.0.0", hub.port)) {
                    Ok(l) => l,
                    Err(e) => {
                        if let Ok(mut g) = hub.error.lock() {
                            *g = Some(format!("监听 {} 失败：{e}", hub.port));
                        }
                        return;
                    }
                };
                if let Ok(mut g) = hub.error.lock() {
                    *g = None;
                }
                for stream in listener.incoming().flatten() {
                    let hub = Arc::clone(&hub);
                    std::thread::Builder::new()
                        .name("kvm-agent-peer".into())
                        .spawn(move || hub.serve(stream))
                        .ok();
                }
            })
            .ok();
    }

    fn serve(self: Arc<Self>, stream: TcpStream) {
        let peer_addr = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "?".into());
        let _ = stream.set_nodelay(true);
        let Ok(read_half) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(read_half);

        // —— 第一行必须是 hello ——
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let hello = serde_json::from_str::<Value>(&line).ok();
        let field = hello.as_ref().and_then(|v| v.get("hello"));
        let (token, name, os) = match field {
            Some(h) => (
                h.get("token").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                h.get("name").and_then(|v| v.as_str()).unwrap_or("被控机").to_string(),
                h.get("os").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
            ),
            None => {
                let _ = writeln!(stream_writer(&stream), "{}", json!({"ok": false, "error": "hello"}));
                return;
            }
        };
        if token != self.token {
            let _ = writeln!(
                stream_writer(&stream),
                "{}",
                json!({"ok": false, "error": "token 不对"})
            );
            return;
        }
        {
            let mut w = stream_writer(&stream);
            if writeln!(w, "{}", json!({"ok": true, "port": self.port})).is_err() {
                return;
            }
            let _ = w.flush();
        }

        // —— 注册 ——
        let (tx, rx): (Sender<String>, Receiver<String>) = unbounded();
        let info = PeerInfo {
            name: name.clone(),
            os: os.clone(),
            addr: peer_addr.clone(),
            since: now(),
            clips_in: 0,
            clips_out: 0,
        };
        if let Ok(mut g) = self.peers.lock() {
            g.push(Peer {
                info: info.clone(),
                tx: tx.clone(),
            });
        }
        log::info!("被控机 agent 已连接：{name}（{os} · {peer_addr}）");

        // —— 发送线程：把队列里的命令写回去 ——
        let mut writer = stream_writer(&stream);
        let write_thread = std::thread::Builder::new()
            .name("kvm-agent-tx".into())
            .spawn(move || {
                for msg in rx {
                    if writeln!(writer, "{msg}").is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .ok();

        // —— 读循环 ——
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match msg.get("ev").and_then(|v| v.as_str()) {
                Some("clip") => {
                    let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if text.is_empty() {
                        continue;
                    }
                    self.clips_in.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut g) = self.last_from_target.lock() {
                        *g = text.to_string();
                    }
                    if let Ok(mut g) = self.last_pushed.lock() {
                        // 主控这边刚收到，就别再原样推回去
                        *g = text.to_string();
                    }
                    if self.auto_sync() {
                        crate::clipboard::write(text);
                    }
                    if let Ok(mut g) = self.peers.lock() {
                        if let Some(p) = g.iter_mut().find(|p| p.info.name == name) {
                            p.info.clips_in += 1;
                        }
                    }
                    log::info!("被控机剪贴板：收到 {} 字", text.chars().count());
                }
                Some("pong") => {}
                _ => {}
            }
        }

        // —— 下线 ——
        if let Ok(mut g) = self.peers.lock() {
            g.retain(|p| p.info.name != name || p.info.addr != peer_addr);
        }
        drop(tx);
        if let Some(t) = write_thread {
            let _ = t.join();
        }
        log::info!("被控机 agent 断开：{name}（{peer_addr}）");
    }

    /// 把文本推给所有已连接的被控机。返回成功入队的台数。
    pub fn push_clip(&self, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        if let Ok(mut g) = self.last_pushed.lock() {
            if *g == text {
                return 0;
            }
            *g = text.to_string();
        }
        let msg = json!({"cmd": "clip", "text": text}).to_string();
        let mut n = 0;
        if let Ok(mut g) = self.peers.lock() {
            for p in g.iter_mut() {
                if p.tx.send(msg.clone()).is_ok() {
                    p.info.clips_out += 1;
                    n += 1;
                }
            }
        }
        if n > 0 {
            self.clips_out.fetch_add(1, Ordering::Relaxed);
        }
        n
    }

    /// 主控剪贴板自动同步：轮询系统剪贴板，变化就推给被控机。
    pub fn spawn_auto_sync(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        std::thread::Builder::new()
            .name("kvm-agent-clipwatch".into())
            .spawn(move || {
                let mut last = String::new();
                let mut tick = 0u32;
                loop {
                    std::thread::sleep(Duration::from_millis(400));
                    tick = tick.wrapping_add(1);
                    if !hub.has_peer() {
                        continue;
                    }
                    // 每 15 秒给个心跳，尽早发现半开连接
                    if tick % 37 == 0 {
                        if let Ok(g) = hub.peers.lock() {
                            for p in g.iter() {
                                let _ = p.tx.send(json!({"cmd": "ping"}).to_string());
                            }
                        }
                    }
                    if !hub.auto_sync() {
                        continue;
                    }
                    let Some(text) = crate::clipboard::read() else {
                        continue;
                    };
                    if text.is_empty() || text == last {
                        continue;
                    }
                    last = text.clone();
                    // 被控机刚推上来的内容，别原样打回去
                    let skip = hub
                        .last_pushed
                        .lock()
                        .map(|g| *g == text)
                        .unwrap_or(false);
                    if skip {
                        continue;
                    }
                    hub.push_clip(&text);
                }
            })
            .ok();
    }
}

fn stream_writer(s: &TcpStream) -> TcpStream {
    s.try_clone().unwrap_or_else(|_| s.try_clone().expect("clone socket"))
}

fn now() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// 生成被控机上要运行的命令（UI/网页直接复制给用户）。
pub fn client_command(host: &str, port: u16, token: &str) -> String {
    format!("kvm-agent --host {host} --port {port} --token {token}")
}
