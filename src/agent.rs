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
//!
//! 除了剪贴板，这条通道还承载「被控机能力」：
//! ```text
//! 服务端 → 客户端  {"cmd":"info"}                        要一份被控机自述
//! 客户端 → 服务端  {"ev":"info","host":"…","os":"…","ime":"…","mac":"…"}
//! 服务端 → 客户端  {"cmd":"chat","text":"…"}              文字聊天
//! 客户端 → 服务端  {"ev":"chat","text":"…"}               被控机回话
//! 服务端 → 客户端  {"cmd":"block","on":true}              阻止被控机的本机键鼠
//! 服务端 → 客户端  {"cmd":"shell","id":7,"cmdline":"dir"} 执行命令（需 --allow-shell）
//! 客户端 → 服务端  {"ev":"shell","id":7,"out":"…","done":false}
//! 服务端 → 客户端  {"cmd":"file_put","id":3,"name":"…","seq":0,"total":9,"data":"<b64>","last":false}
//! 服务端 → 客户端  {"cmd":"file_get","id":4,"name":"C:\\x.txt"}
//! 客户端 → 服务端  {"ev":"file","id":4,"name":"x.txt","seq":0,"data":"<b64>","last":true}
//! ```
//!
//! 客户端程序是同一个 crate 的另一个 bin：`cargo build --release --bin kou-agent`。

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

/// 被控机目录里的一个条目。
#[derive(Clone, Debug, Default)]
pub struct DirEntry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
}

/// 一次「列目录」的结果。
///
/// 参考 RustDesk 的 FileManager：远端不是让用户敲绝对路径，而是像本地资源管理器一样
/// 一层层点进去。主控只要给出 path，被控机回 path / parent / entries 三件套，
/// UI 就能画面包屑和"上一级"，永远不需要用户手打 `C:\Users\...`。
#[derive(Clone, Debug, Default)]
pub struct DirListing {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntry>,
    pub err: Option<String>,
    /// 请求 id：UI 用它判断这条回包是不是自己刚发的那次（避免旧回包覆盖新目录）。
    pub id: u64,
}

/// 续传探针回包：被控机上这个文件已经收到多少字节。
#[derive(Clone, Debug, Default)]
pub struct ProbeInfo {
    pub id: u64,
    pub name: String,
    pub got: u64,
    pub size: u64,
    pub complete: bool,
    pub err: Option<String>,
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

    // —— 被控机能力（B 档） ——
    /// 被控机自述（OS / 主机名 / 输入法 / MAC …）。
    target: Mutex<Option<Value>>,
    /// 聊天记录：(来自被控机?, 文本, 时间)。
    chat: Mutex<Vec<(bool, String, f64)>>,
    /// 正在接收的文件分片：id → (文件名, 数据)。
    file_rx: Mutex<std::collections::HashMap<u64, (String, Vec<u8>)>>,
    /// 最近收齐的一个文件。
    last_file: Mutex<Option<(String, Vec<u8>)>>,
    /// 终端输出（含命令回显与结束标记）。
    shell_out: Mutex<Vec<String>>,
    /// 是否已让被控机屏蔽本机输入。
    blocked: AtomicBool,
    /// 请求 id。
    next_id: AtomicU64,
    /// 输入法体检 / 修复输出。
    ime: Mutex<Vec<String>>,
    /// 最近一次「列目录」结果（被控机回包）。
    ls: Mutex<Option<DirListing>>,
    /// 正在接收的文件进度：(名字, 已完成片数, 总片数)。
    rx_progress: Mutex<Option<(String, u64, u64)>>,
    /// 最近一次续传探针结果（GUI 用它决定从哪个字节接着发）。
    probe: Mutex<Option<ProbeInfo>>,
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
            target: Mutex::new(None),
            chat: Mutex::new(Vec::new()),
            file_rx: Mutex::new(std::collections::HashMap::new()),
            last_file: Mutex::new(None),
            shell_out: Mutex::new(Vec::new()),
            blocked: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            ime: Mutex::new(Vec::new()),
            ls: Mutex::new(None),
            rx_progress: Mutex::new(None),
            probe: Mutex::new(None),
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
            .name("kou-agent-listen".into())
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
                        .name("kou-agent-peer".into())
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
            .name("kou-agent-tx".into())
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
                Some("info") => {
                    let mut v = msg.clone();
                    if let Some(o) = v.as_object_mut() {
                        o.remove("ev");
                    }
                    if let Ok(mut g) = self.target.lock() {
                        *g = Some(v);
                    }
                    log::info!("被控机自述已更新");
                }
                Some("chat") => {
                    let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if !text.is_empty() {
                        if let Ok(mut g) = self.chat.lock() {
                            g.push((true, text.to_string(), now()));
                            if g.len() > 200 {
                                g.remove(0);
                            }
                        }
                    }
                }
                Some("file") => {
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
                        .and_then(|d| {
                            use base64::Engine;
                            base64::engine::general_purpose::STANDARD.decode(d).ok()
                        })
                        .unwrap_or_default();
                    let seq = msg.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    let total = msg.get("total").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
                    if let Ok(mut g) = self.rx_progress.lock() {
                        *g = Some((name.clone(), seq + 1, total));
                    }
                    let mut done_payload = None;
                    if let Ok(mut g) = self.file_rx.lock() {
                        let slot = g.entry(id).or_insert_with(|| (name.clone(), Vec::new()));
                        slot.1.extend_from_slice(&data);
                        if last {
                            done_payload = g.remove(&id);
                        }
                    }
                    if let Some(p) = done_payload {
                        if let Ok(mut g) = self.rx_progress.lock() {
                            *g = None;
                        }
                        log::info!("收到被控机文件 {}（{} 字节）", p.0, p.1.len());
                        if let Ok(mut g) = self.last_file.lock() {
                            *g = Some(p);
                        }
                    }
                }
                Some("ime") => {
                    let fixed = msg.get("fixed").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Ok(mut g) = self.ime.lock() {
                        if fixed {
                            g.clear();
                        }
                        if let Some(arr) = msg.get("lines").and_then(|v| v.as_array()) {
                            for l in arr {
                                if let Some(t) = l.as_str() {
                                    g.push(t.to_string());
                                }
                            }
                        }
                        if g.len() > 60 {
                            let cut = g.len() - 60;
                            g.drain(0..cut);
                        }
                    }
                }
                Some("type") => {
                    let ok = msg.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(err) = msg.get("err").and_then(|v| v.as_str()) {
                        log::warn!("被控机 Unicode 直输失败：{err}");
                    } else if ok {
                        let n = msg.get("chars").and_then(|v| v.as_u64()).unwrap_or(0);
                        log::info!("被控机已直输 {n} 字");
                    }
                }
                Some("ls") => {
                    let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                    let path = msg
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let parent = msg
                        .get("parent")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let err = msg
                        .get("err")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let mut entries: Vec<DirEntry> = msg
                        .get("entries")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|e| DirEntry {
                                    name: e
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    dir: e.get("dir").and_then(|v| v.as_bool()).unwrap_or(false),
                                    size: e.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    entries.sort_by(|a, b| {
                        b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    });
                    if let Some(e) = &err {
                        log::warn!("被控机列目录失败：{e}");
                    }
                    if let Ok(mut g) = self.ls.lock() {
                        *g = Some(DirListing { path, parent, entries, err, id });
                    }
                }
                Some("file_probe") => {
                    let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                    let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let got = msg.get("got").and_then(|v| v.as_u64()).unwrap_or(0);
                    let size = msg.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                    let complete = msg.get("complete").and_then(|v| v.as_bool()).unwrap_or(false);
                    let err = msg.get("err").and_then(|v| v.as_str()).map(|s| s.to_string());
                    if let Some(e) = &err {
                        log::warn!("续传探针失败：{e}");
                    }
                    if let Ok(mut g) = self.probe.lock() {
                        *g = Some(ProbeInfo { id, name, got, size, complete, err });
                    }
                }
                Some("mkdir") => {
                    let ok = msg.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Ok(mut g) = self.shell_out.lock() {
                        g.push(if ok { "已新建文件夹".into() } else { "新建文件夹失败".into() });
                    }
                }
                Some("file_ack") => {
                    let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                    let bytes = msg.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                    if let Ok(mut g) = self.shell_out.lock() {
                        g.push(format!("文件已送达 {name}（{bytes} 字节）"));
                    }
                }
                Some("shell") => {
                    let out = msg.get("out").and_then(|v| v.as_str()).unwrap_or("");
                    let done = msg.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
                    let err = msg.get("err").and_then(|v| v.as_str());
                    if let Ok(mut g) = self.shell_out.lock() {
                        if let Some(e) = err {
                            g.push(format!("！{e}"));
                        } else if !out.is_empty() {
                            g.push(out.trim_end().to_string());
                        }
                        if done {
                            g.push("— 结束 —".into());
                        }
                        if g.len() > 2000 {
                            let cut = g.len() - 2000;
                            g.drain(0..cut);
                        }
                    }
                }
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

    /// 给所有 peer 广播一条命令，返回入队台数。
    fn send_all(&self, msg: String) -> usize {
        let mut n = 0;
        if let Ok(g) = self.peers.lock() {
            for p in g.iter() {
                if p.tx.send(msg.clone()).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }

    /// 让被控机把文本直接注入前台窗口（Windows SendInput Unicode，不依赖输入法）。
    pub fn type_text(&self, text: &str, enter: bool) -> usize {
        if text.is_empty() {
            return 0;
        }
        self.send_all(json!({"cmd": "type", "text": text, "enter": enter}).to_string())
    }

    /// 让被控机做一次输入法体检。
    pub fn ime_check(&self) -> usize {
        self.send_all(json!({"cmd": "ime_check"}).to_string())
    }

    /// 让被控机修复输入法（要 --allow-fix）。
    pub fn ime_fix(&self) -> usize {
        self.send_all(json!({"cmd": "ime_fix"}).to_string())
    }

    pub fn ime_lines(&self) -> Vec<String> {
        self.ime.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn request_info(&self) -> usize {
        self.send_all(json!({"cmd": "info"}).to_string())
    }

    pub fn target_info(&self) -> Option<Value> {
        self.target.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_block(&self, on: bool) -> usize {
        self.blocked.store(on, Ordering::Relaxed);
        self.send_all(json!({"cmd": "block", "on": on}).to_string())
    }

    pub fn blocked(&self) -> bool {
        self.blocked.load(Ordering::Relaxed)
    }

    pub fn send_chat(&self, text: &str) -> usize {
        if text.trim().is_empty() {
            return 0;
        }
        if let Ok(mut g) = self.chat.lock() {
            g.push((false, text.to_string(), now()));
            if g.len() > 200 {
                g.remove(0);
            }
        }
        self.send_all(json!({"cmd": "chat", "text": text}).to_string())
    }

    pub fn chat_log(&self) -> Vec<(bool, String, f64)> {
        self.chat.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn run_shell(&self, cmdline: &str) -> usize {
        if cmdline.trim().is_empty() {
            return 0;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.shell_out.lock() {
            g.push(format!("> {cmdline}"));
        }
        self.send_all(json!({"cmd": "shell", "id": id, "cmdline": cmdline}).to_string())
    }

    pub fn shell_lines(&self) -> Vec<String> {
        self.shell_out.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn clear_shell(&self) {
        if let Ok(mut g) = self.shell_out.lock() {
            g.clear();
        }
    }

    /// 把文件分片推给被控机（32 KB 一片，避免单行 JSON 过大）。
    pub fn push_file(&self, name: &str, data: &[u8]) -> usize {
        use base64::Engine;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let chunk = 32 * 1024;
        let total = data.len().div_ceil(chunk).max(1);
        let mut sent = 0;
        for (i, part) in data.chunks(chunk).enumerate() {
            let msg = json!({
                "cmd": "file_put",
                "id": id,
                "name": name,
                "seq": i,
                "total": total,
                "data": base64::engine::general_purpose::STANDARD.encode(part),
                "last": i + 1 == total,
            })
            .to_string();
            sent += self.send_all(msg);
            std::thread::sleep(Duration::from_millis(2));
        }
        log::info!("向被控机发送文件 {name}（{} 字节，{total} 片）", data.len());
        sent
    }

    pub fn request_file(&self, name: &str) -> usize {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send_all(json!({"cmd": "file_get", "id": id, "name": name}).to_string())
    }

    /// 原样透传一条命令给被控机（GUI 自己分片发送时要自己掌控 id/seq/进度）。
    pub fn send_value(&self, v: Value) -> usize {
        self.send_all(v.to_string())
    }

    /// 让被控机列一个目录。`path` 留空 → 被控机用户主目录（agent 自己兜底）。
    pub fn list_dir(&self, path: &str) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send_all(json!({"cmd": "ls", "id": id, "path": path}).to_string());
        id
    }

    /// 在被控机上新建文件夹（`parent` 下建 `name`）。
    pub fn make_dir(&self, parent: &str, name: &str) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send_all(
            json!({"cmd": "mkdir", "id": id, "path": parent, "name": name}).to_string(),
        );
        id
    }

    /// UI 读接收进度：(名字, 已完成片数, 总片数)。
    pub fn file_rx_progress(&self) -> Option<(String, u64, u64)> {
        self.rx_progress.lock().ok().and_then(|g| g.clone())
    }

    /// UI 读最近一次续传探针结果。
    pub fn upload_probe(&self) -> Option<ProbeInfo> {
        self.probe.lock().ok().and_then(|g| g.clone())
    }

    /// UI 读最近一次列目录结果。
    pub fn dir_listing(&self) -> Option<DirListing> {
        self.ls.lock().ok().and_then(|g| g.clone())
    }

    /// 看一眼最近收齐的文件（不取走），给 UI 显示名字和大小。
    pub fn peek_file(&self) -> Option<Value> {
        self.last_file.lock().ok().and_then(|g| {
            g.as_ref()
                .map(|(n, b)| json!({"name": n, "bytes": b.len()}))
        })
    }

    /// 取走最近收齐的文件（取走即清空）。
    pub fn take_file(&self) -> Option<(String, Vec<u8>)> {
        self.last_file.lock().ok().and_then(|mut g| g.take())
    }

    /// 主控剪贴板自动同步：轮询系统剪贴板，变化就推给被控机。
    pub fn spawn_auto_sync(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        std::thread::Builder::new()
            .name("kou-agent-clipwatch".into())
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
    format!("kou-agent --host {host} --port {port} --token {token}")
}
