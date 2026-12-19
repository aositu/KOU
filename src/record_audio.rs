//! 录音（与视频混流的音轨）：平台分发层。
//!
//! macOS 用 AVCaptureAudioDataOutput 抓采集卡的 HDMI 音频；
//! 其它平台先占位，后续 Windows 走 WASAPI、Linux 走 ALSA/Pulse 再混流。

#[cfg(target_os = "macos")]
#[path = "record_audio_macos.rs"]
mod imp;

#[cfg(not(target_os = "macos"))]
mod imp;

pub use imp::*;
