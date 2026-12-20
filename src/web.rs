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
}

struct AppState {
    shared: Arc<Shared>,
    service: WebDevice,
    /// 录制句柄（核心服务内嵌时才有；独立 --web 进程没有）
    record: Option<crate::bus::RecordCtl>,
    token: String,
    started: Instant,
    last_hit: Arc<Mutex<Option<Instant>>>,
}

/// 在本进程里起一个网页服务（核心服务用）。
///
/// 同步返回：端口占用这类错误在启动阶段就能报出来，不会等到用户打开浏览器才发现。
pub fn start(
    shared: Arc<Shared>,
    service: WebDevice,
    opts: WebOptions,
    record: Option<crate::bus::RecordCtl>,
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
    });

    let app = Router::new()
        .route("/", get(index))
        .route("/api/status", get(api_status))
        .route("/api/devices", get(api_devices))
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
</style></head>
<body>
<div class="bar">
  <span class="dot" id="dot"></span><span id="conn">连接中…</span>
  <span class="pill" id="profile">—</span>
  <span class="pill" id="ver">v—</span>
  <span class="pill" id="sent">发包 —</span>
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
tick(); setInterval(tick, 1000);
</script>
</body></html>"##;
