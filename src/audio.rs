//! 被控机声音：采集卡的 UAC 输入 → 本机扬声器。
//!
//! 硬件事实（实测）：`ast-kvm` 在 CoreAudio 里是 **2ch @48kHz 输入设备**，
//! 也就是 MS2131 把被控机 HDMI 的声音提取出来了。本模块只做这个方向；
//! 「本机说话给被控机听」需要 UAC gadget，CH582F 没有，硬件层面做不到。
//!
//! 同步：视频要经过采集 → 解码 → 上传纹理，比音频晚 1~3 帧，所以默认给
//! 音频加 `audio_offset_ms`（默认 80ms）的延迟，UI 上可调。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;

/// 队列里最多攒多少块（防止设备停摆时无限增长）。
const QUEUE_CAP: usize = 128;

pub struct AudioShared {
    /// 输入峰值（f32 的 bit 表示），给 UI 画电平条。
    level: AtomicU32,
    /// 是否出声。
    enabled: AtomicBool,
    /// 音量 0..=2。
    volume: AtomicU32,
    /// 音画偏移（毫秒），正数=音频延后。
    offset_ms: AtomicI32,
    /// 已就绪的音频块：(到达时刻, 交错样本)。
    queue: Mutex<VecDeque<(Instant, Vec<f32>)>>,
    error: Mutex<Option<String>>,
    chunks_in: AtomicU64,
    chunks_dropped: AtomicU64,
    sample_rate: AtomicU32,
    channels: AtomicU32,
}

impl AudioShared {
    fn new(volume: f32, offset_ms: i32) -> Self {
        Self {
            level: AtomicU32::new(0),
            enabled: AtomicBool::new(true),
            volume: AtomicU32::new(volume.to_bits()),
            offset_ms: AtomicI32::new(offset_ms),
            queue: Mutex::new(VecDeque::with_capacity(QUEUE_CAP)),
            error: Mutex::new(None),
            chunks_in: AtomicU64::new(0),
            chunks_dropped: AtomicU64::new(0),
            sample_rate: AtomicU32::new(48000),
            channels: AtomicU32::new(2),
        }
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            if let Ok(mut q) = self.queue.lock() {
                q.clear();
            }
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        self.volume
            .store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    pub fn offset_ms(&self) -> i32 {
        self.offset_ms.load(Ordering::Relaxed)
    }

    pub fn set_offset_ms(&self, v: i32) {
        self.offset_ms.store(v.clamp(-300, 300), Ordering::Relaxed);
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok()?.clone()
    }

    fn set_error(&self, msg: impl Into<String>) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = Some(msg.into());
        }
    }

    pub fn chunks_in(&self) -> u64 {
        self.chunks_in.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> (u64, u64) {
        (
            self.chunks_in.load(Ordering::Relaxed),
            self.chunks_dropped.load(Ordering::Relaxed),
        )
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    pub fn channels(&self) -> u32 {
        self.channels.load(Ordering::Relaxed)
    }
}

pub struct AudioLink {
    _input: cpal::Stream,
    _output: cpal::Stream,
    pub shared: Arc<AudioShared>,
    /// 实际选中的输入设备名。
    pub device_name: String,
}

impl AudioLink {
    /// `keyword` 用来匹配输入设备名（不区分大小写），空串表示取第一个非内建输入。
    pub fn start(keyword: &str, volume: f32, offset_ms: i32) -> Result<Self> {
        let host = cpal::default_host();
        let input = pick_input(&host, keyword)?;
        let input_name = device_name(&input);

        let out = host
            .default_output_device()
            .ok_or_else(|| anyhow!("没有默认输出设备"))?;
        let out_cfg = out.default_output_config().context("读取输出设备配置失败")?;
        let out_rate = out_cfg.sample_rate();
        let out_ch = out_cfg.channels() as usize;

        let shared = Arc::new(AudioShared::new(volume, offset_ms));
        shared.sample_rate.store(out_rate, Ordering::Relaxed);
        shared.channels.store(out_ch as u32, Ordering::Relaxed);

        // —— 输入流：解码成输出格式（通道/采样率）后入队 ——
        let in_cfg = input.default_input_config().context("读取输入配置失败")?;
        let in_rate = in_cfg.sample_rate();
        let in_ch = in_cfg.channels() as usize;

        let conv = Arc::new(Mutex::new(Resampler::new(
            in_rate, in_ch, out_rate, out_ch,
        )));
        let sh_in = Arc::clone(&shared);
        let err_in = Arc::clone(&shared);

        let in_stream = build_input(&input, &in_cfg, move |data: &[f32]| {
            let mut out = Vec::new();
            {
                let mut c = match conv.lock() {
                    Ok(c) => c,
                    Err(_) => return,
                };
                c.push(data, &mut out);
            }
            if out.is_empty() {
                return;
            }
            let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
            sh_in
                .level
                .store(peak.min(1.0).to_bits(), Ordering::Relaxed);
            sh_in.chunks_in.fetch_add(1, Ordering::Relaxed);
            if !sh_in.enabled.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(mut q) = sh_in.queue.try_lock() {
                if q.len() >= QUEUE_CAP {
                    q.pop_front();
                    sh_in.chunks_dropped.fetch_add(1, Ordering::Relaxed);
                }
                q.push_back((Instant::now(), out));
            }
        })
        .map_err(|e| {
            err_in.set_error(format!("打开音频输入失败：{e}"));
            e
        })?;

        // —— 输出流：按偏移取块，音量在这里乘 ——
        let sh_out = Arc::clone(&shared);
        let err_out = Arc::clone(&shared);
        let out_stream = build_output(&out, &out_cfg, move |buf: &mut [f32]| {
            for s in buf.iter_mut() {
                *s = 0.0;
            }
            if !sh_out.enabled.load(Ordering::Relaxed) {
                return;
            }
            let offset =
                Duration::from_millis(sh_out.offset_ms.load(Ordering::Relaxed).max(0) as u64);
            let gain = f32::from_bits(sh_out.volume.load(Ordering::Relaxed));
            let Ok(mut q) = sh_out.queue.try_lock() else {
                return;
            };
            let now = Instant::now();
            let mut written = 0usize;
            while written < buf.len() {
                let ready = match q.front() {
                    Some((t, _)) => now.duration_since(*t) >= offset,
                    None => false,
                };
                if !ready {
                    break;
                }
                let (_, chunk) = q.pop_front().expect("front exists");
                let room = buf.len() - written;
                let take = chunk.len().min(room);
                for i in 0..take {
                    buf[written + i] = chunk[i] * gain;
                }
                written += take;
                if take < chunk.len() {
                    let rest = chunk[take..].to_vec();
                    q.push_front((now, rest));
                }
            }
        })
        .map_err(|e| {
            err_out.set_error(format!("打开音频输出失败：{e}"));
            e
        })?;

        in_stream.play().context("启动音频输入失败")?;
        out_stream.play().context("启动音频输出失败")?;

        Ok(Self {
            _input: in_stream,
            _output: out_stream,
            shared,
            device_name: input_name,
        })
    }
}

fn device_name(dev: &cpal::Device) -> String {
    dev.description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "未知输入设备".into())
}

fn pick_input(host: &cpal::Host, keyword: &str) -> Result<cpal::Device> {
    let devices: Vec<cpal::Device> = host
        .input_devices()
        .context("枚举音频输入设备失败")?
        .collect();
    let kw = keyword.trim().to_lowercase();
    if !kw.is_empty() {
        if let Some(d) = devices
            .iter()
            .find(|d| device_name(d).to_lowercase().contains(&kw))
        {
            return Ok(d.clone());
        }
    }
    // 退路：第一个名字里带 usb 的输入（采集卡一般是这样）
    if let Some(d) = devices
        .iter()
        .find(|d| device_name(d).to_lowercase().contains("usb"))
    {
        return Ok(d.clone());
    }
    Err(anyhow!(
        "没有找到名字含「{keyword}」的音频输入设备。请确认采集卡已插好，或在设置里改设备关键字。"
    ))
}

/// 按输入格式开流，统一喂 f32 给回调。
fn build_input<F>(
    dev: &cpal::Device,
    cfg: &cpal::SupportedStreamConfig,
    mut on_data: F,
) -> Result<cpal::Stream>
where
    F: FnMut(&[f32]) + Send + 'static,
{
    let config: cpal::StreamConfig = cfg.config();
    let err_fn = |e: cpal::Error| log::warn!("音频输入流出错：{e}");
    let stream = match cfg.sample_format() {
        SampleFormat::F32 => {
            dev.build_input_stream(config, move |data: &[f32], _| on_data(data), err_fn, None)?
        }
        SampleFormat::I16 => {
            let mut on_data = on_data;
            dev.build_input_stream(
                config,
                move |data: &[i16], _| {
                    let v: Vec<f32> = data.iter().map(|&s| s as f32 / 32768.0).collect();
                    on_data(&v);
                },
                err_fn,
                None,
            )?
        }
        SampleFormat::U16 => {
            let mut on_data = on_data;
            dev.build_input_stream(
                config,
                move |data: &[u16], _| {
                    let v: Vec<f32> = data
                        .iter()
                        .map(|&s| (s as f32 - 32768.0) / 32768.0)
                        .collect();
                    on_data(&v);
                },
                err_fn,
                None,
            )?
        }
        other => return Err(anyhow!("不支持的输入采样格式：{other:?}")),
    };
    Ok(stream)
}

fn build_output<F>(
    dev: &cpal::Device,
    cfg: &cpal::SupportedStreamConfig,
    mut on_data: F,
) -> Result<cpal::Stream>
where
    F: FnMut(&mut [f32]) + Send + 'static,
{
    let config: cpal::StreamConfig = cfg.config();
    let err_fn = |e: cpal::Error| log::warn!("音频输出流出错：{e}");
    let mut buf = vec![0f32; 8192];
    let stream = match cfg.sample_format() {
        SampleFormat::F32 => dev.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                if buf.len() < data.len() {
                    buf.resize(data.len(), 0.0);
                }
                let n = data.len();
                on_data(&mut buf[..n]);
                data.copy_from_slice(&buf[..n]);
            },
            err_fn,
            None,
        )?,
        _ => dev.build_output_stream(
            config,
            move |data: &mut [i16], _| {
                if buf.len() < data.len() {
                    buf.resize(data.len(), 0.0);
                }
                let n = data.len();
                on_data(&mut buf[..n]);
                for (d, s) in data.iter_mut().zip(buf[..n].iter()) {
                    *d = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                }
            },
            err_fn,
            None,
        )?,
    };
    Ok(stream)
}

/// 线性插值重采样 + 通道映射。够「听清楚」用，不做母带处理。
struct Resampler {
    ratio: f64,
    in_ch: usize,
    out_ch: usize,
    /// 上一个输入帧（跨块插值用）。
    last: Vec<f32>,
    phase: f64,
}

impl Resampler {
    fn new(in_rate: u32, in_ch: usize, out_rate: u32, out_ch: usize) -> Self {
        Self {
            ratio: out_rate as f64 / in_rate.max(1) as f64,
            in_ch,
            out_ch: out_ch.max(1),
            last: vec![0.0; in_ch.max(1)],
            phase: 0.0,
        }
    }

    fn push(&mut self, data: &[f32], out: &mut Vec<f32>) {
        if self.in_ch == 0 || data.is_empty() {
            return;
        }
        let frames = data.len() / self.in_ch;
        if frames == 0 {
            return;
        }
        // 同采样率：直接（按通道映射）拷贝，零成本路径
        if (self.ratio - 1.0).abs() < 1e-9 {
            if self.out_ch == self.in_ch {
                out.extend_from_slice(data);
            } else {
                for f in 0..frames {
                    let base = f * self.in_ch;
                    for c in 0..self.out_ch {
                        out.push(data[base + c.min(self.in_ch - 1)]);
                    }
                }
            }
            return;
        }

        let total = frames + 1;
        while self.phase < total as f64 - 1.0 {
            let i = self.phase.floor() as usize;
            let frac = (self.phase - i as f64) as f32;
            for c in 0..self.out_ch {
                let ci = c.min(self.in_ch - 1);
                let a = if i == 0 {
                    self.last[ci]
                } else {
                    data[(i - 1) * self.in_ch + ci]
                };
                let b = data[i * self.in_ch + ci];
                out.push(a + (b - a) * frac);
            }
            self.phase += 1.0 / self.ratio;
        }
        self.phase -= frames as f64;
        if self.phase < 0.0 {
            self.phase = 0.0;
        }
        let base = (frames - 1) * self.in_ch;
        for c in 0..self.in_ch {
            self.last[c] = data[base + c];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_when_same_format() {
        let mut r = Resampler::new(48000, 2, 48000, 2);
        let mut out = Vec::new();
        r.push(&[0.1, 0.2, 0.3, 0.4], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn mono_to_stereo_duplicates() {
        let mut r = Resampler::new(48000, 1, 48000, 2);
        let mut out = Vec::new();
        r.push(&[0.5, 0.25], &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.25, 0.25]);
    }

    #[test]
    fn downmix_drops_extra_channels() {
        let mut r = Resampler::new(48000, 2, 48000, 1);
        let mut out = Vec::new();
        r.push(&[0.1, 0.9, 0.2, 0.8], &mut out);
        assert_eq!(out, vec![0.1, 0.2]);
    }

    #[test]
    fn upsampling_produces_more_frames() {
        let mut r = Resampler::new(24000, 2, 48000, 2);
        let mut out = Vec::new();
        let data = vec![0.0f32; 24000 * 2];
        r.push(&data, &mut out);
        let frames = out.len() / 2;
        assert!(frames as i64 > 47000, "frames={frames}");
    }
}
