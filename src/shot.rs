//! 截图：把当前视频帧存成 PNG，并放进系统剪贴板。
//!
//! 注意：数据来自采集卡的 UVC 流，**不含被控机的鼠标指针**（HDMI 硬件光标
//! 不进采集数据），也不含本窗口的任何 UI 元素。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Local;

use crate::video::Frame;

pub struct Shot {
    pub path: PathBuf,
    pub width: usize,
    pub height: usize,
    /// 文件大小（字节）。
    pub bytes: u64,
}

/// 存 PNG。目录不存在会自动创建；同名文件加序号，绝不覆盖。
pub fn save(frame: &Frame, dir: &Path) -> Result<Shot> {
    crate::config::ensure_dir(dir).map_err(|e| anyhow::anyhow!(e))?;

    let stamp = Local::now().format("KVM_%Y-%m-%d_%H-%M-%S").to_string();
    let mut path = dir.join(format!("{stamp}.png"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stamp}_{n}.png"));
        n += 1;
        if n > 999 {
            anyhow::bail!("同名截图过多，请检查目录 {}", dir.display());
        }
    }

    let img = image::RgbaImage::from_raw(frame.width as u32, frame.height as u32, frame.rgba.clone())
        .ok_or_else(|| anyhow::anyhow!("帧尺寸与数据长度不符（{}x{}）", frame.width, frame.height))?;
    img.save(&path)
        .with_context(|| format!("写入截图失败：{}", path.display()))?;

    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Ok(Shot {
        path,
        width: frame.width,
        height: frame.height,
        bytes,
    })
}

/// 把帧放进系统剪贴板（可直接粘进工单、聊天窗口）。
pub fn to_clipboard(ctx: &egui::Context, frame: &Frame) {
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [frame.width, frame.height],
        &frame.rgba,
    );
    ctx.copy_image(image);
}
