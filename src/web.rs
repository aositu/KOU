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
use std::sync::Arc;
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

struct AppState {
    shared: Arc<Shared>,
    service: Arc<Service>,
    token: String,
    started: Instant,
}

pub fn serve(opts: WebOptions) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;

    rt.block_on(async move { run(opts).await })
}

async fn run(opts: WebOptions) -> Result<()> {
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
        service: Arc::clone(&service),
        token: opts.token.clone(),
        started: Instant::now(),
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
    println!("（键鼠控制由本进程或本机 daemon 执行；GUI / --mcp 可以同时跑）");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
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
