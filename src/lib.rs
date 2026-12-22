//! KOU 的核心库。
//!
//! 一切跟界面无关的东西都在这里：USB(HID) 协议、视频采集、音频、录制、截图、
//! 配置、键位映射、MCP 工具层。桌面 GUI（`app`）、网页服务（`web`）和
//! `--mcp` 都只是这层之上的入口，这样同一份逻辑可以在 macOS / Windows /
//! Linux(含 arm/arm64) 上复用。
//!
//! **Windows 只导 `agent` / `clipboard`**：GUI、core 总线（unix socket）、录像都还是
//! macOS/Linux 实现，Windows 上只发布被控机端 `kou-agent`（见 .github/workflows/build-agent.yml）。

pub mod agent;

/// macOS 菜单栏 / 应用内热键共用的动作名。
#[derive(Clone, Copy, Debug)]
pub enum MenuAction {
    ToggleFullscreen,
    ToggleImmersive,
    ToggleSidebar,
    /// 回到普通窗口态（全屏/沉浸都退掉）。
    ToWindow,
    /// 画质 HUD 开关。
    ToggleHud,
    /// 窗口置顶开关。
    ToggleAlwaysOnTop,
}

#[cfg(target_os = "macos")]
pub mod i18n;
pub mod macos_menu;
#[cfg(target_os = "macos")]
pub mod hotkey_global;
pub mod clipboard;

#[cfg(not(windows))]
pub mod app;
#[cfg(not(windows))]
pub mod audio;
#[cfg(not(windows))]
pub mod bus;
#[cfg(not(windows))]
pub mod config;
#[cfg(not(windows))]
pub mod input;
#[cfg(not(windows))]
pub mod keymap;
#[cfg(not(windows))]
pub mod mcp;
#[cfg(not(windows))]
pub mod netinfo;
#[cfg(not(windows))]
pub mod offmain;
#[cfg(not(windows))]
pub mod protocol;
#[cfg(not(windows))]
pub mod record;
#[cfg(not(windows))]
pub mod record_audio;
#[cfg(not(windows))]
pub mod shot;
#[cfg(not(windows))]
pub mod usb;
#[cfg(not(windows))]
pub mod video;
#[cfg(not(windows))]
pub mod web;
