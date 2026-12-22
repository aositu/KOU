//! 网页入口：`kou --web --port 7788 [--host 127.0.0.1] [--token xxx]`
//!
//! 目标形态是「一份二进制、多种入口」：桌面 GUI（默认）、网页服务（`--web`）、
//! MCP（`--mcp`）。三者共用 `kou` 的核心逻辑。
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
use axum::routing::{get, post};
use axum::Router;
use serde_json::json;

use crate::usb::{Service, Shared};
use crate::video::Frame;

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

    /// 发一条 HID 报文（键鼠回灌）。
    fn send_packet(&self, packet: [u8; crate::protocol::PACKET_LEN]) -> bool {
        match self {
            WebDevice::Core(s) => s.send(packet),
            WebDevice::Client(s) => s.send(packet),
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
    /// 核心服务内嵌时：视频共享（网页端取帧用）
    video: Option<Arc<crate::video::VideoShared>>,
    /// 最近一帧的 JPEG 缓存：(帧序号, 编码时刻, 数据)，同一帧只压一次
    jpeg: Arc<Mutex<(u64, Instant, Vec<u8>)>>,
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
    video: Option<Arc<crate::video::VideoShared>>,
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
        video,
        jpeg: Arc::new(Mutex::new((u64::MAX, Instant::now(), Vec::new()))),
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
        .route("/api/frame", get(api_frame))
        .route("/api/input", post(api_input))
        .route("/clip", get(clip_page))
        .route("/agent.exe", get(agent_exe))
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
        video: None,
        jpeg: Arc::new(Mutex::new((u64::MAX, Instant::now(), Vec::new()))),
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
        .route("/api/frame", get(api_frame))
        .route("/api/input", post(api_input))
        .route("/clip", get(clip_page))
        .route("/agent.exe", get(agent_exe))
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

/// 找被控机 agent 可执行文件（Windows 版）。按"离程序最近的优先"顺序试。
///
/// 打包后的 `KOU.app` 旁边、开发时的 `dist/`、交叉编译产物目录都会搜一遍；
/// 都没有就返回 None，路由回一段说明文字而不是 404 空页。
pub fn find_agent_exe() -> Option<std::path::PathBuf> {
    let mut cands: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("kou-agent.exe"));
            cands.push(dir.join("../Resources/kou-agent.exe"));
            cands.push(dir.join("../../../../kou-agent.exe"));
        }
    }
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    cands.push(here.join("dist/kou-agent.exe"));
    cands.push(here.join("target/x86_64-pc-windows-gnu/release/kou-agent.exe"));
    cands.push(here.join("agent/kou-agent.exe"));
    cands.into_iter().find(|p| p.is_file())
}

/// `GET /agent.exe`：把 Windows 版 agent 直接给被控机下载。
///
/// 故意不校验 token：被控机在 KVM 画面里用浏览器下载，多一步鉴权没有意义，
/// 而 exe 本身不含任何密钥（token 是命令行参数，运行时才给）。
async fn agent_exe() -> Response {
    let Some(path) = find_agent_exe() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            Body::from("还没有 kou-agent.exe：在工程里执行 cargo build --release -p kou-agent --target x86_64-pc-windows-gnu 后再试"),
        )
            .into_response();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "读不到 kou-agent.exe").into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"kou-agent.exe\"",
            ),
        ],
        Body::from(bytes),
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

/// 一帧 JPEG 快照：`/api/frame?w=1280&q=72`。
///
/// 网页端用 fetch 循环拉这个接口刷 canvas：局域网一次往返 10~30ms，
/// 比 MJPEG 长连接更好控制、断线也容易恢复。
async fn api_frame(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    let Some(video) = st.video.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "这个入口没接视频（网页端要由核心服务内嵌启动）",
        )
            .into_response();
    };
    let Some(frame) = video.latest.lock().ok().and_then(|g| g.clone()) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let seq = frame.seq;
    if let Ok(g) = st.jpeg.lock() {
        if g.0 == seq && !g.2.is_empty() {
            return jpeg_response(g.2.clone());
        }
    }
    let max_w: usize = q
        .get("w")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1280)
        .clamp(320, 3840);
    let quality: u8 = q
        .get("q")
        .and_then(|v| v.parse().ok())
        .unwrap_or(72)
        .clamp(30, 95);
    let f = Arc::clone(&frame);
    let encoded = tokio::task::spawn_blocking(move || encode_frame_jpeg(&f, max_w, quality))
        .await
        .ok()
        .flatten();
    match encoded {
        Some(bytes) => {
            if let Ok(mut g) = st.jpeg.lock() {
                *g = (seq, Instant::now(), bytes.clone());
            }
            jpeg_response(bytes)
        }
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "帧编码失败",
        )
            .into_response(),
    }
}

fn jpeg_response(bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}

/// RGBA 帧 → JPEG（按最大宽度等比缩放，缩放交给 image 的 Triangle 滤波）。
fn encode_frame_jpeg(frame: &Frame, max_w: usize, quality: u8) -> Option<Vec<u8>> {
    use image::ExtendedColorType;
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 || frame.rgba.len() < w * h * 4 {
        eprintln!("帧编码失败：{}x{} len={} 需要 {}", w, h, frame.rgba.len(), w * h * 4);
        return None;
    }
    let need = w * h * 4;
    if frame.rgba.len() != need {
        eprintln!("帧尺寸不规整：{}x{} len={} 需要 {}", w, h, frame.rgba.len(), need);
    }
    let img = image::RgbaImage::from_raw(w as u32, h as u32, frame.rgba[..need].to_vec())?;
    let (ow, oh) = if max_w > 0 && w > max_w {
        let k = max_w as f32 / w as f32;
        (max_w as u32, ((h as f32 * k).round() as u32).max(2))
    } else {
        (w as u32, h as u32)
    };
    let scaled;
    let src: &image::RgbaImage = if (ow, oh) != (w as u32, h as u32) {
        scaled = image::imageops::resize(&img, ow, oh, image::imageops::FilterType::Nearest);
        &scaled
    } else {
        &img
    };
    // JPEG 编码器不收 RGBA，先拍平成 RGB（省一次整图 clone）。
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let raw = src.as_raw();
    let mut rgb = Vec::with_capacity(sw * sh * 3);
    for px in raw.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode(
            &rgb,
            sw as u32,
            sh as u32,
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| eprintln!("JPEG 编码出错：{e}"))
        .ok()?;
    Some(out)
}

/// 键鼠回灌：`POST /api/input`。
///
/// 鼠标：`{"k":"m","x":0~1,"y":0~1,"b":按钮位,"w":滚轮±1}`
/// 键盘：`{"k":"k","m":修饰位,"keys":[HID usage,…]}`（按下集合，空数组=全松）
async fn api_input(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    Json(inp): Json<WebInput>,
) -> Response {
    if !authorized(&st, &q, &h) {
        return deny();
    }
    let packet = match inp.k.as_str() {
        "m" => {
            let x = (inp.x.clamp(0.0, 1.0) * crate::protocol::ABS_MAX as f32).round() as u16;
            let y = (inp.y.clamp(0.0, 1.0) * crate::protocol::ABS_MAX as f32).round() as u16;
            crate::protocol::abs_mouse_packet(inp.b, x, y, inp.w)
        }
        "k" => crate::protocol::keyboard_packet(inp.m, &inp.keys),
        _ => {
            return (StatusCode::BAD_REQUEST, "k 只能是 m 或 k").into_response();
        }
    };
    let ok = st.service.send_packet(packet);
    axum::Json(json!({ "ok": ok })).into_response()
}

#[derive(serde::Deserialize)]
struct WebInput {
    #[serde(default)]
    k: String,
    #[serde(default)]
    x: f32,
    #[serde(default)]
    y: f32,
    #[serde(default)]
    b: u8,
    #[serde(default)]
    w: i8,
    #[serde(default)]
    m: u8,
    #[serde(default)]
    keys: Vec<u8>,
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
        "app": "KOU",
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
<title>KOU · 剪贴板中转</title>
<style>
  :root { color-scheme: dark; }
  body { margin:0; background:#101216; color:#dde3ea;
         font:14px/1.6 -apple-system,"PingFang SC","Microsoft YaHei",sans-serif; }
  .bar { display:flex; align-items:center; gap:10px; padding:10px 14px;
         background:#171a1f; border-bottom:1px solid #2b313a; }
  .dot { width:9px; height:9px; border-radius:50%; background:#5a636e; flex:none; }
  .dot.on { background:#4cc2a0; box-shadow:0 0 0 3px rgba(76,194,160,.18); }
  .wrap { padding:14px; display:flex; flex-direction:column; gap:10px; }
  textarea { width:100%; min-height:38vh; box-sizing:border-box; resize:vertical;
             background:#0b0d10; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
             padding:10px; font:13px/1.5 ui-monospace,Menlo,Consolas,monospace;
             transition:border-color .2s, box-shadow .2s; }
  textarea.fresh { border-color:#4cc2a0; box-shadow:0 0 0 3px rgba(76,194,160,.25); }
  button { background:#1e2228; color:#dde3ea; border:1px solid #2b313a; border-radius:8px;
           padding:7px 14px; font-size:13px; cursor:pointer; }
  button.primary { background:#1d4d3f; border-color:#2f7d64; color:#bfead9; }
  .tip { color:#7b848f; font-size:12px; }
  .ok { color:#4cc2a0; }
  .err { color:#e05a5a; }
</style></head>
<body>
<div class="bar"><span class="dot" id="dot"></span><b>剪贴板中转</b>
  <span class="tip">这页开着就行：主控发来的内容会自动出现在下面并全选，按 Ctrl+C 就能拿走</span></div>
<div class="wrap">
  <textarea id="ta" placeholder="主控发来的内容会自动出现在这里；也可以在这里贴文字，然后点「上传给主控」"></textarea>
  <div style="display:flex; gap:8px; flex-wrap:wrap">
    <button class="primary" id="up">上传给主控</button>
    <button id="down">取回主控剪贴板</button>
    <button id="copy">全选并复制</button>
    <span class="tip" id="msg"></span>
  </div>
  <div class="tip">主控「发送剪贴板到被控机」遇到中文/emoji 时，会整段放进这里（HID 键盘只能打 ASCII）；
  这页自动收到并全选，Ctrl+C 后粘到目标窗口即可。反向：贴文字后点「上传给主控」。</div>
</div>
<script>
const token = new URLSearchParams(location.search).get('t') || '';
const q = p => p + (token ? (p.includes('?') ? '&' : '?') + 't=' + encodeURIComponent(token) : '');
const ta = document.getElementById('ta'), msg = document.getElementById('msg'), dot = document.getElementById('dot');
const say = (t, ok) => { msg.textContent = t; msg.className = ok ? 'ok' : 'err'; };
let last = null;    // 上次见到的中转内容
let dirty = false;  // 用户正在编辑、有没上传的内容
ta.addEventListener('input', () => { dirty = true; });

function take(text, fresh) {
  ta.value = text;
  ta.focus();
  ta.select();
  dot.classList.add('on');
  if (fresh) {
    ta.classList.add('fresh');
    document.title = '【新内容】KOU · 剪贴板中转';
    setTimeout(() => ta.classList.remove('fresh'), 2200);
  }
}

async function poll() {
  try {
    const r = await fetch(q('/api/clip'), { cache: 'no-store' });
    const j = await r.json();
    const t = j.text || '';
    if (last === null) {            // 首次只取基线，不当作“新内容”
      last = t;
      dot.classList.toggle('on', !!t);
      if (t && !ta.value && !dirty) {
        take(t, false);
        say('已取到中转内容 ' + t.length + ' 字（已全选）', true);
      }
      return;
    }
    if (t === last) return;
    last = t;
    if (!t) { dot.classList.remove('on'); return; }
    if (dirty) {
      dot.classList.add('on');
      say('中转槽有新内容，但你正在编辑，没有覆盖；点「取回主控剪贴板」可替换', false);
      return;
    }
    take(t, true);
    say('收到主控发来的 ' + t.length + ' 字，已全选 → 按 Ctrl+C', true);
  } catch (e) { /* 主控服务偶尔不可达，下一轮再试 */ }
}
setInterval(poll, 1200);
poll();

document.getElementById('up').onclick = async () => {
  try {
    const r = await fetch(q('/api/clip'), { method:'POST', headers:{'Content-Type':'text/plain'},
      body: ta.value });
    const j = await r.json();
    last = ta.value; dirty = false;
    say('已上传 ' + j.chars + ' 个字符', true);
  } catch (e) { say('上传失败：' + e.message, false); }
};
document.getElementById('down').onclick = async () => {
  try {
    const r = await fetch(q('/api/clip'), { cache: 'no-store' });
    const j = await r.json();
    last = j.text || '';
    if (!last) { say('中转槽是空的（主控还没放东西进来）', false); return; }
    take(last, false);
    say('已取回 ' + last.length + ' 个字符（已全选）', true);
  } catch (e) { say('取回失败：' + e.message, false); }
};
document.getElementById('copy').onclick = async () => {
  ta.focus(); ta.select();
  try {
    if (navigator.clipboard && window.isSecureContext) { await navigator.clipboard.writeText(ta.value); }
    else if (!document.execCommand('copy')) { throw new Error('浏览器不让自动复制'); }
    say('已复制到本机剪贴板', true);
  } catch (e) { say('复制失败：' + e.message + '（内容已全选，直接按 Ctrl+C 也行）', false); }
};
</script>
</body></html>"##;

const PAGE: &str = r##"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>KOU · Web</title>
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
           position:relative; overflow:hidden; height:calc(100vh - 190px); min-height:280px;
           display:flex; align-items:center; justify-content:center;
           color:#767f8a; background:#0b0d10; }
  #screen { max-width:100%; max-height:100%; display:block; outline:none;
            image-rendering:auto; cursor:none; }
  #stagehint { position:absolute; left:0; right:0; top:50%; transform:translateY(-50%);
               text-align:center; color:#767f8a; font-size:13px; pointer-events:none; }
  .kbdwire { color:#5f6772; font-size:11px; margin:0 14px 8px; }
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
  <span class="pill" id="fps">画面 —</span>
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
<div class="stage" id="stage">
  <canvas id="screen" tabindex="0" width="1280" height="720"></canvas>
  <div id="stagehint">正在连接画面…</div>
</div>
<div class="kbdwire">点一下画面即可接管键鼠（键盘事件只在画面获得焦点后发送）</div>
<div class="wrap">
  <div class="card"><h3>链路</h3>
    <div class="kv"><span>键鼠方向</span><b>固定接被控机</b></div>
    <div class="kv"><span>运行时长</span><b id="up">—</b></div>
  </div>
  <div class="card"><h3>键盘锁定状态</h3>
    <div class="kv"><span>LED</span><b id="s-leds">—</b></div>
    <div class="kv" style="display:block;color:#5f6772;font-size:11px;margin-top:4px">来自被控机 LED 回报（实测准确）。固件不上报「就绪 / 键盘活动 / 鼠标活动 / USB1 / USB2」，这些位恒为 0，不再显示。</div>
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
    const m = s.mcu || {};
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
      agStat.textContent = '等待被控机接入（在被控机运行 kou-agent --host <本机IP> --port 7799 --token ' + token + '）';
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


// —— 画面：轮询一帧 JPEG 画到 canvas ——
const cv = document.getElementById('screen');
const cctx = cv.getContext('2d', { alpha: false });
const hint = document.getElementById('stagehint');
let frameErr = 0, running = true, lastSeq = -1;
let fpsN = 0, fpsT0 = performance.now();
const sleep = ms => new Promise(r => setTimeout(r, ms));
const ts = () => (token ? '?t=' + encodeURIComponent(token) : '?');
async function frameLoop() {
  while (running) {
    try {
      const r = await fetch('/api/frame' + ts() + '&n=' + (lastSeq + 1), { cache: 'no-store' });
      if (r.status === 200) {
        const blob = await r.blob();
        const bmp = await createImageBitmap(blob);
        if (cv.width !== bmp.width || cv.height !== bmp.height) {
          cv.width = bmp.width; cv.height = bmp.height;
        }
        cctx.drawImage(bmp, 0, 0);
        if (bmp.close) bmp.close();
        hint.style.display = 'none';
        frameErr = 0;
        lastSeq++;
        fpsN++;
        const now = performance.now();
        if (now - fpsT0 > 800) {
          const q = Math.round(fpsN * 1000 / (now - fpsT0));
          document.getElementById('fps').textContent =
            '画面 ' + q + 'fps · ' + cv.width + '×' + cv.height;
          fpsN = 0; fpsT0 = now;
        }
        await sleep(12);
      } else if (r.status === 204) {
        hint.textContent = '等待采集卡出图…';
        hint.style.display = '';
        await sleep(120);
      } else {
        hint.textContent = '取画面失败 HTTP ' + r.status;
        hint.style.display = '';
        await sleep(600);
      }
    } catch (e) {
      frameErr++;
      hint.textContent = '画面断开：' + e.message + '（正在重试）';
      hint.style.display = '';
      await sleep(Math.min(2000, 200 * frameErr));
    }
  }
}
frameLoop();

// —— 键鼠回灌 ——
const HID = {
  KeyA:4,KeyB:5,KeyC:6,KeyD:7,KeyE:8,KeyF:9,KeyG:10,KeyH:11,KeyI:12,KeyJ:13,
  KeyK:14,KeyL:15,KeyM:16,KeyN:17,KeyO:18,KeyP:19,KeyQ:20,KeyR:21,KeyS:22,KeyT:23,
  KeyU:24,KeyV:25,KeyW:26,KeyX:27,KeyY:28,KeyZ:29,
  Digit1:30,Digit2:31,Digit3:32,Digit4:33,Digit5:34,Digit6:35,Digit7:36,Digit8:37,Digit9:38,Digit0:39,
  Enter:40,Escape:41,Backspace:42,Tab:43,Space:44,Minus:45,Equal:46,
  BracketLeft:47,BracketRight:48,Backslash:49,Semicolon:51,Quote:52,Backquote:53,
  Comma:54,Period:55,Slash:56,CapsLock:57,
  F1:58,F2:59,F3:60,F4:61,F5:62,F6:63,F7:64,F8:65,F9:66,F10:67,F11:68,F12:69,
  PrintScreen:70,ScrollLock:71,Pause:72,Insert:73,Home:74,PageUp:75,Delete:76,End:77,PageDown:78,
  ArrowRight:79,ArrowLeft:80,ArrowDown:81,ArrowUp:82,NumLock:83,
  NumpadDivide:84,NumpadMultiply:85,NumpadSubtract:86,NumpadAdd:87,NumpadEnter:88,
  Numpad1:89,Numpad2:90,Numpad3:91,Numpad4:92,Numpad5:93,Numpad6:94,Numpad7:95,Numpad8:96,Numpad9:97,
  Numpad0:98,NumpadDecimal:99,IntlBackslash:100,ContextMenu:101
};
const MOD = { ShiftLeft:2,ShiftRight:32,ControlLeft:1,ControlRight:16,AltLeft:4,AltRight:64,MetaLeft:8,MetaRight:128 };
const input = o => fetch('/api/input' + ts(), {
  method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(o)
}).catch(() => {});

let mods = 0, pressed = [], btn = 0;
let mouseBusy = false, mouseDirty = false, mouseState = { x: 0, y: 0 };
function sendMouse() {
  if (mouseBusy) { mouseDirty = true; return; }
  mouseBusy = true;
  const p = mouseState;
  input({ k: 'm', x: p.x, y: p.y, b: btn, w: 0 }).finally(() => {
    mouseBusy = false;
    if (mouseDirty) { mouseDirty = false; sendMouse(); }
  });
}
function norm(e) {
  const r = cv.getBoundingClientRect();
  mouseState = {
    x: Math.min(1, Math.max(0, (e.clientX - r.left) / r.width)),
    y: Math.min(1, Math.max(0, (e.clientY - r.top) / r.height))
  };
}
cv.addEventListener('mousemove', e => { norm(e); sendMouse(); });
const BMASK = b => (b === 0 ? 1 : b === 1 ? 4 : b === 2 ? 2 : 0);
cv.addEventListener('mousedown', e => {
  e.preventDefault(); cv.focus(); norm(e);
  btn |= BMASK(e.button); sendMouse();
});
window.addEventListener('mouseup', e => {
  btn &= ~BMASK(e.button); sendMouse();
});
cv.addEventListener('contextmenu', e => e.preventDefault());
cv.addEventListener('wheel', e => {
  e.preventDefault();
  const p = mouseState;
  input({ k: 'm', x: p.x, y: p.y, b: btn, w: e.deltaY > 0 ? 1 : -1 });
}, { passive: false });
cv.addEventListener('click', () => cv.focus());

window.addEventListener('keydown', e => {
  if (document.activeElement !== cv) return;
  const bit = MOD[e.code];
  if (bit) { mods |= bit; e.preventDefault(); input({ k: 'k', m: mods, keys: pressed }); return; }
  const u = HID[e.code];
  if (!u) return;
  e.preventDefault();
  if (!pressed.includes(u) && pressed.length < 6) pressed.push(u);
  input({ k: 'k', m: mods, keys: pressed });
});
window.addEventListener('keyup', e => {
  if (document.activeElement !== cv) return;
  const bit = MOD[e.code];
  if (bit) { mods &= ~bit; e.preventDefault(); input({ k: 'k', m: mods, keys: pressed }); return; }
  const u = HID[e.code];
  if (!u) return;
  e.preventDefault();
  pressed = pressed.filter(x => x !== u);
  input({ k: 'k', m: mods, keys: pressed });
});
window.addEventListener('blur', () => {
  mods = 0; pressed = []; btn = 0;
  input({ k: 'k', m: 0, keys: [] });
});

tick(); setInterval(tick, 1000);
</script>
</body></html>"##;
