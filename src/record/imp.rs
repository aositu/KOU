//! 非 macOS 平台的录像占位实现。
//!
//! 目的只有一个：**编译通过 + 失败时说人话**。真正的实现排在后面：
//! - Windows：MediaFoundation（H.264 硬编）+ WASAPI 混音
//! - Linux：VAAPI（有硬编时）或 openh264 软编 + ALSA 混音
//!
//! 采集、截图、键鼠、WebRTC 这些跟录像无关的功能在其它平台是完整可用的。

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::video::Frame;

const UNSUPPORTED: &str =
    "当前平台还未实现录像（Windows 将接 MediaFoundation，Linux 将接 VAAPI/openh264）；\
     截图、采集、键鼠与网页推流不受影响";

/// 单调时钟（秒）。非 macOS 先给个够用的实现，接 MediaFoundation / VAAPI 时再换真钟。
pub fn host_now() -> f64 {
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(std::time::Instant::now);
    origin.elapsed().as_secs_f64()
}

/// 与 macOS 版保持同名的会话结构，供上层引用。
#[derive(Debug)]
pub struct SessionStart;

pub struct Recorder {
    path: PathBuf,
}

impl Recorder {
    pub fn start(
        dir: &Path,
        _width: usize,
        _height: usize,
        _fps: u32,
        _mbps: u32,
        _with_audio: bool,
    ) -> Result<Self> {
        let _ = dir;
        bail!(UNSUPPORTED)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn frames(&self) -> u64 {
        0
    }
    pub fn dropped(&self) -> u64 {
        0
    }
    pub fn audio_blocks(&self) -> u64 {
        0
    }
    pub fn audio_note(&self) -> Option<&str> {
        None
    }
    pub fn elapsed(&self) -> f64 {
        0.0
    }
    /// 给上层统一用的失败原因（真实现里是编码器的具体报错）。
    pub fn error_detail(&self) -> Option<String> {
        Some(UNSUPPORTED.to_string())
    }

    pub fn note_dropped(&mut self) {}
    pub fn push(&mut self, _frame: &Frame) -> Result<bool> {
        Ok(false)
    }
    pub fn finish(self) -> Result<PathBuf> {
        bail!(UNSUPPORTED)
    }
    pub fn abort(self) {}
}
