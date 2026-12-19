//! 用户配置：截图/录像目录、音频、录制参数。
//!
//! 存 `~/Library/Application Support/KVM Card Mini/config.json`。
//! 读失败或字段缺失一律回落到默认值——配置坏了不能挡住程序启动。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 截图目录。
    pub shot_dir: PathBuf,
    /// 录像目录。
    pub record_dir: PathBuf,
    /// 是否播放被控机声音。
    pub audio_enabled: bool,
    /// 音频输入设备名关键字（默认匹配 ast-kvm）。
    pub audio_device: String,
    /// 音量 0.0..=2.0。
    pub audio_volume: f32,
    /// 音画偏移（毫秒）：正数=音频延后，解决视频比音频慢的问题。
    pub audio_offset_ms: i32,
    /// 录像帧率 30 / 60。
    pub record_fps: u32,
    /// 录像码率 Mbps。
    pub record_mbps: u32,
    /// 录像是否带声音。
    pub record_audio: bool,
    /// 启动后自动开播。
    pub auto_video: bool,
    /// 上次用的摄像头名（恢复选择用）。
    pub camera: Option<String>,
    /// 上次是否是相对鼠标模式。
    pub mouse_rel: bool,
    /// 单次按键的保持时长（毫秒）。太短会被被控机的 HID 轮询漏掉。
    pub key_hold_ms: u32,
    /// 是否显示右侧控制栏（隐藏后画面铺满）。
    pub show_side: bool,
    /// 窗口外框位置与大小 [x, y, w, h]。
    pub window: Option<[i32; 4]>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

impl Default for Config {
    fn default() -> Self {
        let h = home();
        Self {
            shot_dir: h.join("Pictures").join("KVM Card Mini"),
            record_dir: h.join("Movies").join("KVM Card Mini"),
            audio_enabled: true,
            audio_device: "ast-kvm".into(),
            audio_volume: 1.0,
            audio_offset_ms: 80,
            record_fps: 30,
            record_mbps: 12,
            record_audio: true,
            auto_video: true,
            camera: None,
            mouse_rel: false,
            key_hold_ms: 40,
            show_side: true,
            window: None,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        home()
            .join("Library")
            .join("Application Support")
            .join("KVM Card Mini")
            .join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(cfg) => cfg.sanitized(),
                Err(e) => {
                    log::warn!("配置文件解析失败，用默认值：{e}");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 把越界值夹回合法区间：配置是手改得动的文件，不能信。
    fn sanitized(mut self) -> Self {
        self.audio_volume = self.audio_volume.clamp(0.0, 2.0);
        self.audio_offset_ms = self.audio_offset_ms.clamp(-300, 300);
        self.record_fps = if self.record_fps >= 50 { 60 } else { 30 };
        self.record_mbps = self.record_mbps.clamp(4, 40);
        self.key_hold_ms = self.key_hold_ms.clamp(5, 300);
        if self.shot_dir.as_os_str().is_empty() {
            self.shot_dir = Self::default().shot_dir;
        }
        if self.record_dir.as_os_str().is_empty() {
            self.record_dir = Self::default().record_dir;
        }
        self
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, text)?;
        Ok(())
    }
}

/// 确保目录存在且可写；不可写时返回原因，调用方负责回落到默认目录。
pub fn ensure_dir(dir: &Path) -> Result<(), String> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Err(format!("无法创建目录 {}：{e}", dir.display()));
    }
    let probe = dir.join(".kvm-write-test");
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!("目录不可写 {}：{e}", dir.display())),
    }
}

/// 弹系统目录选择器。取消返回 None。
pub fn pick_dir(current: &Path, title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .set_directory(current)
        .pick_folder()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let c = Config::default();
        assert!(c.shot_dir.ends_with("KVM Card Mini"));
        assert_eq!(c.record_fps, 30);
        assert!(c.audio_offset_ms >= 0);
    }

    #[test]
    fn sanitize_clamps() {
        let mut c = Config::default();
        c.audio_volume = 9.0;
        c.audio_offset_ms = -9000;
        c.record_fps = 45;
        c.record_mbps = 999;
        let c = c.sanitized();
        assert_eq!(c.audio_volume, 2.0);
        assert_eq!(c.audio_offset_ms, -300);
        assert_eq!(c.record_fps, 30);
        assert_eq!(c.record_mbps, 40);
    }

    #[test]
    fn roundtrip_json() {
        let c = Config::default();
        let text = serde_json::to_string(&c).unwrap();
        let back: Config = serde_json::from_str(&text).unwrap();
        assert_eq!(back.shot_dir, c.shot_dir);
    }
}
