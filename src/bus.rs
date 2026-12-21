//! 本机总线：「持卡进程」（核心服务）与各入口（GUI / `--web` / `--mcp`）之间的通道。
//!
//! 起因：hidapi 对设备的占用是**独占**的。同一时刻两个进程各自
//! `hid_open_path`，第二个必然拿到 `0xE00002C5 exclusive access`，
//! 于是「GUI 开着就不能开网页」。
//!
//! 解决：只让一个进程碰硬件。`--core` 启动后独占 HID + 采集卡，
//! 客户端连本机 unix socket，把「发包 / 订阅状态 / 收帧」当成普通请求发过去。
//!
//! 协议（双向）：
//!   * 客户端 →核心服务：一行一个 JSON，`{"cmd":"packet","hex":"..","urgent":true}`
//!   *核心服务→ 客户端：`[u8 type][u32 长度][负载]`，type = b'J' 状态 JSON / b'F' 视频帧
//!
//! 帧用未压缩 RGBA 直传（本机 socket，省一次编解码；1080p30 约 240MB/s，
//! unix socket 扛得住），这样 GUI 拿到的画面和直连采集卡一模一样，录像不带 JPEG 味。

use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, Sender};
use serde_json::{json, Value};

use crate::config::Config;
use crate::protocol::{PACKET_LEN, StatusReport, SwitchReport};
use crate::record::Recorder;
use crate::usb::{DeviceEntry, RecordInfo, Shared, UsbService};
use crate::video::{self, Frame, VideoShared, VideoLink};

type Notify = Arc<dyn Fn() + Send + Sync>;

pub const MSG_JSON: u8 = b'J';
pub const MSG_FRAME: u8 = b'F';

///核心服务的 socket 路径：跟配置文件放同一个目录。
pub fn socket_path() -> PathBuf {
    Config::path()
        .parent()
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir())
        .join("core.sock")
}

fn frame_msg_owned(payload: Vec<u8>) -> Arc<Vec<u8>> {
    let mut buf = Vec::with_capacity(payload.len() + 5);
    buf.push(MSG_FRAME);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(&payload);
    Arc::new(buf)
}

fn json_msg(v: &Value) -> Arc<Vec<u8>> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    let mut buf = Vec::with_capacity(body.len() + 5);
    buf.push(MSG_JSON);
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    Arc::new(buf)
}

// ---------------------------------------------------------------- 服务端

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
    /// 不推帧（只要状态/控制）
    None,
    /// 未压缩 RGBA：跟直连采集卡一模一样，给本机 GUI / 录像用
    Raw,
    /// JPEG：给网页/远程之类带宽敏感的客户端
    Jpeg,
}

struct ClientHandle {
    id: u64,
    tx: Sender<Arc<Vec<u8>>>,
    codec: Mutex<Codec>,
}

struct Hub {
    service: Arc<UsbService>,
    shared: Arc<Shared>,
    video: Mutex<Option<Arc<VideoShared>>>,
    clients: Mutex<Vec<ClientHandle>>,
    next_client: AtomicU64,
    started: Instant,
    quit: std::sync::atomic::AtomicBool,
    /// 网页监听归核心服务持有：桌面窗口关了，浏览器照样能进。
    web: Mutex<Option<crate::web::WebHandle>>,
    web_err: Mutex<Option<String>>,
    /// 录制归核心服务持有：GUI 关了、网页发起的，都照样录。
    rec_state: Arc<Mutex<RecState>>,
    /// 最近一帧的尺寸（录制启动时要用）
    last_size: Mutex<Option<(usize, usize)>>,
    /// 录制命令入口（GUI / 网页拿的是这个句柄，不直接碰 Recorder）
    rec_tx: Sender<RecMsg>,
    /// 换分辨率：给采集监督线程发"重开采集 + 想要的尺寸"
    vid_tx: Mutex<Option<Sender<Option<(u32, u32)>>>>,
    /// 换采集设备：给采集监督线程发设备名（空串 = 回到自动挑采集卡）
    dev_tx: Mutex<Option<Sender<String>>>,
    /// 当前真正在采的设备名（给状态快照用，GUI 显示"正在用哪台"）
    video_dev: Arc<Mutex<Option<String>>>,
    /// 被控机 agent 会话（TCP 7799，双向剪贴板）
    agent: Arc<crate::agent::AgentHub>,
}

/// 录制控制句柄：GUI / 网页只发命令，编码器在核心服务里。
#[derive(Clone)]
pub struct RecordCtl {
    tx: Sender<RecMsg>,
}

impl RecordCtl {
    pub fn start(&self) -> bool {
        self.tx.send(RecMsg::Cmd(RecCmd::Start)).is_ok()
    }

    pub fn stop(&self) -> bool {
        self.tx.send(RecMsg::Cmd(RecCmd::Stop)).is_ok()
    }
}

#[derive(Clone, Copy, Debug)]
enum RecCmd {
    Start,
    Stop,
}

/// 录制状态：**只放可跨线程的数据**，Recorder 本身归专用线程所有
/// （AVAssetWriter 那堆 Objective-C 对象不是 Send）。
struct RecState {
    phase: RecPhase,
    started: Option<Instant>,
    path: Option<String>,
    frames: u64,
    dropped: u64,
    audio: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecPhase {
    Idle,
    Recording,
    Finalizing,
}

impl Default for RecState {
    fn default() -> Self {
        Self {
            phase: RecPhase::Idle,
            started: None,
            path: None,
            frames: 0,
            dropped: 0,
            audio: false,
            error: None,
        }
    }
}

/// 发给录制线程的消息：命令与帧走同一条通道，顺序天然一致。
enum RecMsg {
    Cmd(RecCmd),
    Frame(Arc<Frame>),
}

fn push_handle(h: &ClientHandle, msg: Arc<Vec<u8>>) {
    // 慢客户端积压时丢新帧（画面本来就要的是"最新"，丢哪一帧无所谓），
    // 这样单个卡住的网页不会把核心服务的内存吃掉。
    let _ = h.tx.try_send(msg);
}

fn broadcast(hub: &Hub, msg: Arc<Vec<u8>>) {
    if let Ok(list) = hub.clients.lock() {
        for h in list.iter() {
            push_handle(h, Arc::clone(&msg));
        }
    }
}

fn snapshot(hub: &Hub) -> Value {
    let shared = &hub.shared;
    let mcu = shared.status();
    let sw = shared.switch();
    let devices: Vec<Value> = shared
        .devices()
        .iter()
        .map(|d| {
            json!({
                "path": d.path,
                "interface": d.interface,
                "serial": d.serial,
                "manufacturer": d.manufacturer,
                "product": d.product,
            })
        })
        .collect();
    let mut log: Vec<String> = shared.log_lines();
    if log.len() > 60 {
        log.drain(..log.len() - 60);
    }
    let (format, frames, fps) = hub
        .video
        .lock()
        .ok()
        .and_then(|v| v.clone())
        .map(|v| {
            (
                v.format(),
                v.frames.load(Ordering::Relaxed),
                v.fps.load(Ordering::Relaxed),
            )
        })
        .unwrap_or((None, 0, 0));
    let video_dev = hub
        .video_dev
        .lock()
        .ok()
        .and_then(|g| g.clone());
    json!({
        "ev": "status",
        "connected": shared.is_connected(),
        "packets": shared.packets_sent(),
        "error": shared.last_error(),
        "log": log,
        "devices": devices,
        "mcu": mcu.map(|s| json!({"leds": s.leds, "flags": s.flags, "led_auto": s.led_auto})),
        "switch": sw.map(|s| json!({"power": s.power, "dir": s.direction_target, "enabled": s.enabled})),
        "video": {"format": format, "frames": frames, "fps": fps, "device": video_dev},
        "web": web_snapshot(hub),
        "record": record_snapshot(hub),
        "agent": agent_snapshot(hub),
        "uptime": hub.started.elapsed().as_secs(),
    })
}

fn agent_snapshot(hub: &Hub) -> Value {
    let a = hub.agent.info();
    json!({
        "on": a.on,
        "port": a.port,
        "auto_sync": a.auto_sync,
        "last_from_target": a.last_from_target,
        "error": a.error,
        "blocked": hub.agent.blocked(),
        "target": hub.agent.target_info(),
        "chat": hub.agent.chat_log().iter().map(|(from, t, at)| json!({
            "from_target": from, "text": t, "at": format!("{:.1}", at)
        })).collect::<Vec<_>>(),
        "shell": hub.agent.shell_lines(),
        "ime": hub.agent.ime_lines(),
        "file": hub.agent.peek_file(),
        "rx": hub.agent.file_rx_progress().map(|(name, got, total)| json!({
            "name": name, "got": got, "total": total
        })),
        "probe": hub.agent.upload_probe().map(|p| json!({
            "id": p.id, "name": p.name, "got": p.got, "size": p.size,
            "complete": p.complete, "err": p.err
        })),
        "ls": hub.agent.dir_listing().map(|d| json!({
            "path": d.path,
            "parent": d.parent,
            "err": d.err,
            "id": d.id,
            "entries": d.entries.iter().map(|e| json!({
                "name": e.name, "dir": e.dir, "size": e.size
            })).collect::<Vec<_>>(),
        })),
        "peers": a.peers.iter().map(|p| json!({
            "name": p.name, "os": p.os, "addr": p.addr,
            "clips_in": p.clips_in, "clips_out": p.clips_out,
        })).collect::<Vec<_>>(),
    })
}

fn web_snapshot(hub: &Hub) -> Value {
    let err = hub.web_err.lock().ok().and_then(|g| g.clone());
    match hub.web.lock() {
        Ok(g) => match g.as_ref() {
            Some(h) => json!({
                "on": true,
                "port": h.port,
                "url": h.url(),
                "active": h.active(),
                "error": err,
            }),
            None => json!({"on": false, "port": 0, "url": "", "active": false, "error": err}),
        },
        Err(_) => json!({"on": false, "port": 0, "url": "", "active": false, "error": err}),
    }
}

/// 按配置对齐网页监听状态：配置说开就开、说关就关。
/// 换端口/换绑定地址走同一条路（先停后起），避免两份监听打架。
fn sync_web(hub: &Hub) {
    // 先停旧的（把 handle 取出锁再 drop，别在持锁时 join 线程）
    let old = hub.web.lock().ok().and_then(|mut g| g.take());
    drop(old);
    if let Ok(mut e) = hub.web_err.lock() {
        *e = None;
    }

    let cfg = Config::load();
    if !cfg.web_enabled {
        hub.shared.set_web_info(None);
        return;
    }
    let opts = crate::web::WebOptions {
        host: cfg.web_bind().to_string(),
        port: cfg.web_port,
        token: cfg.web_token.clone(),
    };
    match crate::web::start(
        Arc::clone(&hub.shared),
        crate::web::WebDevice::Core(Arc::clone(&hub.service)),
        opts,
        Some(hub.record_ctl()),
        hub.vid_tx.lock().ok().and_then(|g| g.clone()),
        Some(Arc::clone(&hub.agent)),
        hub.video.lock().ok().and_then(|g| g.clone()),
    ) {
        Ok(h) => {
            let url = h.url();
            hub.shared.log(format!("浏览器访问已开启：{url}"));
            hub.shared.set_web_info(Some(crate::usb::WebInfo {
                on: true,
                port: h.port,
                url,
                error: None,
            }));
            if let Ok(mut slot) = hub.web.lock() {
                *slot = Some(h);
            }
        }
        Err(e) => {
            let msg = format!("{e:#}");
            hub.shared.log(format!("浏览器访问未开启：{msg}"));
            hub.shared.set_web_info(Some(crate::usb::WebInfo {
                on: false,
                port: cfg.web_port,
                url: String::new(),
                error: Some(msg.clone()),
            }));
            if let Ok(mut slot) = hub.web_err.lock() {
                *slot = Some(msg);
            }
        }
    }
}

fn record_snapshot(hub: &Hub) -> Value {
    let Ok(g) = hub.rec_state.lock() else {
        return json!({"state": "idle", "elapsed": 0.0, "frames": 0, "dropped": 0, "path": "", "audio": false, "error": null});
    };
    let state = match g.phase {
        RecPhase::Idle => "idle",
        RecPhase::Recording => "recording",
        RecPhase::Finalizing => "finalizing",
    };
    let elapsed = g
        .started
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    json!({
        "state": state,
        "elapsed": elapsed,
        "frames": g.frames,
        "dropped": g.dropped,
        "path": g.path.clone().unwrap_or_default(),
        "audio": g.audio,
        "error": g.error.clone(),
    })
}

/// 把一拍录制状态写回 Shared（GUI / 网页都从这里读）。
fn publish_record(hub: &Hub) {
    let v = record_snapshot(hub);
    hub.shared.set_record_info(Some(RecordInfo {
        state: v["state"].as_str().unwrap_or("idle").to_string(),
        elapsed: v["elapsed"].as_f64().unwrap_or(0.0),
        frames: v["frames"].as_u64().unwrap_or(0),
        dropped: v["dropped"].as_u64().unwrap_or(0),
        path: v["path"].as_str().unwrap_or("").to_string(),
        audio: v["audio"].as_bool().unwrap_or(false),
        error: v["error"].as_str().map(|s| s.to_string()),
    }));
}

/// 让当前线程的 CFRunLoop 转一小会儿。
///
/// 为什么需要：AVAssetWriter 的落盘回调跑在**创建它的线程**的 runloop 上。
/// GUI 里录制恰好发生在 winit 主线程（有 runloop），所以一直正常；
/// 搬到核心服务的专用线程后没有 runloop，写盘回调永远不执行，
/// 像素缓冲池（默认 6 个）拿完就卡死在 CVPixelBufferPoolCreatePixelBuffer。
#[cfg(target_os = "macos")]
fn spin_runloop(secs: f64) {
    use std::ffi::c_void;
    extern "C" {
        fn CFRunLoopGetCurrent() -> *mut c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after: bool) -> i32;
        static kCFRunLoopDefaultMode: *const c_void;
    }
    unsafe {
        let _ = CFRunLoopGetCurrent();
        let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, secs, true);
    }
}

#[cfg(not(target_os = "macos"))]
fn spin_runloop(_secs: f64) {}

/// 录制线程：独占 Recorder，收命令也收帧。
///
/// 为什么单独一线程：AVAssetWriter/AVAssetWriterInput 不是 Send，
/// 不能塞进 Arc<Hub> 跨线程共享；而 finish() 会阻塞上百毫秒，也不能放帧泵上。
fn rec_thread(hub: Arc<Hub>, rx: crossbeam_channel::Receiver<RecMsg>) {
    let mut rec: Option<Recorder> = None;
    let mut last_seq = 0u64;
    let mut err_logged = false;

    for msg in rx {
        // 每处理一条消息转一下 runloop，让写盘回调有机会跑
        spin_runloop(0.001);
        match msg {
            RecMsg::Cmd(RecCmd::Start) => {
                if rec.is_some() {
                    hub.shared.log("已经在录制中（同一台设备只允许一个录制会话）");
                    continue;
                }
                let size = hub.last_size.lock().ok().and_then(|g| *g);
                let Some((width, height)) = size else {
                    hub.shared.log("还没收到画面，录不了");
                    if let Ok(mut g) = hub.rec_state.lock() {
                        g.error = Some("还没收到画面".into());
                    }
                    publish_record(&hub);
                    broadcast(&hub, json_msg(&snapshot(&hub)));
                    continue;
                };
                let cfg = Config::load();
                if let Some(free) = crate::config::free_space_gb(&cfg.record_dir) {
                    if free < 0.2 {
                        let msg = format!("磁盘剩余 {free:.2} GB，低于 200MB，拒绝开始录制");
                        hub.shared.log(msg.clone());
                        if let Ok(mut g) = hub.rec_state.lock() {
                            g.error = Some(msg);
                        }
                        publish_record(&hub);
                        broadcast(&hub, json_msg(&snapshot(&hub)));
                        continue;
                    }
                    if free < 2.0 {
                        hub.shared.log(format!("磁盘剩余 {free:.1} GB，建议清理"));
                    }
                }
                match Recorder::start(
                    &cfg.record_dir,
                    width,
                    height,
                    cfg.record_fps,
                    cfg.record_mbps,
                    cfg.record_audio,
                ) {
                    Ok(r) => {
                        let path = r.path().display().to_string();
                        if let Some(note) = r.audio_note() {
                            hub.shared.log(format!("音频：{note}"));
                        }
                        hub.shared.log(format!(
                            "开始录制：{path}（{width}x{height}，{}fps，{}Mbps）",
                            cfg.record_fps, cfg.record_mbps
                        ));
                        rec = Some(r);
                        last_seq = 0;
                        err_logged = false;
                        if let Ok(mut g) = hub.rec_state.lock() {
                            g.phase = RecPhase::Recording;
                            g.started = Some(Instant::now());
                            g.path = Some(path);
                            g.frames = 0;
                            g.dropped = 0;
                            g.audio = cfg.record_audio;
                            g.error = None;
                        }
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        hub.shared.log(format!("录制启动失败：{msg}"));
                        if let Ok(mut g) = hub.rec_state.lock() {
                            g.error = Some(msg);
                        }
                    }
                }
                publish_record(&hub);
                broadcast(&hub, json_msg(&snapshot(&hub)));
            }
            RecMsg::Cmd(RecCmd::Stop) => {
                let Some(r) = rec.take() else { continue };
                let frames = r.frames();
                let dropped = r.dropped();
                let path_hint = r.path().display().to_string();
                if let Ok(mut g) = hub.rec_state.lock() {
                    g.phase = RecPhase::Finalizing;
                    g.started = None;
                }
                publish_record(&hub);
                match r.finish() {
                    Ok(path) => {
                        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        hub.shared.log(format!(
                            "录制完成：{}（{:.1} MB，{frames} 帧，丢 {dropped} 帧）",
                            path.display(),
                            size as f64 / 1_048_576.0
                        ));
                        if let Ok(mut g) = hub.rec_state.lock() {
                            g.phase = RecPhase::Idle;
                            g.path = Some(path.display().to_string());
                            g.error = None;
                        }
                        broadcast(
                            &hub,
                            json_msg(&json!({
                                "ev": "record_done",
                                "ok": true,
                                "path": path.display().to_string(),
                                "bytes": size,
                                "frames": frames,
                                "dropped": dropped,
                            })),
                        );
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        hub.shared.log(format!("录制收尾失败（{path_hint}）：{msg}"));
                        if let Ok(mut g) = hub.rec_state.lock() {
                            g.phase = RecPhase::Idle;
                            g.error = Some(msg.clone());
                        }
                        broadcast(
                            &hub,
                            json_msg(&json!({"ev": "record_done", "ok": false, "error": msg})),
                        );
                    }
                }
                publish_record(&hub);
                broadcast(&hub, json_msg(&snapshot(&hub)));
            }
            RecMsg::Frame(frame) => {
                let Some(r) = rec.as_mut() else { continue };
                if frame.seq == last_seq {
                    continue;
                }
                last_seq = frame.seq;
                let res = r.push(&frame);
                if !matches!(res, Ok(true)) && !err_logged {
                    // 写入器一旦失败，后面每一帧都会被拒；只记一次真实原因。
                    if let Some(d) = r.error_detail() {
                        err_logged = true;
                        log::error!("录制写入失败：{d}");
                        hub.shared.log(format!("录制写入失败：{d}"));
                    }
                }
                if let Ok(mut g) = hub.rec_state.lock() {
                    g.frames = r.frames();
                    g.dropped = r.dropped();
                }
                if let Err(e) = res {
                    let msg = format!("{e:#}");
                    hub.shared.log(format!("录制出错：{msg}，已中止"));
                    if let Some(r) = rec.take() {
                        r.abort();
                    }
                    if let Ok(mut g) = hub.rec_state.lock() {
                        g.phase = RecPhase::Idle;
                        g.started = None;
                        g.error = Some(msg);
                    }
                    publish_record(&hub);
                    broadcast(&hub, json_msg(&snapshot(&hub)));
                }
            }
        }
    }
    // 通道关闭（核心服务退出）：把正在录的收尾掉
    if let Some(r) = rec {
        let _ = r.finish();
    }
}

fn decode_packet(v: &Value) -> Option<[u8; PACKET_LEN]> {
    let hex = v.get("hex")?.as_str()?;
    if hex.len() != PACKET_LEN * 2 {
        return None;
    }
    let mut out = [0u8; PACKET_LEN];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn handle_client(stream: UnixStream, hub: Arc<Hub>) {
    let id = hub.next_client.fetch_add(1, Ordering::Relaxed);
    let (out_tx, out_rx) = bounded::<Arc<Vec<u8>>>(8);
    let Ok(wstream) = stream.try_clone() else {
        return;
    };
    thread::Builder::new()
        .name(format!("kvm-bus-w{id}"))
        .spawn(move || {
            let mut w = BufWriter::new(wstream);
            for msg in out_rx {
                if w.write_all(&msg).is_err() {
                    break;
                }
                let _ = w.flush();
            }
        })
        .ok();

    if let Ok(mut list) = hub.clients.lock() {
        list.push(ClientHandle {
            id,
            tx: out_tx.clone(),
            codec: Mutex::new(Codec::None),
        });
    }
    log::info!("总线：客户端 #{id} 接入（当前 {} 个）", client_count(&hub));
    // 先把当前状态推一份，客户端不用等下一秒。
    let _ = out_tx.send(json_msg(&snapshot(&hub)));

    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v["cmd"].as_str().unwrap_or("") {
            "packet" | "urgent" => {
                if let Some(p) = decode_packet(&v) {
                    let urgent = v["urgent"].as_bool().unwrap_or(v["cmd"] == "urgent");
                    if urgent {
                        hub.service.send_urgent(p);
                    } else {
                        hub.service.send(p);
                    }
                }
            }
            "connect" => hub.service.set_connect(v["on"].as_bool().unwrap_or(true)),
            "refresh" => hub.service.refresh_devices(),
            "switch" => hub.service.query_switch(),
            "status" => {
                let _ = out_tx.send(json_msg(&snapshot(&hub)));
            }
            "frames" => {
                let codec = match v["codec"].as_str().unwrap_or("raw") {
                    "none" => Codec::None,
                    "jpeg" => Codec::Jpeg,
                    _ => Codec::Raw,
                };
                if let Ok(list) = hub.clients.lock() {
                    for c in list.iter() {
                        if c.id == id {
                            if let Ok(mut slot) = c.codec.lock() {
                                *slot = codec;
                            }
                        }
                    }
                }
            }
            "agent" => {
                let action = v["action"].as_str().unwrap_or("status");
                let reply = match action {
                    "status" => json!({"ok": true, "agent": agent_snapshot(&hub)}),
                    "push" => {
                        // 把主控剪贴板（或指定 text）直接推给被控机 agent
                        let text = v["text"]
                            .as_str()
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| crate::clipboard::read().unwrap_or_default());
                        if text.is_empty() {
                            json!({"ok": false, "error": "剪贴板是空的"})
                        } else {
                            let n = hub.agent.push_clip(&text);
                            json!({"ok": n > 0, "peers": n, "chars": text.chars().count()})
                        }
                    }
                    "pull" => {
                        // 取被控机最近一次上报的剪贴板，写进主控系统剪贴板
                        let text = hub.agent.info().last_from_target;
                        if text.is_empty() {
                            json!({"ok": false, "error": "被控机还没上报过剪贴板"})
                        } else {
                            let wrote = crate::clipboard::write(&text);
                            json!({"ok": true, "chars": text.chars().count(), "wrote_system_clipboard": wrote})
                        }
                    }
                    "auto" => {
                        let on = v["on"].as_bool().unwrap_or(true);
                        hub.agent.set_auto_sync(on);
                        json!({"ok": true, "auto_sync": on})
                    }
                    "info" => json!({"ok": hub.agent.request_info() > 0}),
                    "type" => {
                        let text = v["text"].as_str().unwrap_or("");
                        let enter = v["enter"].as_bool().unwrap_or(false);
                        let n = hub.agent.type_text(text, enter);
                        json!({"ok": n > 0, "chars": text.chars().count()})
                    }
                    "ime_check" => json!({"ok": hub.agent.ime_check() > 0}),
                    "ime_fix" => json!({"ok": hub.agent.ime_fix() > 0}),
                    "block" => {
                        let on = v["on"].as_bool().unwrap_or(false);
                        json!({"ok": hub.agent.set_block(on) > 0, "blocked": on})
                    }
                    "chat" => {
                        let text = v["text"].as_str().unwrap_or("");
                        let n = hub.agent.send_chat(text);
                        json!({"ok": n > 0, "peers": n})
                    }
                    "shell" => {
                        let cmdline = v["cmdline"].as_str().unwrap_or("");
                        let n = hub.agent.run_shell(cmdline);
                        json!({"ok": n > 0, "peers": n})
                    }
                    "shell_clear" => {
                        hub.agent.clear_shell();
                        json!({"ok": true})
                    }
                    "file_put" => {
                        // GUI/网页把本地文件读成 base64 传进来，这里转字节再分片
                        use base64::Engine;
                        let name = v["name"].as_str().unwrap_or("file");
                        let data = v["data"].as_str().and_then(|d| {
                            base64::engine::general_purpose::STANDARD.decode(d).ok()
                        });
                        match data {
                            Some(bytes) => {
                                let n = hub.agent.push_file(name, &bytes);
                                json!({"ok": n > 0, "bytes": bytes.len(), "peers": n})
                            }
                            None => json!({"ok": false, "error": "文件内容解码失败"}),
                        }
                    }
                    "file_get" => {
                        let name = v["name"].as_str().unwrap_or("");
                        let n = hub.agent.request_file(name);
                        json!({"ok": n > 0, "peers": n})
                    }
                    "raw" => {
                        // GUI 自己分片（自己掌控 id/seq/进度）时走这里。
                        // sub 是给被控机的完整报文（自带 cmd），必须原样透传；
                        // 只有没写 sub、直接把字段铺在外层时才需要剥掉总线自己的 cmd/action。
                        let m = match v.get("sub") {
                            Some(sub) => sub.clone(),
                            None => {
                                let mut m = v.clone();
                                if let Some(o) = m.as_object_mut() {
                                    o.remove("cmd");
                                    o.remove("action");
                                }
                                m
                            }
                        };
                        let n = hub.agent.send_value(m);
                        json!({"ok": n > 0, "peers": n})
                    }
                    "rm" => {
                        let path = v["path"].as_str().unwrap_or("");
                        let id = hub.agent.send_value(json!({"cmd": "rm", "id": 0, "path": path}));
                        json!({"ok": id > 0})
                    }
                    "rename" => {
                        let path = v["path"].as_str().unwrap_or("");
                        let new_name = v["new_name"].as_str().unwrap_or("");
                        let n = hub.agent.send_value(json!({
                            "cmd": "rename", "id": 0, "path": path, "new_name": new_name
                        }));
                        json!({"ok": n > 0})
                    }
                    "ls" => {
                        let path = v["path"].as_str().unwrap_or("");
                        let id = hub.agent.list_dir(path);
                        json!({"ok": true, "id": id})
                    }
                    "mkdir" => {
                        let parent = v["path"].as_str().unwrap_or("");
                        let name = v["name"].as_str().unwrap_or("新建文件夹");
                        let id = hub.agent.make_dir(parent, name);
                        json!({"ok": true, "id": id})
                    }
                    "file_take" => {
                        let dir = v["dir"].as_str().unwrap_or("").to_string();
                        // 给了完整目标路径（"另存为…"对话框返回的）就按那个名字落盘
                        let want_path = v["path"].as_str().map(|s| s.to_string());
                        match hub.agent.take_file() {
                            Some((name, bytes)) => {
                                let got = bytes.len();
                                let dest = if let Some(p) = want_path {
                                    Some(std::path::PathBuf::from(p))
                                } else if dir.is_empty() {
                                    None
                                } else {
                                    Some(std::path::Path::new(&dir).join(&name))
                                };
                                let saved = match dest {
                                    Some(p) => {
                                        if let Some(parent) = p.parent() {
                                            let _ = std::fs::create_dir_all(parent);
                                        }
                                        std::fs::write(&p, &bytes)
                                            .ok()
                                            .map(|_| p.to_string_lossy().to_string())
                                    }
                                    None => None,
                                };
                                json!({"ok": true, "name": name, "bytes": got, "saved": saved})
                            }
                            None => json!({"ok": false, "error": "还没有收齐的文件"}),
                        }
                    }
                    other => json!({"ok": false, "error": format!("不认识的 agent action：{other}")}),
                };
                let _ = out_tx.send(json_msg(&reply));
                let _ = out_tx.send(json_msg(&snapshot(&hub)));
            }
        "video" => {
                // 换分辨率："" / "auto" 表示回到自动挑最高档
                let want = match v["res"].as_str().unwrap_or("") {
                    "" | "auto" => None,
                    s => video::parse_size(s),
                };
                if let Ok(g) = hub.vid_tx.lock() {
                    if let Some(tx) = g.as_ref() {
                        let _ = tx.send(want);
                    }
                }
                // 换采集设备：带了 device 字段就重开采集（"" = 自动挑采集卡）
                if let Some(dev) = v.get("device").and_then(|d| d.as_str()) {
                    let dev = dev.trim().to_string();
                    if let Ok(g) = hub.dev_tx.lock() {
                        if let Some(tx) = g.as_ref() {
                            let _ = tx.send(dev.clone());
                        }
                    }
                    hub.shared.log(format!(
                        "切换采集设备：{}",
                        if dev.is_empty() { "自动（优先采集卡）".into() } else { dev }
                    ));
                }
                let _ = out_tx.send(json_msg(&snapshot(&hub)));
            }
            "record" => {
                let action = v["action"].as_str().unwrap_or("stop");
                let cmd = if action == "start" { RecCmd::Start } else { RecCmd::Stop };
                let _ = hub.rec_tx.send(RecMsg::Cmd(cmd));
            }
            "web" => {
                match v["action"].as_str().unwrap_or("restart") {
                    "stop" => {
                        let old = hub.web.lock().ok().and_then(|mut g| g.take());
                        drop(old);
                        hub.shared.set_web_info(None);
                        hub.shared.log("浏览器访问已关闭");
                    }
                    // start / restart：都按配置文件对齐（GUI 先存配置再发这条）
                    _ => sync_web(&hub),
                }
                let _ = out_tx.send(json_msg(&snapshot(&hub)));
            }
            "shutdown" => {
                hub.service.shutdown();
            }
            "quit" => {
                hub.quit.store(true, Ordering::Relaxed);
                break;
            }
            "stop" => break,
            _ => {}
        }
    }
    if let Ok(mut list) = hub.clients.lock() {
        list.retain(|c| c.id != id);
    }
    log::info!("总线：客户端 #{id} 断开（剩 {} 个）", client_count(&hub));
}

fn client_count(hub: &Hub) -> usize {
    hub.clients.lock().map(|l| l.len()).unwrap_or(0)
}

/// RGBA → JPEG（给网页/远程客户端，省一个数量级的带宽）。
fn encode_jpeg(frame: &Frame, quality: u8) -> Option<Vec<u8>> {
    use image::codecs::jpeg::JpegEncoder;
    use image::{ExtendedColorType, ImageEncoder};
    let mut rgb = Vec::with_capacity(frame.width * frame.height * 3);
    for px in frame.rgba.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .write_image(
            &rgb,
            frame.width as u32,
            frame.height as u32,
            ExtendedColorType::Rgb8,
        )
        .ok()?;
    Some(out)
}

/// 起采集卡：配置里指定的那台优先，其次疑似 UVC 采集卡，最后才退到任何一台。
///
/// 以前的写法是「配置没指定就取第一台」，而 macOS 枚举摄像头时第一台几乎总是
/// MacBook 内置相机 —— 于是核心服务抓了一路笔记本摄像头当被控机画面，看起来
/// 就是「采集不到画面」。这里按优先级排好序再逐台尝试打开。
fn start_camera(
    cfg: &Config,
    notify: Notify,
    dev_out: Option<&Mutex<Option<String>>>,
) -> Option<VideoLink> {
    let cams = video::list_cameras().ok()?;
    if cams.is_empty() {
        log::warn!("核心服务：系统里没有枚举到任何摄像头/采集卡");
        return None;
    }
    let mut order: Vec<video::CameraEntry> = Vec::new();
    let mut push = |c: &video::CameraEntry| {
        if !order.iter().any(|x| x.display() == c.display()) {
            order.push(c.clone());
        }
    };
    // ① 配置里点名的
    if let Some(name) = cfg.camera.as_deref().filter(|n| !n.is_empty()) {
        match cams.iter().find(|c| c.display().contains(name)) {
            Some(c) => push(c),
            None => log::warn!("核心服务：配置里的采集设备「{name}」不在了，改用自动挑选"),
        }
    }
    // ② 疑似 UVC 采集卡（MS2131 / HDMI 采集等）
    for c in cams.iter().filter(|c| c.likely_uvc) {
        push(c);
    }
    // ③ 剩下的兜底
    for c in &cams {
        push(c);
    }
    let want = cfg.cam_res.as_deref().and_then(video::parse_size);
    for (i, entry) in order.iter().enumerate() {
        match VideoLink::start(entry.clone(), Arc::clone(&notify), want.clone()) {
            Ok(link) => {
                log::info!(
                    "采集设备：{}（候选 {} 台，用的第 {} 台）",
                    entry.display(),
                    order.len(),
                    i + 1
                );
                if let Some(m) = dev_out {
                    if let Ok(mut g) = m.lock() {
                        *g = Some(entry.label.clone());
                    }
                }
                return Some(link);
            }
            Err(e) => log::warn!("打开 {} 失败：{e:#}", entry.display()),
        }
    }
    log::warn!("核心服务启动采集失败：所有候选设备都打不开");
    if let Some(m) = dev_out {
        if let Ok(mut g) = m.lock() {
            *g = None;
        }
    }
    None
}

/// 跑核心服务：独占硬件 + 监听 socket，直到进程被杀。
pub fn run_core() -> Result<()> {
    let path = socket_path();
    if core_running() {
        bail!(
            "已经有一个核心服务在运行（{}），不要重复启动",
            path.display()
        );
    }
    let _ = fs::remove_file(&path);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .with_context(|| format!("无法创建目录 {}", dir.display()))?;
    }
    let listener =
        UnixListener::bind(&path).with_context(|| format!("无法监听 {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("无法设置 {} 的权限", path.display()))?;

    let shared = Arc::new(Shared::new(Arc::new(|| {})));
    let service = Arc::new(UsbService::start(Arc::clone(&shared))?);
    service.set_connect(true);
    for _ in 0..30 {
        if shared.is_connected() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    service.refresh_devices();

    let cfg = Config::load();
    let video_dev: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let video_link = start_camera(&cfg, Arc::new(|| {}), Some(&video_dev));
    let video_shared = video_link.as_ref().map(|l| Arc::clone(&l.shared));

    let (rec_tx, rec_rx) = bounded::<RecMsg>(6);
    // 换分辨率通道必须早于 sync_web 建好，否则 Web 那一侧会拿到 None
    let (vid_tx, vid_rx) = bounded::<Option<(u32, u32)>>(4);
    let (dev_tx, dev_rx) = bounded::<String>(4);
    // 被控机 agent 会话：token 复用网页 token（同一台机器同一条信任链）
    let agent = crate::agent::AgentHub::new(cfg.web_token.clone(), crate::agent::AGENT_PORT, true);
    let hub = Arc::new(Hub {
        service: Arc::clone(&service),
        shared: Arc::clone(&shared),
        video: Mutex::new(video_shared),
        clients: Mutex::new(Vec::new()),
        next_client: AtomicU64::new(1),
        started: Instant::now(),
        quit: std::sync::atomic::AtomicBool::new(false),
        web: Mutex::new(None),
        web_err: Mutex::new(None),
        rec_state: Arc::new(Mutex::new(RecState::default())),
        last_size: Mutex::new(None),
        rec_tx: rec_tx.clone(),
        vid_tx: Mutex::new(Some(vid_tx)),
        dev_tx: Mutex::new(Some(dev_tx)),
        video_dev: Arc::clone(&video_dev),
        agent: Arc::clone(&agent),
    });
    agent.start();
    agent.spawn_auto_sync();

    // 录制线程：独占 Recorder（不是 Send），finish() 也不会卡住帧泵
    {
        let hub = Arc::clone(&hub);
        thread::Builder::new()
            .name("kvm-rec".into())
            .spawn(move || rec_thread(hub, rec_rx))
            .ok();
    }

    // 配置里开着浏览器访问就自动起（端口占用会写进状态，GUI 能看到原因）
    sync_web(&hub);

    shared.log(format!("核心服务已启动，监听 {}", path.display()));
    println!("KOU 核心服务已启动：{}", path.display());
    println!("按 Ctrl+C 退出。");
    log::info!("核心服务监听 {}", path.display());

    // 帧泵：取最新帧 → 广播给所有客户端（同一帧只序列化一次）
    // 帧泵 + 采集监督：同一帧只序列化一次；收到"换分辨率"就把采集卡重开一遍。
    if video_link.is_some() {
        let hub = Arc::clone(&hub);
        let cfg0 = cfg.clone();
        let vdev = Arc::clone(&video_dev);
        thread::Builder::new()
            .name("kvm-bus-frames".into())
            .spawn(move || {
                // 采集链路的持有者：这里不能 drop，否则采集线程立刻退出
                let mut link = video_link;
                let mut last_seq = 0u64;
                loop {
                    // 重开采集：旧链路必须先 drop，USB 等时带宽/接口才会真正释放
                    if let Ok(want) = vid_rx.try_recv() {
                        log::info!(
                            "核心服务：重开采集（{}）",
                            want.map(|(w, h)| format!("{w}x{h}"))
                                .unwrap_or_else(|| "自动".into())
                        );
                        drop(link.take());
                        if let Ok(mut g) = hub.video.lock() {
                            *g = None;
                        }
                        let mut cfg = cfg0.clone();
                        cfg.cam_res = want.map(|(w, h)| format!("{w}x{h}"));
                        link = start_camera(&cfg, Arc::new(|| {}), Some(&vdev));
                        if let Ok(mut g) = hub.video.lock() {
                            *g = link.as_ref().map(|l| Arc::clone(&l.shared));
                        }
                        last_seq = 0;
                        continue;
                    }
                    // 换采集设备：同样是"先放掉旧链路再重开"，否则相机被自己占着
                    if let Ok(dev) = dev_rx.try_recv() {
                        log::info!("核心服务：切换采集设备 → {}", if dev.is_empty() { "自动" } else { &dev });
                        drop(link.take());
                        if let Ok(mut g) = hub.video.lock() {
                            *g = None;
                        }
                        let mut cfg = cfg0.clone();
                        cfg.camera = if dev.trim().is_empty() { None } else { Some(dev.trim().to_string()) };
                        link = start_camera(&cfg, Arc::new(|| {}), Some(&vdev));
                        if let Ok(mut g) = hub.video.lock() {
                            *g = link.as_ref().map(|l| Arc::clone(&l.shared));
                        }
                        last_seq = 0;
                        continue;
                    }
                    let Some(sv) = link.as_ref().map(|l| Arc::clone(&l.shared)) else {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    };
                    let Some(frame) = sv.take() else {
                        thread::sleep(Duration::from_millis(3));
                        continue;
                    };
                    if let Ok(mut g) = hub.last_size.lock() {
                        *g = Some((frame.width, frame.height));
                    }
                    if frame.seq == last_seq {
                        continue;
                    }
                    last_seq = frame.seq;

                    // 录制优先：有没有客户端在看都要喂帧。
                    // 队列只有 6 格且用 try_send：录制跟不上时丢新帧，
                    // 绝不让编码阻塞采集（否则整个画面都会卡）。
                    let frame = Arc::new(frame);
                    if hub
                        .rec_tx
                        .try_send(RecMsg::Frame(Arc::clone(&frame)))
                        .is_err()
                    {
                        if let Ok(mut g) = hub.rec_state.lock() {
                            if g.phase == RecPhase::Recording {
                                g.dropped = g.dropped.saturating_add(1);
                            }
                        }
                    }

                    if client_count(&hub) == 0 {
                        continue;
                    }

                    let (mut raw_n, mut jpeg_n) = (0usize, 0usize);
                    if let Ok(list) = hub.clients.lock() {
                        for c in list.iter() {
                            match c.codec.lock().map(|g| *g) {
                                Ok(Codec::Raw) => raw_n += 1,
                                Ok(Codec::Jpeg) => jpeg_n += 1,
                                _ => {}
                            }
                        }
                    }

                    let mut raw_msg: Option<Arc<Vec<u8>>> = None;
                    let mut jpeg_msg: Option<Arc<Vec<u8>>> = None;
                    if raw_n > 0 {
                        let mut payload = Vec::with_capacity(17 + frame.rgba.len());
                        payload.extend_from_slice(&frame.seq.to_be_bytes());
                        payload.extend_from_slice(&(frame.width as u32).to_be_bytes());
                        payload.extend_from_slice(&(frame.height as u32).to_be_bytes());
                        payload.push(0); // 0 = 原始 RGBA
                        payload.extend_from_slice(&frame.rgba);
                        raw_msg = Some(frame_msg_owned(payload));
                    }
                    if jpeg_n > 0 {
                        if let Some(jpeg) = encode_jpeg(&frame, 80) {
                            let mut payload = Vec::with_capacity(17 + jpeg.len());
                            payload.extend_from_slice(&frame.seq.to_be_bytes());
                            payload.extend_from_slice(&(frame.width as u32).to_be_bytes());
                            payload.extend_from_slice(&(frame.height as u32).to_be_bytes());
                            payload.push(1); // 1 = JPEG
                            payload.extend_from_slice(&jpeg);
                            jpeg_msg = Some(frame_msg_owned(payload));
                        }
                    }
                    if raw_msg.is_none() && jpeg_msg.is_none() {
                        continue;
                    }
                    if let Ok(list) = hub.clients.lock() {
                        for c in list.iter() {
                            let codec = c.codec.lock().map(|g| *g).unwrap_or(Codec::None);
                            match codec {
                                Codec::Raw => {
                                    if let Some(m) = &raw_msg {
                                        push_handle(c, Arc::clone(m));
                                    }
                                }
                                Codec::Jpeg => {
                                    if let Some(m) = &jpeg_msg {
                                        push_handle(c, Arc::clone(m));
                                    }
                                }
                                Codec::None => {}
                            }
                        }
                    }
                }
            })
            .ok();
    }

    // 状态泵：1 秒一次（外加变化时靠客户端主动 `status`）
    {
        let hub = Arc::clone(&hub);
        thread::Builder::new()
            .name("kvm-bus-status".into())
            .spawn(move || loop {
                thread::sleep(Duration::from_millis(1000));
                if client_count(&hub) == 0 {
                    continue;
                }
                broadcast(&hub, json_msg(&snapshot(&hub)));
            })
            .ok();
    }

    listener.set_nonblocking(true)?;
    while !hub.quit.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let hub2 = Arc::clone(&hub);
                thread::Builder::new()
                    .name("kvm-bus-client".into())
                    .spawn(move || handle_client(stream, hub2))
                    .ok();
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(120));
            }
            Err(e) => {
                log::warn!("总线 accept 失败：{e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
    // 正在录制就先正常收尾，别留个坏文件
    let recording = hub
        .rec_state
        .lock()
        .map(|g| g.phase != RecPhase::Idle)
        .unwrap_or(false);
    if recording {
        let _ = hub.rec_tx.send(RecMsg::Cmd(RecCmd::Stop));
        // 给录制线程一点时间写完 moov
        for _ in 0..40 {
            if hub.rec_state.lock().map(|g| g.phase == RecPhase::Idle).unwrap_or(true) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    // 网页监听随核心服务一起收掉，别留个孤儿在后台
    let old = hub.web.lock().ok().and_then(|mut g| g.take());
    drop(old);
    let _ = fs::remove_file(&socket_path());
    println!("核心服务已退出。");
    Ok(())
}

///核心服务是否在跑（能连上就算）。
/// 往核心服务发一行 JSON 命令（不建立长期订阅，发完就断）。
/// 给命令行入口用：`--web` 要让核心服务按新配置重启网页监听，但自己不需要收帧。
pub fn send_cmd(line: &str) -> bool {
    let path = socket_path();
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    use std::io::Write;
    stream
        .write_all(line.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .is_ok()
}

pub fn core_running() -> bool {
    let path = socket_path();
    if !path.exists() {
        return false;
    }
    UnixStream::connect(&path).is_ok()
}

// ---------------------------------------------------------------- 客户端

/// 到核心服务的连接。所有方法都可以从任意线程调，内部加锁。
pub struct BusClient {
    shared: Arc<Shared>,
    video: Arc<VideoShared>,
    /// 断线重连时会换新的句柄，所以是 Option
    stream: Arc<Mutex<Option<UnixStream>>>,
    notify: Notify,
    frames_on: Arc<std::sync::atomic::AtomicBool>,
}

impl BusClient {
    /// 连本机核心服务；没有核心服务就返回 None（调用方退回单机模式）。
    pub fn connect(shared: Arc<Shared>, notify: Notify) -> Result<Option<Self>> {
        let path = socket_path();
        if !path.exists() {
            return Ok(None);
        }
        let stream = match UnixStream::connect(&path) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let video = Arc::new(VideoShared::new());
        let reader = stream
            .try_clone()
            .context("无法复制 socket 句柄")?;
        let sh = Arc::clone(&shared);
        let vd = Arc::clone(&video);
        let nt = Arc::clone(&notify);
        let slot = Arc::new(Mutex::new(Some(stream)));
        let slot2 = Arc::clone(&slot);
        let frames_on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let frames_on2 = Arc::clone(&frames_on);
        thread::Builder::new()
            .name("kvm-bus-read".into())
            .spawn(move || {
                let mut r = Some(reader);
                loop {
                    if let Some(stream) = r.take() {
                        client_loop(stream, &sh, &vd, &nt);
                    }
                    //核心服务断了（重启/退出）：隔一会儿重连，画面自己会恢复
                    thread::sleep(Duration::from_millis(1500));
                    match UnixStream::connect(socket_path()) {
                        Ok(s) => {
                            if let Ok(clone) = s.try_clone() {
                                if let Ok(mut g) = slot2.lock() {
                                    *g = Some(s);
                                }
                                r = Some(clone);
                                if frames_on2.load(Ordering::Relaxed) {
                                    if let Ok(mut g) = slot2.lock() {
                                        if let Some(stream) = g.as_mut() {
                                            let _ = stream.write_all(
                                                b"{\"cmd\":\"frames\",\"codec\":\"raw\"}\n",
                                            );
                                        }
                                    }
                                }
                                vd.set_error(None);
                            }
                        }
                        Err(_) => {
                            if vd.error().is_none() {
                                vd.set_error(Some("与核心服务的连接断开了，正在重连…".into()));
                                (nt)();
                            }
                        }
                    }
                }
            })
            .context("无法创建总线接收线程")?;
        Ok(Some(Self {
            shared,
            video,
            stream: slot,
            notify,
            frames_on,
        }))
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn video(&self) -> Arc<VideoShared> {
        // 本机 GUI/录像要的是原样画面，用未压缩 RGBA
        self.request_frames(true);
        (self.notify)();
        Arc::clone(&self.video)
    }

    fn request(&self, v: Value) -> bool {
        let mut line = v.to_string();
        line.push('\n');
        match self.stream.lock() {
            Ok(mut s) => match s.as_mut() {
                Some(stream) => stream.write_all(line.as_bytes()).is_ok(),
                None => false,
            },
            Err(_) => false,
        }
    }

    pub fn send_packet(&self, packet: [u8; PACKET_LEN], urgent: bool) -> bool {
        let hex: String = packet.iter().map(|b| format!("{b:02x}")).collect();
        self.request(json!({"cmd": "packet", "hex": hex, "urgent": urgent}))
    }

    pub fn set_connect(&self, on: bool) {
        let _ = self.request(json!({"cmd": "connect", "on": on}));
    }

    pub fn refresh_devices(&self) {
        let _ = self.request(json!({"cmd": "refresh"}));
    }

    /// 换采集设备：`None`/空串 = 自动（优先疑似采集卡）
    pub fn set_video_device(&self, name: Option<&str>) -> bool {
        self.request(json!({"cmd": "video", "device": name.unwrap_or("")}))
    }

    pub fn query_switch(&self) {
        let _ = self.request(json!({"cmd": "switch"}));
    }

    /// 被控机 agent：status / push / pull / auto
    pub fn agent_cmd(&self, action: &str, text: Option<&str>, auto: Option<bool>) {
        let mut v = json!({"cmd": "agent", "action": action});
        if let Some(t) = text {
            v["text"] = json!(t);
        }
        if let Some(a) = auto {
            v["on"] = json!(a);
        }
        let _ = self.request(v);
    }

    /// 被控机能力：info / block / chat / shell / file_put / file_get / file_take
    pub fn agent_more(&self, v: serde_json::Value) {
        let _ = self.request(v);
    }

    pub fn request_status(&self) {
        let _ = self.request(json!({"cmd": "status"}));
    }

    /// 让核心服务开始给自己推帧。`raw` = 未压缩 RGBA（本机用），否则 JPEG。
    pub fn request_frames(&self, raw: bool) {
        if !self.frames_on.swap(true, Ordering::Relaxed) {
            let codec = if raw { "raw" } else { "jpeg" };
            let _ = self.request(json!({"cmd": "frames", "codec": codec}));
        }
    }

    pub fn shutdown(&self) {
        let _ = self.request(json!({"cmd": "shutdown"}));
    }

    pub fn stop(&self) {
        let _ = self.request(json!({"cmd": "stop"}));
    }

    /// 开始/停止录制（目标在核心服务里）。
    pub fn record_action(&self, action: &str) -> bool {
        self.request(json!({"cmd": "record", "action": action}))
    }

    /// 换采集分辨率（`"auto"` 表示自动挑最高档）。
    pub fn set_video_res(&self, res: &str) -> bool {
        self.request(json!({"cmd": "video", "res": res}))
    }

    /// 让核心服务重启/停止网页监听。
    pub fn web_action(&self, action: &str) -> bool {
        self.request(json!({"cmd": "web", "action": action}))
    }

    /// 让核心服务整体退出（`--stop-core` 用）。
    pub fn quit_core(&self) {
        let _ = self.request(json!({"cmd": "quit"}));
    }
}

fn apply_status(shared: &Shared, v: &Value) {
    shared
        .connected
        .store(v["connected"].as_bool().unwrap_or(false), Ordering::Relaxed);
    if let Some(n) = v["packets"].as_u64() {
        shared.packets_sent.store(n, Ordering::Relaxed);
    }
    if let Ok(mut slot) = shared.status.lock() {
        *slot = v["mcu"].as_object().map(|m| StatusReport {
            leds: m["leds"].as_u64().unwrap_or(0) as u8,
            flags: m["flags"].as_u64().unwrap_or(0) as u8,
            led_auto: m["led_auto"].as_bool().unwrap_or(true),
        });
    }
    if let Ok(mut slot) = shared.switch.lock() {
        *slot = v["switch"].as_object().map(|m| SwitchReport {
            power: m["power"].as_bool().unwrap_or(false),
            direction_target: m["dir"].as_bool().unwrap_or(false),
            enabled: m["enabled"].as_bool().unwrap_or(true),
        });
    }
    if let Ok(mut slot) = shared.error.lock() {
        *slot = v["error"].as_str().map(|s| s.to_string());
    }
    if let Some(w) = v["web"].as_object() {
        let info = crate::usb::WebInfo {
            on: w["on"].as_bool().unwrap_or(false),
            port: w["port"].as_u64().unwrap_or(0) as u16,
            url: w["url"].as_str().unwrap_or("").to_string(),
            error: w["error"].as_str().map(|s| s.to_string()),
        };
        if let Ok(mut slot) = shared.web.lock() {
            *slot = Some(info);
        }
    }
    if let Some(a) = v["agent"].as_object() {
        let info = crate::usb::AgentState {
            on: a["on"].as_bool().unwrap_or(false),
            port: a["port"].as_u64().unwrap_or(0) as u16,
            auto_sync: a["auto_sync"].as_bool().unwrap_or(true),
            last_from_target: a["last_from_target"].as_str().unwrap_or("").to_string(),
            error: a["error"].as_str().map(|s| s.to_string()),
            blocked: a["blocked"].as_bool().unwrap_or(false),
            target: a["target"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| {
                            let val = match v {
                                serde_json::Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            (k.clone(), val)
                        })
                        .collect()
                })
                .unwrap_or_default(),
            chat: a["chat"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|c| crate::usb::AgentChat {
                            from_target: c["from_target"].as_bool().unwrap_or(false),
                            text: c["text"].as_str().unwrap_or("").to_string(),
                            at: c["at"].as_str().unwrap_or("").to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            ime: a["ime"]
                .as_array()
                .map(|arr| arr.iter().map(|l| l.as_str().unwrap_or("").to_string()).collect())
                .unwrap_or_default(),
            shell: a["shell"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|l| l.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default(),
            file: a["file"].as_object().map(|f| {
                (
                    f["name"].as_str().unwrap_or("?").to_string(),
                    f["bytes"].as_u64().unwrap_or(0),
                )
            }),
            rx: a["rx"].as_object().map(|r| {
                (
                    r["name"].as_str().unwrap_or("?").to_string(),
                    r["got"].as_u64().unwrap_or(0),
                    r["total"].as_u64().unwrap_or(0),
                )
            }),
            probe: a["probe"].as_object().map(|p| crate::agent::ProbeInfo {
                id: p["id"].as_u64().unwrap_or(0),
                name: p["name"].as_str().unwrap_or("").to_string(),
                got: p["got"].as_u64().unwrap_or(0),
                size: p["size"].as_u64().unwrap_or(0),
                complete: p["complete"].as_bool().unwrap_or(false),
                err: p["err"].as_str().map(|s| s.to_string()),
            }),
            ls: a["ls"].as_object().map(|d| crate::agent::DirListing {
                path: d["path"].as_str().unwrap_or("").to_string(),
                parent: d["parent"].as_str().map(|s| s.to_string()),
                err: d["err"].as_str().map(|s| s.to_string()),
                id: d["id"].as_u64().unwrap_or(0),
                entries: d["entries"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|e| crate::agent::DirEntry {
                                name: e["name"].as_str().unwrap_or("").to_string(),
                                dir: e["dir"].as_bool().unwrap_or(false),
                                size: e["size"].as_u64().unwrap_or(0),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            }),
            peers: a["peers"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|p| crate::usb::AgentPeer {
                            name: p["name"].as_str().unwrap_or("").to_string(),
                            os: p["os"].as_str().unwrap_or("").to_string(),
                            addr: p["addr"].as_str().unwrap_or("").to_string(),
                            clips_in: p["clips_in"].as_u64().unwrap_or(0),
                            clips_out: p["clips_out"].as_u64().unwrap_or(0),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        if let Ok(mut slot) = shared.agent.lock() {
            *slot = Some(info);
        }
    }
    if let Some(r) = v["record"].as_object() {
        let info = RecordInfo {
            state: r["state"].as_str().unwrap_or("idle").to_string(),
            elapsed: r["elapsed"].as_f64().unwrap_or(0.0),
            frames: r["frames"].as_u64().unwrap_or(0),
            dropped: r["dropped"].as_u64().unwrap_or(0),
            path: r["path"].as_str().unwrap_or("").to_string(),
            audio: r["audio"].as_bool().unwrap_or(false),
            error: r["error"].as_str().map(|s| s.to_string()),
        };
        if let Ok(mut slot) = shared.record.lock() {
            *slot = Some(info);
        }
    }
    if let Some(lines) = v["log"].as_array() {
        let mut list: Vec<String> = lines
            .iter()
            .filter_map(|l| l.as_str().map(|s| s.to_string()))
            .collect();
        list.drain(..list.len().saturating_sub(200));
        if let Ok(mut slot) = shared.log.lock() {
            *slot = list.into();
        }
    }
    if let Some(arr) = v["devices"].as_array() {
        let list: Vec<DeviceEntry> = arr
            .iter()
            .map(|d| DeviceEntry {
                path: d["path"].as_str().unwrap_or_default().to_string(),
                interface: d["interface"].as_u64().unwrap_or(0) as i32,
                serial: d["serial"].as_str().map(|s| s.to_string()),
                manufacturer: d["manufacturer"].as_str().map(|s| s.to_string()),
                product: d["product"].as_str().map(|s| s.to_string()),
            })
            .collect();
        // 只在设备列表真变了才回灌，否则每秒一次状态推送会把 UI 日志刷爆
        let same = {
            let cur = shared.devices();
            cur.len() == list.len()
                && cur.iter().zip(list.iter()).all(|(a, b)| {
                    a.path == b.path && a.interface == b.interface
                })
        };
        if !same {
            shared.set_devices(list);
        }
    }
    shared.version.fetch_add(1, Ordering::Relaxed);
}

fn client_loop(mut r: UnixStream, shared: &Shared, video: &VideoShared, notify: &Notify) {
    let mut head = [0u8; 5];
    loop {
        if r.read_exact(&mut head).is_err() {
            video.set_error(Some("与核心服务的连接断开了，正在重连…".into()));
            (notify)();
            return;
        }
        let ty = head[0];
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > 256 * 1024 * 1024 {
            return;
        }
        let mut payload = vec![0u8; len];
        if r.read_exact(&mut payload).is_err() {
            return;
        }
        match ty {
            MSG_JSON => {
                if let Ok(v) = serde_json::from_slice::<Value>(&payload) {
                    apply_status(shared, &v);
                    // 画面统计（fps / 格式）跟着状态一起同步，状态条才对得住
                    if let Some(n) = v["video"]["fps"].as_u64() {
                        video.fps.store(n as u32, Ordering::Relaxed);
                    }
                    if let Some(fmt) = v["video"]["format"].as_str() {
                        if video.format().as_deref() != Some(fmt) {
                            video.set_format(Some(fmt.to_string()));
                        }
                    }
                    (notify)();
                }
            }
            MSG_FRAME => {
                if payload.len() < 17 {
                    continue;
                }
                let seq = u64::from_be_bytes(payload[0..8].try_into().unwrap_or([0; 8]));
                let w = u32::from_be_bytes(payload[8..12].try_into().unwrap_or([0; 4])) as usize;
                let h = u32::from_be_bytes(payload[12..16].try_into().unwrap_or([0; 4])) as usize;
                let codec = payload[16];
                let rgba = if codec == 0 {
                    let data = payload[17..].to_vec();
                    if data.len() != w * h * 4 {
                        continue;
                    }
                    data
                } else {
                    match image::load_from_memory_with_format(
                        &payload[17..],
                        image::ImageFormat::Jpeg,
                    ) {
                        Ok(img) => img.to_rgba8().into_raw(),
                        Err(_) => continue,
                    }
                };
                video.publish(Frame {
                    width: w,
                    height: h,
                    rgba,
                    seq,
                    host: crate::record::host_now(),
                });
                (notify)();
            }
            _ => {}
        }
    }
}



/// 后台拉起一个核心服务（GUI / --web / --mcp 在发现没有核心服务时自动调用）。
pub fn spawn_core() -> Result<()> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().context("无法定位自身可执行文件")?;
    let log_path = Config::path()
        .parent()
        .map(|d| d.join("core.log"))
        .unwrap_or_else(|| std::env::temp_dir().join("kvm-core.log"));
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();
    let err = out.as_ref().and_then(|f| f.try_clone().ok());
    let mut cmd = Command::new(exe);
    cmd.arg("--core")
        .stdin(Stdio::null())
        .stdout(out.map(Stdio::from).unwrap_or_else(Stdio::null))
        .stderr(err.map(Stdio::from).unwrap_or_else(Stdio::null));
    cmd.spawn().context("无法启动核心服务进程")?;
    Ok(())
}


/// 给网页端用的录制句柄（网页不是总线客户端，直接拿这个）。
impl Hub {
    fn record_ctl(&self) -> RecordCtl {
        RecordCtl {
            tx: self.rec_tx.clone(),
        }
    }
}

/// 让正在跑的核心服务退出（`--stop-core`）。
pub fn stop_core() -> Result<()> {
    let path = socket_path();
    if !path.exists() {
        bail!("没有核心服务在运行");
    }
    let mut stream = UnixStream::connect(&path).context("无法连接核心服务")?;
    stream.write_all(b"{\"cmd\":\"quit\"}\n")?;
    stream.flush()?;
    // 等 socket 消失，最多 3 秒
    for _ in 0..30 {
        if !path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
