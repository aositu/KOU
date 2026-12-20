//! KVM Card Mini 的核心库。
//!
//! 一切跟界面无关的东西都在这里：USB(HID) 协议、视频采集、音频、录制、截图、
//! 配置、键位映射、MCP 工具层。桌面 GUI（`app`）、网页服务（后续 `web`）和
//! `--mcp` 都只是这层之上的入口，这样同一份逻辑可以在 macOS / Windows /
//! Linux(含 arm/arm64) 上复用。

pub mod agent;
pub mod app;
pub mod audio;
pub mod bus;
pub mod clipboard;
pub mod config;
pub mod input;
pub mod keymap;
pub mod mcp;
pub mod netinfo;
pub mod offmain;
pub mod protocol;
pub mod record;
pub mod record_audio;
pub mod shot;
pub mod usb;
pub mod video;
pub mod web;
