//! 屏幕录制：AVAssetWriter + VideoToolbox 硬件编码，输出 H.264 MP4。
//!
//! 为什么不用别的路：
//!   * MJPEG 直存（零重编码）—— 本机只能从采集卡拿到 YUYV，没有 JPEG 帧；
//!   * x264 软编 —— 1080p60 要吃掉 2~3 个核，还得自己写 MP4 封装；
//!   * ffmpeg —— 本机没有，也不符合单文件 .app 的交付形态。
//!
//! 时间轴：PTS 取 `CACurrentMediaTime()`（host clock），**按真实到达时刻写**，
//! 不假设固定帧率。帧抖动或丢帧时时间轴依然正确，不会越录越飘。

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::{anyhow, Result};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_av_foundation::{
    AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor, AVFileTypeMPEG4,
    AVMediaTypeAudio, AVMediaTypeVideo, AVVideoAverageBitRateKey, AVVideoCodecTypeH264,
    AVVideoCompressionPropertiesKey, AVVideoExpectedSourceFrameRateKey, AVVideoHeightKey,
    AVVideoMaxKeyFrameIntervalKey, AVVideoProfileLevelH264HighAutoLevel, AVVideoProfileLevelKey,
    AVVideoWidthKey,
};
use objc2_core_media::{CMTime, CMTimeFlags};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, CVPixelBuffer, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferPool, CVPixelBufferPoolCreatePixelBuffer, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSError, NSMutableDictionary, NSNumber, NSString, NSURL};
use objc2_quartz_core::CACurrentMediaTime;

use crate::record_audio::{AudioCapture, AudioSink, AudioTap};
use crate::video::Frame;

/// 单调时钟（秒），与 CACurrentMediaTime 同一时钟源。
pub fn host_now() -> f64 {
    unsafe { CACurrentMediaTime() }
}

/// 时间刻度：600 能整除 24/25/30/60，覆盖常用帧率。
const TIMESCALE: i32 = 600;

/// 两条轨共用的时间轴。
///
/// 坑：AVCapture 给的音频时间戳用的是媒体设备时钟（绝对值很大，不是
/// `CACurrentMediaTime()`），视频帧用的是 host clock，两者之间差一个常数。
/// 所以这里做一次「对齐」：把音频首块的时间戳当作媒体轴原点，视频帧的
/// PTS 用 `原点 + (host - 首块到达时的 host)` 换算过去，两条轨才落在同一条轴上。
struct Axis {
    base_host: Option<f64>,
    media_origin: Option<f64>,
    /// 轴是由音频首块定的（= 音频块可以直接写）。
    anchored_by_audio: bool,
}

pub struct SessionStart {
    writer: Retained<AVAssetWriter>,
    axis: Mutex<Axis>,
}

impl SessionStart {
    fn new(writer: Retained<AVAssetWriter>) -> Self {
        Self {
            writer,
            axis: Mutex::new(Axis {
                base_host: None,
                media_origin: None,
                anchored_by_audio: false,
            }),
        }
    }

    fn begin(&self, g: &mut Axis, base_host: f64, media_origin: f64, by_audio: bool) {
        g.base_host = Some(base_host);
        g.media_origin = Some(media_origin);
        g.anchored_by_audio = by_audio;
        unsafe {
            self.writer.startSessionAtSourceTime(cm_time(media_origin));
        }
    }

    /// 音频首块：用它的时间戳当媒体轴原点。
    pub fn audio_anchor(&self, host: f64, first_pts: f64) -> bool {
        let mut g = self.axis.lock().unwrap();
        if g.media_origin.is_some() {
            return g.anchored_by_audio;
        }
        self.begin(&mut g, host, first_pts, true);
        true
    }

    /// 视频帧：返回要写进文件的 PTS（秒，媒体轴）。会话若还没开就自己开。
    pub fn video_pts(&self, host: f64) -> f64 {
        let mut g = self.axis.lock().unwrap();
        if g.media_origin.is_none() {
            self.begin(&mut g, host, 0.0, false);
        }
        let origin = g.media_origin.unwrap_or(0.0);
        let base = g.base_host.unwrap_or(host);
        origin + (host - base)
    }

    /// 音频块能不能写：轴不是音频定的就说明两边对不上，宁可丢声音也不写错时间轴。
    pub fn audio_ok(&self) -> bool {
        self.axis.lock().unwrap().anchored_by_audio
    }

    /// 等音频首块把轴定下来（最多等这么久）。
    fn wait_audio_anchor(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.axis.lock().unwrap().anchored_by_audio {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.axis.lock().unwrap().anchored_by_audio
    }
}

/// `kAudioFormatMPEG4AAC`（'aac '）。objc2 没导出这个常量，手抄四字符码。
const K_AUDIO_FORMAT_MPEG4_AAC: u32 = 0x6161_6320;

pub struct Recorder {
    writer: Retained<AVAssetWriter>,
    input: Retained<AVAssetWriterInput>,
    adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    pool: Option<Retained<CVPixelBufferPool>>,
    path: PathBuf,
    width: usize,
    height: usize,
    session: Arc<SessionStart>,
    frames: u64,
    dropped: u64,
    /// 上一帧写进文件的 PTS（秒），保证严格单调递增。
    last_pts: f64,
    started_at: f64,
    audio_input: Option<Retained<AVAssetWriterInput>>,
    audio_tap: Option<AudioTap>,
    audio_sink: Option<Arc<AudioSink>>,
    audio_note: Option<String>,
}

/// 往可变字典里塞一对键值（键必须是 NSCopying，NSString 满足）。
unsafe fn dict_set(
    dict: &NSMutableDictionary<NSString, AnyObject>,
    key: &NSString,
    value: &AnyObject,
) {
    dict.setObject_forKey(value, ProtocolObject::from_ref(key));
}

/// 同上，但键是 AVFoundation 的 `Option<&NSString>` 常量。
unsafe fn dict_set_opt(
    dict: &NSMutableDictionary<NSString, AnyObject>,
    key: Option<&'static NSString>,
    value: &AnyObject,
) {
    if let Some(k) = key {
        dict.setObject_forKey(value, ProtocolObject::from_ref(k));
    }
}

fn cm_time(seconds: f64) -> CMTime {
    CMTime {
        value: (seconds * TIMESCALE as f64).round() as i64,
        timescale: TIMESCALE,
        flags: CMTimeFlags::Valid,
        epoch: 0,
    }
}

impl Recorder {
    pub fn start(
        dir: &Path,
        width: usize,
        height: usize,
        fps: u32,
        mbps: u32,
        with_audio: bool,
    ) -> Result<Self> {
        crate::config::ensure_dir(dir).map_err(|e| anyhow!(e))?;
        let path = unique_path(dir, "KOU", "mp4");

        unsafe {
            let ns_path = NSString::from_str(&path.to_string_lossy());
            let url = NSURL::fileURLWithPath(&ns_path);
            let file_type = AVFileTypeMPEG4.ok_or_else(|| anyhow!("缺少 MPEG4 文件类型常量"))?;
            let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&url, file_type)
                .map_err(|e| anyhow!("创建录制器失败：{}", e.localizedDescription()))?;

            let settings = NSMutableDictionary::<NSString, AnyObject>::new();
            let codec = AVVideoCodecTypeH264.ok_or_else(|| anyhow!("缺少 H.264 编码常量"))?;
            dict_set(&settings, &NSString::from_str("AVVideoCodecKey"), codec.as_ref());
            dict_set_opt(&settings, AVVideoWidthKey, &NSNumber::new_usize(width));
            dict_set_opt(&settings, AVVideoHeightKey, &NSNumber::new_usize(height));

            let comp = NSMutableDictionary::<NSString, AnyObject>::new();
            dict_set_opt(
                &comp,
                AVVideoAverageBitRateKey,
                &NSNumber::new_u64((mbps as u64) * 1_000_000),
            );
            dict_set_opt(
                &comp,
                AVVideoExpectedSourceFrameRateKey,
                &NSNumber::new_u32(fps),
            );
            dict_set_opt(
                &comp,
                AVVideoMaxKeyFrameIntervalKey,
                &NSNumber::new_u32(fps * 2),
            );
            if let Some(profile) = AVVideoProfileLevelH264HighAutoLevel {
                if let Some(key) = AVVideoProfileLevelKey {
                    dict_set(&comp, key, profile.as_ref());
                }
            }
            dict_set_opt(&settings, AVVideoCompressionPropertiesKey, &comp);

            let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                AVMediaTypeVideo.ok_or_else(|| anyhow!("缺少视频媒体类型常量"))?,
                Some(&settings),
            );
            input.setExpectsMediaDataInRealTime(true);

            let attrs = NSMutableDictionary::<NSString, AnyObject>::new();
            dict_set(
                &attrs,
                &NSString::from_str("PixelFormatType"),
                &NSNumber::new_u32(kCVPixelFormatType_32BGRA as u32),
            );
            dict_set(&attrs, &NSString::from_str("Width"), &NSNumber::new_usize(width));
            dict_set(
                &attrs,
                &NSString::from_str("Height"),
                &NSNumber::new_usize(height),
            );

            let adaptor = AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(
                &input,
                Some(&attrs),
            );

            // 音频轨：先建采集会话（没跑），拿它推荐的编码参数建 input，
            // 必须在 startWriting 之前 addInput。
            let mut audio_input = None;
            let mut audio_capture = None;
            let mut audio_note = None;
            if with_audio {
                match AudioCapture::new() {
                    Ok(cap) => {
                        // 显式要 48kHz / 双声道 AAC 128k：系统推荐值在这张采集卡上
                        // 会给单声道（HDMI 源其实是立体声）。
                        let settings = NSMutableDictionary::<NSString, AnyObject>::new();
                        dict_set(
                            &settings,
                            &NSString::from_str("AVFormatIDKey"),
                            &NSNumber::new_u32(K_AUDIO_FORMAT_MPEG4_AAC),
                        );
                        dict_set(
                            &settings,
                            &NSString::from_str("AVSampleRateKey"),
                            &NSNumber::new_u32(48_000),
                        );
                        dict_set(
                            &settings,
                            &NSString::from_str("AVNumberOfChannelsKey"),
                            &NSNumber::new_u32(2),
                        );
                        dict_set(
                            &settings,
                            &NSString::from_str("AVEncoderBitRateKey"),
                            &NSNumber::new_u32(128_000),
                        );
                        let media = AVMediaTypeAudio
                            .ok_or_else(|| anyhow!("缺少音频媒体类型常量"))?;
                        let ainput = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                            media,
                            Some(&settings),
                        );
                        let _ = &cap; // 会话靠 start() 启动
                        ainput.setExpectsMediaDataInRealTime(true);
                        writer.addInput(&ainput);
                        audio_input = Some(ainput);
                        audio_capture = Some(cap);
                    }
                    Err(e) => audio_note = Some(format!("视频照录，但没有声音：{e}")),
                }
            }

            writer.addInput(&input);
            if !writer.startWriting() {
                let msg = writer
                    .error()
                    .map(|e| e.localizedDescription().to_string())
                    .unwrap_or_else(|| "未知错误".into());
                return Err(anyhow!("启动录制失败：{msg}"));
            }

            let session = Arc::new(SessionStart::new(writer.clone()));

            // 会话已经 startWriting，音频采集这时才真正跑起来。
            let mut audio_tap = None;
            let mut audio_sink = None;
            if let (Some(cap), Some(ainput)) = (audio_capture, audio_input.clone()) {
                let sink = Arc::new(AudioSink {
                    input: ainput,
                    session: session.clone(),
                    blocks: 0.into(),
                    dropped: 0.into(),
                    anchored: Mutex::new(false),
                });
                match cap.start(sink.clone()) {
                    Ok(tap) => {
                        // 等第一个音频块把时间轴定下来，视频帧才有正确的起点
                        if !session.wait_audio_anchor(std::time::Duration::from_millis(400)) {
                            audio_note = Some("没收到音频数据（设备静音或无输入？），本次无声音".into());
                        }
                        audio_tap = Some(tap);
                        audio_sink = Some(sink);
                    }
                    Err(e) => audio_note = Some(format!("视频照录，但没有声音：{e}")),
                }
            }

            Ok(Self {
                writer,
                input,
                adaptor,
                pool: None,
                path,
                width,
                height,
                session,
                frames: 0,
                dropped: 0,
                last_pts: 0.0,
                started_at: CACurrentMediaTime(),
                audio_input,
                audio_tap,
                audio_sink,
                audio_note,
            })
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 录进去的音频块数（0 表示没有声音）。
    pub fn audio_blocks(&self) -> u64 {
        self.audio_sink
            .as_ref()
            .map(|s| s.blocks.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// 音频采集出问题时的说明（没有声音时给用户看）。
    pub fn audio_note(&self) -> Option<&str> {
        self.audio_note.as_deref()
    }

    pub fn elapsed(&self) -> f64 {
        CACurrentMediaTime() - self.started_at
    }

    #[allow(dead_code)]
    pub fn note_dropped(&mut self) {
        self.dropped += 1;
    }

    /// 追加一帧。返回 false 表示编码器暂时不吃（记为丢帧）。
    /// 写入器出问题时的详细信息（domain / code / 底层错误），定位收尾失败用。
    pub fn error_detail(&self) -> Option<String> {
        unsafe {
            let e = self.writer.error()?;
            let mut s = format!(
                "{}（domain={}，code={}，writer.status={:?}）",
                e.localizedDescription(),
                e.domain(),
                e.code(),
                self.writer.status()
            );
            let info = e.userInfo();
            {
                let key = NSString::from_str("NSUnderlyingError");
                if let Some(under) = info.objectForKey(&key) {
                    if let Ok(under) = under.downcast::<NSError>() {
                        s.push_str(&format!(
                            "；底层错误：{}（domain={}，code={}）",
                            under.localizedDescription(),
                            under.domain(),
                            under.code()
                        ));
                    }
                }
            }
            Some(s)
        }
    }

    pub fn push(&mut self, frame: &Frame) -> Result<bool> {
        if frame.width != self.width || frame.height != self.height {
            self.dropped += 1;
            return Ok(false);
        }
        unsafe {
            if !self.input.isReadyForMoreMediaData() {
                self.dropped += 1;
                return Ok(false);
            }

            let pb = self.new_pixel_buffer()?;
            CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0));
            // Frame.rgba 是采集线程已经解好的 RGBA8；这里直接喂 32BGRA 给 VideoToolbox，
            // 色彩空间转换交给系统（比手写 RGBA→YUV 更准，也不会把通道顺序搞反）。
            let base = CVPixelBufferGetBaseAddress(&pb) as *mut u8;
            let stride = CVPixelBufferGetBytesPerRow(&pb);
            if base.is_null() {
                CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
                return Err(anyhow!("像素缓冲没有基地址"));
            }
            rgba_to_bgra(
                &frame.rgba,
                frame.width,
                frame.height,
                base,
                stride,
            );
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));

            // PTS 必须取帧的采集时刻：帧可能在队列里排过队，
            // 用推送时刻会出现重复/倒序时间戳（AVAssetWriter 报 -16364 直接中止）。
            let now = if frame.host > 0.0 {
                frame.host
            } else {
                CACurrentMediaTime()
            };
            let mut secs = self.session.video_pts(now);
            // 兜底：时间戳必须严格递增，哪怕源帧时间撞了也要往前推一格。
            if secs <= self.last_pts {
                secs = self.last_pts + 1.0 / TIMESCALE as f64;
            }
            self.last_pts = secs;
            let pts = cm_time(secs);
            let ok = self.adaptor.appendPixelBuffer_withPresentationTime(&pb, pts);
            if ok {
                self.frames += 1;
            } else {
                self.dropped += 1;
            }
            Ok(ok)
        }
    }

    unsafe fn new_pixel_buffer(&mut self) -> Result<Retained<CVPixelBuffer>> {
        // 不用 adaptor 的像素缓冲池：池有固定容量（默认 6 个），
        // 一旦写盘回调不及时（比如没有 runloop 的线程），池被拿空后
        // CVPixelBufferPoolCreatePixelBuffer 会**永久阻塞**，整个录制线程卡死。
        // 自己建 CVPixelBuffer 慢一点，但永远拿得到，不会卡。
        let use_pool = std::env::var("KOU_RECORD_USE_POOL").is_ok();
        if use_pool {
            if self.pool.is_none() {
                self.pool = self.adaptor.pixelBufferPool();
            }
            if let Some(pool) = &self.pool {
                let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
                let ret = CVPixelBufferPoolCreatePixelBuffer(
                    None,
                    pool,
                    std::ptr::NonNull::from(&mut out),
                );
                if ret == 0 && !out.is_null() {
                    return Ok(Retained::from_raw(out).expect("刚创建的缓冲非空"));
                }
            }
        }
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let ret = objc2_core_video::CVPixelBufferCreate(
            None,
            self.width,
            self.height,
            kCVPixelFormatType_32BGRA,
            None,
            std::ptr::NonNull::from(&mut out),
        );
        if ret != 0 || out.is_null() {
            return Err(anyhow!("创建像素缓冲失败（CVReturn={ret}）"));
        }
        Ok(Retained::from_raw(out).expect("刚创建的缓冲非空"))
    }

    /// 收尾：等文件真正写完再返回。
    pub fn finish(mut self) -> Result<PathBuf> {
        unsafe {
            if self.frames == 0 {
                self.writer.cancelWriting();
                return Err(anyhow!("一帧都没录到，已取消"));
            }
            if let Some(tap) = self.audio_tap.take() {
                tap.stop();
            }
            if let Some(ainput) = &self.audio_input {
                ainput.markAsFinished();
            }
            self.input.markAsFinished();
            let (tx, rx) = mpsc::channel::<()>();
            let block = RcBlock::new(move || {
                let _ = tx.send(());
            });
            self.writer.finishWritingWithCompletionHandler(&block);
            if rx.recv_timeout(std::time::Duration::from_secs(30)).is_err() {
                return Err(anyhow!("等待录制文件写完超时"));
            }
            let status = self.writer.status();
            if status != objc2_av_foundation::AVAssetWriterStatus::Completed {
                let msg = self
                    .writer
                    .error()
                    .map(|e| e.localizedDescription().to_string())
                    .unwrap_or_else(|| format!("状态 {status:?}"));
                return Err(anyhow!("录制收尾失败：{msg}"));
            }
        }
        Ok(self.path.clone())
    }

    pub fn abort(self) {
        if let Some(tap) = &self.audio_tap {
            tap.stop();
        }
        unsafe {
            self.writer.cancelWriting();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn unique_path(dir: &Path, prefix: &str, ext: &str) -> PathBuf {
    let stamp = chrono::Local::now()
        .format(&format!("{prefix}_%Y-%m-%d_%H-%M-%S"))
        .to_string();
    let mut path = dir.join(format!("{stamp}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stamp}_{n}.{ext}"));
        n += 1;
    }
    path
}

/// RGBA8(`Frame.rgba`) → BGRA8 逐行写入 CVPixelBuffer。
///
/// 采集线程输出的是 RGBA，而 VideoToolbox 硬编最稳的输入是 32BGRA，
/// 所以只做一次 R/B 交换即可，YUV 转换交给系统。
///
/// # Safety
/// `dst` 必须指向至少 `height * stride` 字节的可写内存。
pub unsafe fn rgba_to_bgra(
    src: &[u8],
    width: usize,
    height: usize,
    dst: *mut u8,
    stride: usize,
) {
    if src.len() < width * height * 4 {
        return;
    }
    for row in 0..height {
        let s = src.as_ptr().add(row * width * 4);
        let d = dst.add(row * stride);
        for x in 0..width {
            let i = x * 4;
            *d.add(i) = *s.add(i + 2); // B
            *d.add(i + 1) = *s.add(i + 1); // G
            *d.add(i + 2) = *s.add(i); // R
            *d.add(i + 3) = 0xFF; // A
        }
    }
}

/// YUYV(4:2:2) → NV12(4:2:0) 写入两个平面（备用：若将来把 YUYV 原始帧直接喂给录制）。
///
/// YUYV 布局：`Y0 U Y1 V` 每两个像素 4 字节。NV12 色度平面每 2×2 一个 U/V 对，
/// 所以只取偶数行的色度——KVM 画面里看不出行间色度差别，省一半读写。
///
/// # Safety
/// `y_dst` / `uv_dst` 必须指向足够大的可写内存（至少有 `height * y_stride`
/// 与 `(height/2) * uv_stride` 字节）。
pub unsafe fn yuyv_to_nv12(
    src: &[u8],
    width: usize,
    height: usize,
    y_dst: *mut u8,
    y_stride: usize,
    uv_dst: *mut u8,
    uv_stride: usize,
) {
    if src.len() < width * height * 2 {
        return;
    }
    for row in 0..height {
        let srow = row * width * 2;
        let y_row = y_dst.add(row * y_stride);
        let uv_row = uv_dst.add((row / 2) * uv_stride);
        let mut x = 0;
        while x + 1 < width {
            let i = srow + x * 2;
            *y_row.add(x) = src[i];
            *y_row.add(x + 1) = src[i + 2];
            if row % 2 == 0 {
                *uv_row.add(x) = src[i + 1];
                *uv_row.add(x + 1) = src[i + 3];
            }
            x += 2;
        }
        if width % 2 == 1 {
            let i = srow + (width - 1) * 2;
            *y_row.add(width - 1) = src[i];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_yuyv(width: usize, height: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(width * height * 2);
        for _row in 0..height {
            for _x in 0..(width / 2) {
                v.extend_from_slice(&[10, 100, 20, 200]);
            }
        }
        v
    }

    #[test]
    fn nv12_conversion_layout() {
        let (w, h) = (4usize, 2usize);
        let src = make_yuyv(w, h);
        let mut y = vec![0u8; w * h];
        let mut uv = vec![0u8; w * (h / 2)];
        unsafe {
            yuyv_to_nv12(&src, w, h, y.as_mut_ptr(), w, uv.as_mut_ptr(), w);
        }
        assert_eq!(&y[0..4], &[10, 20, 10, 20]);
        assert_eq!(&y[4..8], &[10, 20, 10, 20]);
        assert_eq!(&uv[0..4], &[100, 200, 100, 200]);
    }

    #[test]
    fn nv12_ignores_short_input() {
        let mut y = vec![0u8; 16];
        let mut uv = vec![0u8; 8];
        unsafe {
            yuyv_to_nv12(&[1, 2], 4, 2, y.as_mut_ptr(), 4, uv.as_mut_ptr(), 4);
        }
        assert!(y.iter().all(|&b| b == 0));
    }
}
