//! 录制时的声音采集：AVCaptureAudioDataOutput → 同一个 AVAssetWriter。
//!
//! 为什么不让 cpal 的 PCM 自己封装：
//!   * AVCapture 给出的 `CMSampleBuffer` 自带 host clock 时间戳，和视频帧用的
//!     `CACurrentMediaTime()` 是同一个钟，音画同步不需要额外对齐；
//!   * 直接用 `appendSampleBuffer` 让 AVAssetWriter 自己去交错两个轨，省掉
//!     `CMBlockBuffer` / `CMAudioFormatDescription` 一大串 unsafe 构造。
//!
//! 代价是采集音频要另开一条 `AVCaptureSession`（只加音频设备）。实测它和
//! cpal 的输入流可以同时打开同一台 UAC 设备，互不干扰。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dispatch2::DispatchQueue;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_av_foundation::{
    AVAssetWriterInput, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate,
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput, AVCaptureOutput, AVCaptureSession,
    AVMediaTypeAudio,
};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSDictionary, NSObject, NSObjectProtocol, NSString};
use objc2::runtime::AnyObject;

use objc2_quartz_core::CACurrentMediaTime;

use crate::record::SessionStart;

/// 采集回调与主线程之间共享的状态。
pub struct AudioSink {
    pub input: Retained<AVAssetWriterInput>,
    pub session: Arc<SessionStart>,
    pub blocks: AtomicU64,
    pub dropped: AtomicU64,
    /// 首块已经给时间轴定过位。
    pub anchored: std::sync::Mutex<bool>,
}

impl AudioSink {
    fn on_sample(&self, sbuf: &CMSampleBuffer) {
        unsafe {
            let pts = sbuf.presentation_time_stamp();
            if !pts.flags.contains(objc2_core_media::CMTimeFlags::Valid) {
                return;
            }
            let secs = pts.seconds();
            if !secs.is_finite() || secs <= 0.0 {
                return;
            }
            // 首块：记下「音频时钟这一刻 = host clock 这一刻」，给两条轨建统一时间轴
            {
                let mut done = self.anchored.lock().unwrap();
                if !*done {
                    *done = true;
                    self.session.audio_anchor(CACurrentMediaTime(), secs);
                }
            }
            if !self.session.audio_ok() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if !self.input.isReadyForMoreMediaData() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if self.input.appendSampleBuffer(sbuf) {
                self.blocks.fetch_add(1, Ordering::Relaxed);
            } else {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

struct DelegateIvars {
    sink: Arc<AudioSink>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "KVMCAudioTapDelegate"]
    #[ivars = DelegateIvars]
    struct AudioTapDelegate;

    unsafe impl NSObjectProtocol for AudioTapDelegate {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for AudioTapDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample_buffer: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            self.ivars().sink.on_sample(sample_buffer);
        }
    }
);

impl AudioTapDelegate {
    fn new(sink: Arc<AudioSink>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { sink });
        unsafe { msg_send![super(this), init] }
    }
}

/// 一路已经起来的音频采集，Drop 时自动停。
pub struct AudioTap {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureAudioDataOutput>,
    _delegate: Retained<AudioTapDelegate>,
    _queue: dispatch2::DispatchRetained<DispatchQueue>,
}

impl AudioTap {
    pub fn stop(&self) {
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
    }
}

/// 建一条只含音频输入的采集会话（还没 startRunning）。
pub struct AudioCapture {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureAudioDataOutput>,
}

impl AudioCapture {
    pub fn new() -> Result<Self> {
        unsafe {
            let media = AVMediaTypeAudio.ok_or_else(|| anyhow!("缺少音频媒体类型常量"))?;
            let device = AVCaptureDevice::defaultDeviceWithMediaType(media)
                .ok_or_else(|| anyhow!("系统里没有默认音频输入设备"))?;
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
                .map_err(|e| anyhow!("打开音频设备失败：{}", e.localizedDescription()))?;
            let session = AVCaptureSession::new();
            if !session.canAddInput(&input) {
                return Err(anyhow!("采集会话不接受这个音频输入"));
            }
            session.addInput(&input);

            let output = AVCaptureAudioDataOutput::new();
            if !session.canAddOutput(&output) {
                return Err(anyhow!("采集会话不接受音频数据输出"));
            }
            session.addOutput(&output);
            Ok(Self { session, output })
        }
    }

    /// 让系统推荐一套能直接喂给 AVAssetWriter 的音频参数。
    /// （现在改用显式 48k/双声道参数，留着备查。）
    #[allow(dead_code)]
    pub fn recommended_settings(
        &self,
        file_type: &objc2_av_foundation::AVFileType,
    ) -> Option<Retained<NSDictionary<NSString, AnyObject>>> {
        unsafe {
            self.output
                .recommendedAudioSettingsForAssetWriterWithOutputFileType(file_type)
        }
    }

    /// 真正开跑：挂上 delegate（专用串行队列）再 startRunning。
    pub fn start(self, sink: Arc<AudioSink>) -> Result<AudioTap> {
        unsafe {
            let delegate = AudioTapDelegate::new(sink);
            let queue = DispatchQueue::new("cc.reo.kvmcardmini.audio-tap", None);
            self.output.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*delegate)),
                Some(&queue),
            );
            self.session.startRunning();
            if !self.session.isRunning() {
                self.output.setSampleBufferDelegate_queue(None, None);
                return Err(anyhow!("音频采集会话没有跑起来（可能是麦克风权限被拒）"));
            }
            Ok(AudioTap {
                session: self.session,
                output: self.output,
                _delegate: delegate,
                _queue: queue,
            })
        }
    }
}
