//! 录像：平台分发层。
//!
//! macOS 用 AVFoundation（`record_macos.rs`，AVAssetWriter + 硬编 H.264 + AAC 混流）。
//! 其它平台先给一个**明确报错的占位实现**，避免「按了录制什么也没发生」：
//! Windows 计划接 MediaFoundation，Linux 计划 VAAPI → openh264。

#[cfg(target_os = "macos")]
#[path = "record_macos.rs"]
mod imp;

#[cfg(not(target_os = "macos"))]
mod imp;

pub use imp::*;
