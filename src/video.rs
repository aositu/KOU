//! 视频采集：把 MS2131 的 UVC 画面抓成 RGBA 帧。
//!
//! macOS 上走 AVFoundation（nokhwa 的 `input-native` 后端），不需要 ffmpeg。
//! 采集线程只保留「最新一帧」，UI 按自己的刷新节奏取，天然背压、不会堆积。
//!
//! 解码分工：
//!   * MJPEG  → `image`（zune-jpeg，纯 Rust，不依赖 cmake/nasm）
//!   * YUYV   → 手写 YCbCr→RGB（USB2 带宽下 UVC 常给这路）
//!   * RAWRGB → 直接展开
//!
//! 之所以不用 nokhwa 内置解码器：它的默认解码依赖 mozjpeg，编译需要 cmake/nasm，
//! 在没装 brew 的机器上会直接编译失败。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use nokhwa::pixel_format::RgbAFormat;
use nokhwa::utils::{
    ApiBackend, CameraFormat, CameraIndex, CameraInfo, FrameFormat, RequestedFormat,
    RequestedFormatType, Resolution,
};
use nokhwa::Camera;

pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// 停止采集时最多等多久让线程收尾。
const STOP_TIMEOUT: Duration = Duration::from_millis(1500);

/// 摄像头下拉框的一项。
#[derive(Debug, Clone)]
pub struct CameraEntry {
    pub index: CameraIndex,
    pub label: String,
    /// 疑似 UVC 采集卡（MS2131 / ast-kvm / USB Video / 采集 等关键字）。
    pub likely_uvc: bool,
}

impl CameraEntry {
    pub fn display(&self) -> String {
        if self.likely_uvc {
            format!("★ {}", self.label)
        } else {
            self.label.clone()
        }
    }
}

/// 列系统里的摄像头（枚举本身不需要相机权限）。
pub fn list_cameras() -> Result<Vec<CameraEntry>> {
    match crate::offmain::run(list_cameras_raw) {
        Some(res) => res,
        None => Err(anyhow!("枚举摄像头时后台线程异常退出")),
    }
}

fn list_cameras_raw() -> Result<Vec<CameraEntry>> {
    let infos =
        nokhwa::query(ApiBackend::AVFoundation).map_err(|e| anyhow!("枚举摄像头失败：{e}"))?;
    Ok(infos
        .into_iter()
        .map(|info: CameraInfo| {
            let name = info.human_name();
            let desc = info.description().to_string();
            let hay = format!("{name} {desc}").to_lowercase();
            let likely_uvc = [
                "ms2131",
                "ast-kvm",
                "usb video",
                "uvc camera",
                "uvc capture",
                "hdmi",
                "video capture",
                "capture card",
                "采集",
                "视频捕获",
            ]
            .iter()
            .any(|k| hay.contains(k));
            CameraEntry {
                index: info.index().clone(),
                label: if desc.is_empty() || desc == name {
                    name
                } else {
                    format!("{name}（{desc}）")
                },
                likely_uvc,
            }
        })
        .collect())
}

/// 一帧解码好的画面。
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub seq: u64,
    /// 采集时刻（host clock，秒）。录像的 PTS 必须用它，不能用"推送时刻"，
    /// 否则帧在队列里积压时会出现重复/倒序时间戳，AVAssetWriter 直接报 -16364。
    pub host: f64,
}

/// 采集线程与 UI 之间共享的状态。
pub struct VideoShared {
    pub latest: Mutex<Option<Arc<Frame>>>,
    pub error: Mutex<Option<String>>,
    pub format: Mutex<Option<String>>,
    pub fps: AtomicU32,
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
}

impl VideoShared {
    pub fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            error: Mutex::new(None),
            format: Mutex::new(None),
            fps: AtomicU32::new(0),
            frames: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    pub fn take(&self) -> Option<Arc<Frame>> {
        self.latest.lock().ok()?.clone()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok()?.clone()
    }

    pub fn format(&self) -> Option<String> {
        self.format.lock().ok()?.clone()
    }
}

impl VideoShared {
    /// 远端（核心服务总线）送来的帧：只更新最新帧与计数，其余交给 UI 读。
    pub fn publish(&self, frame: Frame) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut slot) = self.latest.lock() {
            *slot = Some(Arc::new(frame));
        }
    }

    pub fn set_error(&self, msg: Option<String>) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = msg;
        }
    }

    pub fn set_format(&self, msg: Option<String>) {
        if let Ok(mut slot) = self.format.lock() {
            *slot = msg;
        }
    }
}

/// 一条采集链路；Drop 或 `stop()` 会结束采集线程。
pub struct VideoLink {
    pub shared: Arc<VideoShared>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    done: crossbeam_channel::Receiver<()>,
}

impl VideoLink {
    /// 启动采集。失败时的 error 已经是给人看的中文提示。
    pub fn start(entry: CameraEntry, notify: Notify, want: Option<(u32, u32)>) -> Result<Self> {
        let shared = Arc::new(VideoShared::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);

        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::Builder::new()
            .name("kvm-video".into())
            .spawn(move || {
                capture_loop(entry, thread_shared, thread_stop, notify, want);
                let _ = done_tx.send(());
            })
            .context("无法创建采集线程")?;

        Ok(Self {
            shared,
            stop,
            join: Some(join),
            done: done_rx,
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // frame_raw 可能正卡着，等一小会儿；等不到就放弃 join，让线程随进程结束。
        if self.done.recv_timeout(STOP_TIMEOUT).is_ok() {
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        } else {
            self.join.take();
        }
    }
}

impl Drop for VideoLink {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 相机 + 已生效格式。
struct Session {
    camera: Camera,
    width: usize,
    height: usize,
    format: FrameFormat,
    desc: String,
}

fn capture_loop(
    entry: CameraEntry,
    shared: Arc<VideoShared>,
    stop: Arc<AtomicBool>,
    notify: Notify,
    want: Option<(u32, u32)>,
) {
    let mut session = match open_camera(&entry, want) {
        Ok(s) => s,
        Err(e) => {
            set_error(&shared, &notify, e.to_string());
            return;
        }
    };
    if let Ok(mut slot) = shared.format.lock() {
        *slot = Some(session.desc.clone());
    }
    if let Err(e) = session.camera.open_stream() {
        set_error(&shared, &notify, format!("打开视频流失败：{e}"));
        return;
    }
    log::info!("视频流已启动：{}", session.desc);

    let mut last_tick = Instant::now();
    let mut frames_in_window = 0u32;
    let mut rgba: Vec<u8> = Vec::new();
    let mut seq = 0u64;

    while !stop.load(Ordering::Relaxed) {
        match session.camera.frame_raw() {
            Ok(raw) => match decode(session.format, session.width, session.height, &raw, &mut rgba) {
                Ok(()) => {
                    seq += 1;
                    let buf = std::mem::take(&mut rgba);
                    let frame = Arc::new(Frame {
                        width: session.width,
                        height: session.height,
                        rgba: buf,
                        seq,
                        host: crate::record::host_now(),
                    });
                    if let Ok(mut slot) = shared.latest.lock() {
                        if slot.is_some() {
                            shared.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        *slot = Some(frame);
                    }
                    shared.frames.fetch_add(1, Ordering::Relaxed);
                    frames_in_window += 1;
                    (notify)();

                    if last_tick.elapsed() >= Duration::from_millis(1000) {
                        let fps = frames_in_window as f32 / last_tick.elapsed().as_secs_f32();
                        shared.fps.store(fps.round() as u32, Ordering::Relaxed);
                        frames_in_window = 0;
                        last_tick = Instant::now();
                    }
                }
                Err(e) => {
                    set_error(&shared, &notify, e.to_string());
                    std::thread::sleep(Duration::from_millis(200));
                }
            },
            Err(e) => {
                // 断流或设备拔出：歇一下再试，别空转
                set_error(&shared, &notify, format!("取帧失败：{e}"));
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    let _ = session.camera.stop_stream();
    log::info!("视频流已停止");
}

fn set_error(shared: &Arc<VideoShared>, notify: &Notify, msg: String) {
    log::warn!("{msg}");
    if let Ok(mut slot) = shared.error.lock() {
        *slot = Some(msg);
    }
    (notify)();
}

/// 相机格式候选表，按优先级从高到低。
///
/// 踩过的坑：macOS 上 nokhwa 的 AVFoundation 后端**不支持 MJPEG**（请求 MJPEG 会
/// 直接 "Cannot fulfill request"），而且 `compatible_camera_formats()` 在
/// `RequestedFormatType::None` 下返回空表。所以不能靠枚举挑格式，改成
/// 「拿 `Closest` 逐个候选去试，第一个真能开起来的就用」。
///
/// 实测（MS2131，USB3 链路）：1920x1080 YUYV@30 可以稳定跑到 59fps，
/// 解码 5.4ms/帧，所以默认就上 1080p。
const CANDIDATE_FORMATS: &[(u32, u32, u32, FrameFormat)] = &[
    (1920, 1080, 30, FrameFormat::YUYV),
    (1920, 1080, 30, FrameFormat::MJPEG),
    (1600, 1200, 30, FrameFormat::YUYV),
    (1920, 1080, 30, FrameFormat::RAWRGB),
    (1280, 720, 30, FrameFormat::YUYV),
    (1280, 720, 30, FrameFormat::MJPEG),
    (1024, 768, 30, FrameFormat::YUYV),
    (800, 600, 30, FrameFormat::YUYV),
    (640, 480, 30, FrameFormat::YUYV),
    (1280, 720, 30, FrameFormat::RAWRGB),
    (640, 480, 30, FrameFormat::RAWRGB),
];

/// 解析 "1920x1080" / "1920X1080" / "1920*1080"。
pub fn parse_size(s: &str) -> Option<(u32, u32)> {
    let low = s.to_lowercase();
    let (w, h) = low.split_once(['x', '*', '×'])?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    // 采集卡上限 1920x1080，别让配置写出一个不可能的值
    if !(160..=1920).contains(&w) || !(120..=1080).contains(&h) {
        return None;
    }
    Some((w, h))
}

/// 用户指定了分辨率时：先把这一档的几种像素格式排在前面，其余候选留作回退。
///
/// 不能只试指定档——有些档位在特定像素格式下开不起来（MJPEG 在 macOS 上直接
/// 被 AVFoundation 拒），只试一档会得到"打不开"，回退到可用格式比报错好。
fn candidates_for(want: Option<(u32, u32)>) -> Vec<(u32, u32, u32, FrameFormat)> {
    let base: Vec<(u32, u32, u32, FrameFormat)> = CANDIDATE_FORMATS.to_vec();
    let Some((w, h)) = want else {
        return base;
    };
    let mut out: Vec<(u32, u32, u32, FrameFormat)> = Vec::with_capacity(base.len() + 2);
    for fmt in [FrameFormat::YUYV, FrameFormat::MJPEG, FrameFormat::RAWRGB] {
        for fps in [30u32, 60u32] {
            out.push((w, h, fps, fmt));
        }
    }
    for item in base {
        if !(item.0 == w && item.1 == h) {
            out.push(item);
        }
    }
    out
}

fn open_camera(entry: &CameraEntry, want: Option<(u32, u32)>) -> Result<Session> {
    let mut last_err: Option<String> = None;
    let mut fallback: Option<(Camera, CameraFormat)> = None;

    let table = candidates_for(want);
    // 指定了分辨率时，第一档协商成功就收（用户本来也不是要 1080p 以外的档）
    let user_pick = want.is_some();
    for (w, h, fps, fmt) in table {
        let want = CameraFormat::new(Resolution::new(w, h), fmt, fps);
        let request =
            RequestedFormat::new::<RgbAFormat>(RequestedFormatType::Closest(want));
        match Camera::with_backend(entry.index.clone(), request, ApiBackend::AVFoundation) {
            Ok(camera) => {
                let got = camera.camera_format();
                let res = got.resolution();
                if res.width() == w && res.height() == h {
                    log::info!("打开采集卡：{}", describe_format(&got));
                    return Ok(Session {
                        width: res.width() as usize,
                        height: res.height() as usize,
                        format: got.format(),
                        desc: describe_format(&got),
                        camera,
                    });
                }
                // 协商降级了：先记着，继续找更贴近的候选
                log::debug!(
                    "候选 {} 被降级成 {}，继续尝试",
                    describe_format(&want),
                    describe_format(&got)
                );
                if user_pick {
                    // 用户选定档位：协商成功就用它（哪怕被系统微调了一档），不再扫全表
                    let (cw, ch) = (got.resolution().width(), got.resolution().height());
                    log::info!(
                        "打开采集卡（按用户档位 {}x{}，实际 {}x{}）：{}",
                        w,
                        h,
                        cw,
                        ch,
                        describe_format(&got)
                    );
                    return Ok(Session {
                        width: cw as usize,
                        height: ch as usize,
                        format: got.format(),
                        desc: describe_format(&got),
                        camera,
                    });
                }
                if fallback.is_none() {
                    fallback = Some((camera, got));
                }
            }
            Err(e) => last_err = Some(e.to_string()),
        }
    }

    if let Some((camera, got)) = fallback {
        let res = got.resolution();
        log::info!("打开采集卡（降级）：{}", describe_format(&got));
        return Ok(Session {
            width: res.width() as usize,
            height: res.height() as usize,
            format: got.format(),
            desc: describe_format(&got),
            camera,
        });
    }

    Err(anyhow!(
        "打开摄像头失败：{}\n\
         请确认：① 采集卡已插好；② 已在「系统设置 › 隐私与安全性 › 相机」里允许本 App\
         （用 .app 启动才会有这一条权限记录）。",
        last_err.unwrap_or_else(|| "所有候选格式都协商失败".into())
    ))
}

fn describe_format(f: &CameraFormat) -> String {
    format!(
        "{}x{} @{}fps {}",
        f.resolution().width(),
        f.resolution().height(),
        f.frame_rate(),
        f.format()
    )
}

/// 解码一帧到 RGBA（`out` 复用，避免每帧分配）。
fn decode(
    format: FrameFormat,
    w: usize,
    h: usize,
    data: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    match format {
        FrameFormat::MJPEG => decode_mjpeg(data, out),
        FrameFormat::YUYV => {
            require_len(data.len(), w * h * 2, format)?;
            yuyv_to_rgba(data, out);
            Ok(())
        }
        FrameFormat::RAWRGB => {
            require_len(data.len(), w * h * 3, format)?;
            rgb24_to_rgba(data, out);
            Ok(())
        }
        FrameFormat::GRAY => {
            require_len(data.len(), w * h, format)?;
            gray_to_rgba(data, out);
            Ok(())
        }
        FrameFormat::NV12 | FrameFormat::RAWBGR => Err(anyhow!(
            "暂不支持的像素格式 {format}，请在相机设置里换一路 MJPEG / YUYV"
        )),
    }
}

fn require_len(actual: usize, expected: usize, format: FrameFormat) -> Result<()> {
    if actual < expected {
        return Err(anyhow!(
            "{format} 数据长度不足：{actual} < {expected}"
        ));
    }
    Ok(())
}

fn decode_mjpeg(data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let img = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg)
        .map_err(|e| anyhow!("JPEG 解码失败：{e}"))?;
    let rgb = img.to_rgb8();
    out.clear();
    out.reserve(rgb.as_raw().len() / 3 * 4);
    for px in rgb.as_raw().chunks_exact(3) {
        out.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
    }
    Ok(())
}

fn yuyv_to_rgba(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(data.len() / 2 * 4);
    for chunk in data.chunks_exact(4) {
        let y0 = chunk[0] as f32;
        let u = chunk[1] as f32 - 128.0;
        let y1 = chunk[2] as f32;
        let v = chunk[3] as f32 - 128.0;
        for y in [y0, y1] {
            let r = y + 1.402 * v;
            let g = y - 0.344_136 * u - 0.714_136 * v;
            let b = y + 1.772 * u;
            out.extend_from_slice(&[
                r.clamp(0.0, 255.0) as u8,
                g.clamp(0.0, 255.0) as u8,
                b.clamp(0.0, 255.0) as u8,
                0xFF,
            ]);
        }
    }
}

fn rgb24_to_rgba(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(data.len() / 3 * 4);
    for px in data.chunks_exact(3) {
        out.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
    }
}

fn gray_to_rgba(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(data.len() * 4);
    for g in data {
        out.extend_from_slice(&[*g, *g, *g, 0xFF]);
    }
}

/// 视频区域里的归一化坐标（0..1）→ 绝对鼠标坐标（0..=0x7FFF）。
#[allow(dead_code)]
pub fn normalized_to_abs(nx: f32, ny: f32) -> (u16, u16) {
    let nx = nx.clamp(0.0, 1.0);
    let ny = ny.clamp(0.0, 1.0);
    (
        (nx * crate::protocol::ABS_MAX as f32).round() as u16,
        (ny * crate::protocol::ABS_MAX as f32).round() as u16,
    )
}

/// 在容器里按画面比例算「信箱式」显示矩形，返回 (x, y, w, h)。
pub fn fit_rect(
    container_w: f32,
    container_h: f32,
    video_w: usize,
    video_h: usize,
    stretch: bool,
) -> (f32, f32, f32, f32) {
    if stretch || video_w == 0 || video_h == 0 {
        return (0.0, 0.0, container_w.max(1.0), container_h.max(1.0));
    }
    let scale = (container_w / video_w as f32).min(container_h / video_h as f32);
    let w = video_w as f32 * scale;
    let h = video_h as f32 * scale;
    ((container_w - w) * 0.5, (container_h - h) * 0.5, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 信箱布局保持比例并居中() {
        let (x, y, w, h) = fit_rect(1000.0, 1000.0, 1920, 1080, false);
        assert!((w - 1000.0).abs() < 0.01);
        assert!((h - 562.5).abs() < 0.01);
        assert!(x.abs() < 0.01);
        assert!((y - 218.75).abs() < 0.01);
    }

    #[test]
    fn 拉伸模式铺满容器() {
        let (x, y, w, h) = fit_rect(800.0, 600.0, 1920, 1080, true);
        assert_eq!((x, y, w, h), (0.0, 0.0, 800.0, 600.0));
    }

    #[test]
    fn 归一化坐标映射到绝对值() {
        assert_eq!(normalized_to_abs(0.0, 0.0), (0, 0));
        assert_eq!(normalized_to_abs(1.0, 1.0), (0x7FFF, 0x7FFF));
        assert_eq!(normalized_to_abs(0.5, 0.5), (16384, 16384));
        assert_eq!(normalized_to_abs(-3.0, 9.0), (0, 0x7FFF));
    }

    #[test]
    fn yuyv转rgba长度与亮度正确() {
        let data = [16u8, 128, 235, 128]; // 黑、白各一像素
        let mut out = Vec::new();
        yuyv_to_rgba(&data, &mut out);
        assert_eq!(out.len(), 8);
        assert!(out[0] < 20 && out[4] > 230);
        assert_eq!(out[3], 0xFF);
    }

    #[test]
    fn 数据长度不足会报错() {
        let mut out = Vec::new();
        assert!(decode(FrameFormat::YUYV, 1920, 1080, &[0; 16], &mut out).is_err());
        assert!(decode(FrameFormat::NV12, 2, 2, &[0; 8], &mut out).is_err());
    }

    #[test]
    fn 格式描述可读() {
        let f = CameraFormat::new(
            nokhwa::utils::Resolution::new(1920, 1080),
            FrameFormat::MJPEG,
            30,
        );
        assert_eq!(describe_format(&f), "1920x1080 @30fps MJPEG");
    }
}

/// 画面来源：本进程直接抓采集卡，或者从核心服务总线收帧。
pub enum VideoSource {
    Local(VideoLink),
    Remote(Arc<VideoShared>),
}

impl VideoSource {
    pub fn shared(&self) -> &Arc<VideoShared> {
        match self {
            VideoSource::Local(link) => &link.shared,
            VideoSource::Remote(shared) => shared,
        }
    }

    pub fn stop(&mut self) {
        if let VideoSource::Local(link) = self {
            link.stop();
        }
    }
}
