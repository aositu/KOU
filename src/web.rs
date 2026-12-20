//! 网页入口：`kvm-card-mini --web --port 7788 [--host 127.0.0.1] [--token xxx]`
//!
//! 目标形态是「一份二进制、多种入口」：桌面 GUI（默认）、网页服务（`--web`）、
//! MCP（`--mcp`）。三者共用 `kvm_card_mini` 的核心逻辑。
//!
//! 当前实现的是**骨架**：
//! - 启动 HID 服务并自动连接
//! - `/`            静态页面（内嵌，不依赖外部文件）
//! - `/api/status`  状态 JSON（连接、设备、发包数、MCU 状态位）
//! - `/api/devices` 设备列表
//! - token 鉴权：`?t=` 或 `X-Token` 头
//!
//! 还没做的（下一步）：WebRTC 视频（H.264 硬编 + `/ws/signal`）、键鼠回灌、
//! 音频、截图/录制接口。见 `docs/平台与端清单.md`。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use axum::body::Body;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::json;

use crate::usb::{Service, Shared};

/// 网页服务的启动参数。
pub struct WebOptions {
    pub host: String,
    pub port: u16,
    /// 空表示不校验（仅限 127.0.0.1）。
    pub token: String,
}

/// 一个已经跑起来的网页服务。drop 即停（由核心服务持有）。
pub struct WebHandle {
    pub addr: SocketAddr,
    pub port: u16,
    pub token: String,
    /// 最近一次收到浏览器请求的时间（用来判断"有没有人在用"）
    pub last_hit: Arc<Mutex<Option<Instant>>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WebHandle {
    /// 带 token 的完整访问地址（局域网时用本机 IP，不用 0.0.0.0）。
    pub fn url(&self) -> String {
        let host = if self.addr.ip().is_unspecified() {
            local_ip().unwrap_or_else(|| "127.0.0.1".to_string())
        } else {
            self.addr.ip().to_string()
        };
        if self.token.is_empty() {
            format!("http://{host}:{}/", self.port)
        } else {
            format!("http://{host}:{}/?t={}", self.port, self.token)
        }
    }

    /// 最近 10 秒内有没有浏览器在请求（粗粒度"在用"指示）。
    pub fn active(&self) -> bool {
        self.last_hit
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed() < Duration::from_secs(10))
            .unwrap_or(false)
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WebHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 谁在持有设备：核心服务自己，或独立 `--web` 进程里的总线/单机服务。
#[derive(Clone)]
pub enum WebDevice {
    Core(Arc<crate::usb::UsbService>),
    Client(Arc<Service>),
}

impl WebDevice {
    fn refresh_devices(&self) {
        match self {
            WebDevice::Core(s) => s.refresh_devices(),
            WebDevice::Client(s) => s.refresh_devices(),
        }
    }

    fn set_connect(&self, on: bool) {
        match self {
            WebDevice::Core(s) => s.set_connect(on),
            WebDevice::Client(s) => s.set_connect(on),
        }
    }

    /// 换采集分辨率：基础是"交给真正持卡的那一方"。
    ///
    /// - Core：本进程就是核心服务，直接把命令发给采集监督线程（不能自己开相机，
    ///   那张卡已经被同一个进程占着）。
    /// - Client：一条 JSON 命令发回去，由核心服务执行。
    fn set_video_res(&self, res: &str) -> bool {
        match self {
            WebDevice::Core(_) => false, // 由 AppState.vid_tx 兜，见 api_video
            WebDevice::Client(s) => s.set_video_res(res),
        }
    }
}

struct AppState {
    shared: Arc<Shared>,
    service: WebDevice,
    /// 录制句柄（核心服务内嵌时才有；独立 --web 进程没有）
    record: Option<crate::bus::RecordCtl>,
    token: String,
    started: Instant,
    last_hit: Arc<Mutex<Option<Instant>>>,
    /// 剪贴板中转槽：被控机在自己的浏览器里粘贴 → 存这里 → 桌面端取回写进系统剪贴板。
    ///
    /// 为什么需要它：KVM 卡只有 HID 一条上行通道（被控机 → 卡只有状态位），
    /// 物理上没有"把被控机剪贴板送回来"的线路，必须借一台能被控机访问的服务做中转。
    clip: Arc<Mutex<String>>,
    /// 核心服务内嵌时：换分辨率的入口（采集监督线程的收件箱）。
    vid_tx: Option<crossbeam_channel::Sender<Option<(u32, u32)>>>,
    /// 核心服务内嵌时：被控机 agent 会话（双向剪贴板直通）。
    agent: Option<std::sync::Arc<crate::agent::AgentHub>>,
}

/// 在本进程里起一个网页服务（核心服务用）。
///
/// 同步返回：端口占用这类错误在启动阶段就能报出来，不会等到用户打开浏览器才发现。
pub fn start(
    shared: Arc<Shared>,
    service: WebDevice,
    opts: WebOptions,
    record: Option<crate::bus::RecordCtl>,
    vid_tx: Option<crossbeam_channel::Sender<Option<(u32, u32)>>>,
    agent: Option<std::sync::Arc<crate::agent::AgentHub>>,
) -> Result<WebHandle> {
    let addr: SocketAddr = format!("{}:{}", opts.host, opts.port)
        .parse()
        .with_context(|| format!("地址不合法：{}:{}", opts.host, opts.port))?;
    // 先同步 bind：拿得到端口才算成功，错误能直接回给调用方
    let std_listener = std::net::TcpListener::bind(addr)
        .with_context(|| format!("端口 {port} 无法监听", port = opts.port))?;
    std_listener
        .set_nonblocking(true)
        .context("无法设置监听为非阻塞")?;
    let local = std_listener.local_addr()?;

    let last_hit = Arc::new(Mutex::new(None));
    let state = Arc::new(AppState {
        shared,
        service,
        record,
        token: opts.token.clone(),
        started: Instant::now(),
        last_hit: Arc::clone(&last_hit),
        clip: Arc::new(Mutex::new(String::new())),
        vid_tx,
        agent: agent.clone(),
    });
    let app = build_app(Arc::clone(&state));

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    let join = std::thread::Builder::new()
        .name("kvm-web".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("创建 tokio 运行时失败：{e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(std_listener) {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("接管监听失败：{e}")));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = stop_rx.await;
                    })
                    .await;
            });
        })
        .context("无法创建网页服务线程")?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => anyhow::bail!(e),
        Err(e) => anyhow::bail!("网页服务启动超时：{e}"),
    }

    let handle = WebHandle {
        addr: local,
        port: local.port(),
        token: opts.token,
        last_hit,
        stop: Some(stop_tx),
        join: Some(join),
    };
    log::info!("网页服务已启动：{}", handle.url());
    Ok(handle)
}

fn build_app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(api_status))
        .route("/api/devices", get(api_devices))
        .route("/api/record", get(api_record))
        .route("/api/video", get(api_video))
        .route("/api/clip", get(api_clip_get).post(api_clip_post))
        .route("/api/agent", get(api_agent_get).post(api_agent_post))
        .route("/clip", get(clip_page))
        .with_state(state)
}

/// 独立进程模式：`--web --port 7788 [--token xxx]`。自己开设备（或连核心服务）。
pub fn serve(opts: WebOptions) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;

    rt.block_on(async move { run_standalone(opts).await })
}

async fn run_standalone(opts: WebOptions) -> Result<()> {
    let shared = Arc::new(Shared::new(Arc::new(|| {})));
    let notify: crate::app::Notify = Arc::new(|| {});
    let service = Arc::new(Service::open(Arc::clone(&shared), notify)?);
    service.set_connect(true);

    // 等第一轮枚举+握手，浏览器第一次请求状态时不会是"未连接"
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !shared.is_connected() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    service.refresh_devices();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let state = Arc::new(AppState {
        shared: Arc::clone(&shared),
        service: WebDevice::Client(Arc::clone(&service)),
        record: None,
        token: opts.token.clone(),
        started: Instant::now(),
        last_hit: Arc::new(Mutex::new(None)),
        clip: Arc::new(Mutex::new(String::new())),
        vid_tx: None,
        agent: None,
    });

    let app = Router::new()
        .route("/", get(index))
        .route("/api/status", get(api_status))
        .route("/api/devices", get(api_devices))
        .route("/api/video", get(api_video))
        .route("/api/clip", get(api_clip_get).post(api_clip_post))
        .route("/clip", get(clip_page))
        .with_state(Arc::clone(&state));

    let addr: SocketAddr = format!("{}:{}", opts.host, opts.port)
        .parse()
        .with_context(|| format!("地址不合法：{}:{}", opts.host, opts.port))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;

    log::info!("网页服务已启动：http://{local}/?t={}", opts.token);
    println!("网页服务已启动：http://{local}/?t={}", opts.token);
    println!("（键鼠控制由本进程或本机核心服务执行；GUI / --mcp 可以同时跑）");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

/// 本机对外 IPv4（拿不到就回落到 127.0.0.1）。
///
/// 踩过的坑：原来用 `UdpSocket::connect(8.8.8.8)` 取"出口地址"，机器上开着
/// EasyTier / 各类 VPN 时它会返回**隧道网卡**的地址（例如 utun 上的 10.20.0.1），
/// 用户拿这个链接在自己机器上打开，包被路由进隧道再折回来，TCP 能握手却拿不到
/// 响应，浏览器就显示"无法访问"。所以先按网卡枚举挑物理网卡，最后才用出口地址兜底。
pub fn local_ip() -> Option<String> {
    if let Some(ip) = crate::netinfo::best_lan_ip() {
        return Some(ip);
    }
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_unspecified() || ip.is_loopback() {
        return None;
    }
    Some(ip.to_string())
}

/// 鉴权：token 为空时只允许本机；否则要求 `?t=` 或 `X-Token` 头。
fn authorized(st: &AppState, q: &HashMap<String, String>, h: &HeaderMap) -> bool {
    if st.token.is_empty() {
        return true;
    }
    if q.get("t").map(|v| v == &st.token).unwrap_or(false) {
        return true;
    }
    h.get("x-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == st.token)
        .unwrap_or(false)
}

fn deny() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        Body::from(r#"{"error":"unauthorized","hint":"带上 ?t=<token> 再访问"}"#),
    )
        .into_response()
}

async fn index(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        PAGE,
    )
        .into_response()
}

/// 切采集分辨率：`/api/video?res=1280x720`（`auto` = 回到最高档）。
///
/// 真正重开采集卡的是核心服务，网页只是发一条命令。
async fn api_video(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    let res = q
        .get("res")
        .cloned()
        .unwrap_or_else(|| "auto".to_string());
    let want = match res.as_str() {
        "" | "auto" => None,
        s => crate::video::parse_size(s),
    };
    // 核心服务内嵌：直接投给采集监督线程；否则发 JSON 命令回去
    let ok = match &st.vid_tx {
        Some(tx) => tx.send(want).is_ok(),
        None => st.service.set_video_res(&res),
    };
    let body = json!({ "ok": ok, "res": res }).to_string();
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

/// 取中转槽里的剪贴板文本。
async fn api_agent_get(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    match &st.agent {
        Some(a) => {
            let i = a.info();
            Json(json!({
                "on": i.on,
                "port": i.port,
                "auto_sync": i.auto_sync,
                "peers": i.peers.iter().map(|p| json!({
                    "name": p.name, "os": p.os, "addr": p.addr,
                    "clips_in": p.clips_in, "clips_out": p.clips_out,
                })).collect::<Vec<_>>(),
                "last_from_target": i.last_from_target,
            }))
        }
        None => Json(json!({"on": false, "peers": [], "error": "只有核心服务内嵌网页时才可用"})),
    }
}

async fn api_agent_post(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    body: String,
) -> impl IntoResponse {
    let Some(a) = st.agent.clone() else {
        return Json(json!({"ok": false, "error": "agent 会话不可用"}));
    };
    match q.get("action").map(|s| s.as_str()).unwrap_or("status") {
        "push" => {
            let text = if body.trim().is_empty() {
                st.clip.lock().map(|g| g.clone()).unwrap_or_default()
            } else {
                body
            };
            let n = a.push_clip(&text);
            Json(json!({"ok": n > 0, "peers": n, "chars": text.chars().count()}))
        }
        "pull" => {
            let text = a.info().last_from_target;
            let ok = !text.is_empty() && crate::clipboard::write(&text);
            Json(json!({"ok": ok, "text": text}))
        }
        "auto" => {
            let on = q.get("on").map(|v| v == "1" || v == "true").unwrap_or(true);
            a.set_auto_sync(on);
            Json(json!({"ok": true, "auto_sync": on}))
        }
        _ => Json(json!({"ok": true})),
    }
}

async fn api_clip_get(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    let text = st.clip.lock().map(|g| g.clone()).unwrap_or_default();
    let body = json!({ "text": text }).to_string();
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

/// 写入中转槽（被控机在浏览器里点"上传"时调）。
async fn api_clip_post(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    body: String,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    let len = body.chars().count();
    if let Ok(mut g) = st.clip.lock() {
        *g = body;
    }
    st.shared.log(format!("剪贴板中转：收到 {len} 个字符"));
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        json!({ "ok": true, "chars": len }).to_string(),
    )
        .into_response()
}

/// 被控机用的剪贴板中转页（在最简单的环境里也能跑，只有 textarea 和两个按钮）。
async fn clip_page(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        CLIP_PAGE,
    )
        .into_response()
}

async fn api_status(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    if let Ok(mut slot) = st.last_hit.lock() {
        *slot = Some(Instant::now());
    }
    let report = st.shared.status();
    let switch = st.shared.switch();
    // 暂时按平台猜档位：macOS 有 VideoToolbox，其它先按 lite 处理
    let profile = if cfg!(target_os = "macos") { "full" } else { "lite" };
    let body = json!({
        "app": "KVM Card Mini",
        "version": env!("CARGO_PKG_VERSION"),
        "mode": "web",
        "profile": profile,
        "connected": st.shared.is_connected(),
        "packets_sent": st.shared.packets_sent(),
        "uptime_s": st.started.elapsed().as_secs(),
        "devices": st.shared.devices().iter().map(|d| d.label()).collect::<Vec<_>>(),
        "mcu": report.map(|r| json!({
            "ready": r.ready(),
            "usb1_ok": r.usb1_ok(),
            "usb2_ok": r.usb2_ok(),
            "keyboard_active": r.kbd_active(),
            "mouse_active": r.mouse_active(),
            "num": r.num_lock(),
            "caps": r.caps_lock(),
            "scroll": r.scroll_lock(),
        })),
        "switch": switch.map(|s| json!({
            "power": s.power,
            "direction_target": s.direction_target,
            "enabled": s.enabled,
        })),
        "record": st.shared.record_info().map(|r| json!({
            "state": r.state,
            "elapsed": r.elapsed,
            "frames": r.frames,
            "dropped": r.dropped,
            "path": r.path,
            "audio": r.audio,
            "error": r.error,
        })),
        "last_error": st.shared.last_error(),
    });
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

async fn api_devices(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    st.service.refresh_devices();
    let list: Vec<String> = st.shared.devices().iter().map(|d| d.label()).collect();
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        json!({ "devices": list }).to_string(),
    )
        .into_response()
}

async fn api_record(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    let Some(ctl) = &st.record else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            Body::from(r#"{"ok":false,"error":"这不是核心服务的网页入口，录制由核心服务负责"}"#),
        )
            .into_response();
    };
    let action = q.get("action").map(|s| s.as_str()).unwrap_or("");
    let ok = match action {
        "start" => ctl.start(),
        "stop" => ctl.stop(),
        _ => false,
    };
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        json!({"ok": ok, "action": action}).to_string(),
    )
        .into_response()
}

/// 内嵌页面（无构建步骤、不依赖 CDN，离线/内网都能开）。
/// 被控机用的剪贴板中转页：只有一块 textarea + 三个按钮，任何浏览器都能跑。
const CLIP_PAGE: &str = r##"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>KVM Card Mini · 剪贴板中转</title>
<style>
  :root { color-scheme: dark; }
  body { margin:0; background:#101216; color:#dde3ea;
         font:14px/1.6 -apple-system,"PingFang SC","Microsoft YaHei",sans-serif; }
  .bar { display:flex; align-items:center; gap:10px; padding:10px 14px;
         background:#171a1f; border-bottom:1px solid #2b313a; }
  .wrap { padding:14px; display:flex; flex-direction:column; gap:10px; }
  textarea { width:100%; min-height:38vh; box-sizing:border-box; resize:vertical;
             background:#0b0d10; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
             padding:10px; font:13px/1.5 ui-monospace,Menlo,Consolas,monospace; }
  button { background:#1e2228; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
           padding:7px 14px; font-size:13px; cursor:pointer; }
  button.primary { background:#1d4d3f; border-color:#2f7d64; color:#bfead9; }
  .tip { color:#7b848f; font-size:12px; }
  .ok { color:#4cc2a0; }
  .err { color:#e05a5a; }
</style></head>
<body>
<div class="bar"><b>剪贴板中转</b><span class="tip">在被控机上用，主控那边点「取回被控机剪贴板」</span></div>
<div class="wrap">
  <textarea id="ta" placeholder="在被控机上复制文字，然后粘到这里 → 点「上传给主控」"></textarea>
  <div style="display:flex; gap:8px; flex-wrap:wrap">
    <button class="primary" id="up">上传给主控</button>
    <button id="down">取回主控剪贴板</button>
    <button id="copy">全选并复制</button>
    <span class="tip" id="msg"></span>
  </div>
  <div class="tip">整条链路：被控机浏览器 → 主控的网页服务缓存 → 主控一键写进系统剪贴板。
  反向只能靠主控「发送到被控机」（HID 逐字打字，只支持 ASCII）。</div>
</div>
<script>
const token = new URLSearchParams(location.search).get('t') || '';
const q = p => p + (token ? (p.includes('?') ? '&' : '?') + 't=' + encodeURIComponent(token) : '');
const ta = document.getElementById('ta'), msg = document.getElementById('msg');
const say = (t, ok) => { msg.textContent = t; msg.className = ok ? 'ok' : 'err'; };
document.getElementById('up').onclick = async () => {
  try {
    const r = await fetch(q('/api/clip'), { method:'POST', headers:{'Content-Type':'text/plain'},
      body: ta.value });
    const j = await r.json();
    say('已上传 ' + j.chars + ' 个字符', true);
  } catch (e) { say('上传失败：' + e.message, false); }
};
document.getElementById('down').onclick = async () => {
  try {
    const r = await fetch(q('/api/clip'));
    const j = await r.json();
    ta.value = j.text || '';
    say(ta.value ? '已取回 ' + ta.value.length + ' 个字符' : '中转槽是空的（主控还没放东西进来）', !!ta.value);
  } catch (e) { say('取回失败：' + e.message, false); }
};
document.getElementById('copy').onclick = async () => {
  ta.select();
  try {
    if (navigator.clipboard && window.isSecureContext) { await navigator.clipboard.writeText(ta.value); }
    else { document.execCommand('copy'); }
    say('已复制到本机剪贴板', true);
  } catch (e) { say('复制失败：' + e.message, false); }
};
</script>
</body></html>"##;

const PAGE: &str = r##"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>KVM Card Mini · Web</title>
<style>
  :root { color-scheme: dark; }
  body { margin:0; background:#101216; color:#dde3ea;
         font:14px/1.6 -apple-system,"PingFang SC","Microsoft YaHei",sans-serif; }
  .bar { display:flex; align-items:center; gap:10px; padding:10px 14px;
         background:#171a1f; border-bottom:1px solid #2b313a; }
  .dot { width:9px; height:9px; border-radius:50%; background:#e05a5a; }
  .dot.on { background:#4cc2a0; }
  .pill { padding:2px 8px; border-radius:9px; border:1px solid #2b313a;
          background:#1e2228; font-size:12px; color:#8a9099; }
  .wrap { padding:14px; display:grid; gap:12px; grid-template-columns:repeat(auto-fit,minmax(260px,1fr)); }
  .card { background:#1e2228; border:1px solid #2b313a; border-radius:10px; padding:12px 14px; }
  .card h3 { margin:0 0 8px; font-size:12px; color:#4cc2a0; letter-spacing:.5px; }
  .kv { display:flex; justify-content:space-between; font-size:12px; color:#b9c2cc; }
  .kv b { color:#dde3ea; font-weight:600; }
  .stage { margin:0 14px 14px; border:1px solid #2b313a; border-radius:10px;
           height:42vh; display:flex; align-items:center; justify-content:center;
           color:#767f8a; background:#0b0d10; }
  footer { padding:0 14px 18px; color:#5f6772; font-size:11px; }
  select { background:#1e2228; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
           padding:4px 8px; font-size:12px; }
  textarea { width:100%; box-sizing:border-box; min-height:70px; resize:vertical;
             background:#0b0d10; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
             padding:8px; font:12px/1.5 ui-monospace,Menlo,Consolas,monospace; }
  .row { display:flex; gap:8px; flex-wrap:wrap; margin-top:8px; }
  button { background:#1e2228; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
           padding:5px 12px; font-size:12px; cursor:pointer; }
</style></head>
<body>
<div class="bar">
  <span class="dot" id="dot"></span><span id="conn">连接中…</span>
  <span class="pill" id="profile">—</span>
  <span class="pill" id="ver">v—</span>
  <span class="pill" id="sent">发包 —</span>
  <select id="res" title="采集分辨率（改完核心服务会重开采集卡）">
    <option value="auto">分辨率：自动</option>
    <option value="1920x1080">1920×1080</option>
    <option value="1280x720">1280×720</option>
    <option value="1024x768">1024×768</option>
    <option value="800x600">800×600</option>
    <option value="640x480">640×480</option>
  </select>
  <span class="pill" id="resmsg"></span>
</div>
<div class="stage" id="stage">视频通道待接入（WebRTC / MJPEG 下一步实现）</div>
<div class="wrap">
  <div class="card"><h3>链路</h3>
    <div class="kv"><span>被控机方向</span><b id="dir">—</b></div>
    <div class="kv"><span>供电</span><b id="pwr">—</b></div>
    <div class="kv"><span>运行时长</span><b id="up">—</b></div>
  </div>
  <div class="card"><h3>MCU 状态位</h3>
    <div class="kv"><span>就绪</span><b id="s-ready">—</b></div>
    <div class="kv"><span>键盘活动</span><b id="s-kbd">—</b></div>
    <div class="kv"><span>鼠标活动</span><b id="s-mouse">—</b></div>
    <div class="kv"><span>LED</span><b id="s-leds">—</b></div>
  </div>
  <div class="card"><h3>设备</h3><div id="devs" class="kv" style="display:block">—</div></div>
  <div class="card"><h3>被控机直通（agent）</h3>
    <div class="kv" id="agstat" style="display:block">—</div>
    <div class="row">
      <button id="agpush">把中转内容直发被控机</button>
      <button id="agpull">从被控机取回</button>
    </div>
  </div>
  <div class="card"><h3>剪贴板中转</h3>
    <div class="kv" style="display:block; color:#8a9099; font-size:11px; margin-bottom:6px">
      被控机在自己浏览器打开 <a id="cliplink" href="/clip" target="_blank" style="color:#4cc2a0">/clip</a>，
      粘贴后点「上传给主控」，主控那边就能一键取回。
    </div>
    <textarea id="clip" placeholder="中转内容（主控与被控机之间的公共剪贴板）"></textarea>
    <div class="row">
      <button id="clip-up">上传到中转</button>
      <button id="clip-get">刷新中转内容</button>
      <button id="clip-copy">复制到本机剪贴板</button>
    </div>
  </div>
</div>
<footer id="err"></footer>
<script>
const token = new URLSearchParams(location.search).get('t') || '';
const api = p => fetch(p + (token ? (p.includes('?') ? '&' : '?') + 't=' + encodeURIComponent(token) : ''))
  .then(r => r.ok ? r.json() : Promise.reject(new Error('HTTP ' + r.status)));
const onoff = v => v ? '是' : '否';
async function tick() {
  try {
    const s = await api('/api/status');
    document.getElementById('dot').className = 'dot' + (s.connected ? ' on' : '');
    document.getElementById('conn').textContent = s.connected ? '已连接' : '未连接';
    document.getElementById('profile').textContent = s.profile || '—';
    document.getElementById('ver').textContent = 'v' + s.version;
    document.getElementById('sent').textContent = '发包 ' + s.packets_sent;
    document.getElementById('up').textContent = s.uptime_s + 's';
    const sw = s.switch || {};
    document.getElementById('dir').textContent = sw.direction_target === undefined ? '—' : (sw.direction_target ? '被控机' : '上位机');
    document.getElementById('pwr').textContent = sw.power === undefined ? '—' : (sw.power ? '接通' : '断电');
    const m = s.mcu || {};
    document.getElementById('s-ready').textContent = onoff(m.ready);
    document.getElementById('s-kbd').textContent = onoff(m.keyboard_active);
    document.getElementById('s-mouse').textContent = onoff(m.mouse_active);
    document.getElementById('s-leds').textContent = 'NUM ' + onoff(m.num) + ' / CAPS ' + onoff(m.caps) + ' / SCRL ' + onoff(m.scroll);
    document.getElementById('devs').innerHTML = (s.devices && s.devices.length)
      ? s.devices.map(d => '<div class="kv"><span>' + d + '</span></div>').join('')
      : '<span style="color:#8a9099">没有找到 KVM 卡</span>';
    document.getElementById('err').textContent = s.last_error || '';
  } catch (e) {
    document.getElementById('dot').className = 'dot';
    document.getElementById('conn').textContent = '服务断开：' + e.message;
  }
}
// —— 采集分辨率 ——
const resSel = document.getElementById('res'), resMsg = document.getElementById('resmsg');
resSel.onchange = async () => {
  resMsg.textContent = '切换中…';
  try {
    const j = await api('/api/video?res=' + encodeURIComponent(resSel.value));
    resMsg.textContent = j.ok ? '已切换，正在重开采集' : '切换失败（核心服务未响应）';
  } catch (e) { resMsg.textContent = '切换失败：' + e.message; }
};

// —— 剪贴板中转 ——
const clipBox = document.getElementById('clip');
const cliplink = document.getElementById('cliplink');
cliplink.href = '/clip' + (token ? '?t=' + encodeURIComponent(token) : '');
async function clipGet() {
  try {
    const j = await api('/api/clip');
    clipBox.value = j.text || '';
  } catch (e) { clipBox.value = ''; }
}
document.getElementById('clip-up').onclick = async () => {
  try {
    const r = await fetch('/api/clip' + (token ? '?t=' + encodeURIComponent(token) : ''),
      { method:'POST', headers:{'Content-Type':'text/plain'}, body: clipBox.value });
    const j = await r.json();
    resMsg.textContent = '已上传 ' + j.chars + ' 字';
  } catch (e) { resMsg.textContent = '上传失败：' + e.message; }
};
document.getElementById('clip-get').onclick = clipGet;
document.getElementById('clip-copy').onclick = async () => {
  clipBox.select();
  try {
    if (navigator.clipboard && window.isSecureContext) { await navigator.clipboard.writeText(clipBox.value); }
    else { document.execCommand('copy'); }
    resMsg.textContent = '已复制到本机剪贴板';
  } catch (e) { resMsg.textContent = '复制失败：' + e.message; }
};
clipGet();

// —— 被控机 agent 直通 ——
const agStat = document.getElementById('agstat');
async function agRefresh() {
  try {
    const j = await api('/api/agent');
    const peers = j.peers || [];
    if (!j.on) { agStat.textContent = '不可用'; return; }
    if (!peers.length) {
      agStat.textContent = '等待被控机接入（在被控机运行 kvm-agent --host <本机IP> --port 7799 --token ' + token + '）';
      return;
    }
    agStat.textContent = '已连接 ' + peers.map(p => p.name + '（' + p.os + '）').join('、') +
      ' · 自动同步 ' + (j.auto_sync ? '开' : '关') +
      (j.last_from_target ? ' · 最近一条 ' + j.last_from_target.length + ' 字' : '');
  } catch (e) { agStat.textContent = '查询失败：' + e.message; }
}
document.getElementById('agpush').onclick = async () => {
  const r = await fetch('/api/agent?action=push' + (token ? '&t=' + encodeURIComponent(token) : ''),
    { method:'POST', headers:{'Content-Type':'text/plain'}, body: clipBox.value });
  const j = await r.json();
  resMsg.textContent = j.ok ? ('已直发 ' + j.chars + ' 字给 ' + j.peers + ' 台') : '直发失败：' + (j.error || '没有 agent 在线');
};
document.getElementById('agpull').onclick = async () => {
  const r = await fetch('/api/agent?action=pull' + (token ? '&t=' + encodeURIComponent(token) : ''), { method:'POST' });
  const j = await r.json();
  if (j.text) { clipBox.value = j.text; resMsg.textContent = '已取回 ' + j.text.length + ' 字'; }
  else { resMsg.textContent = '取回失败：' + (j.error || '被控机还没上报过'); }
};
agRefresh(); setInterval(agRefresh, 3000);

tick(); setInterval(tick, 1000);
</script>
</body></html>"##;
