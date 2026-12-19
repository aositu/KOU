// 实测：YUYV 的实际帧率、单帧耗时，并落一张 PNG 供肉眼核对。
// 用法：cargo run --release --example cam_bench [宽] [高]
use std::time::Instant;

use nokhwa::pixel_format::RgbAFormat;
use nokhwa::utils::{ApiBackend, CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution};
use nokhwa::Camera;

fn main() -> anyhow::Result<()> {
    let idx = CameraIndex::Index(0);
    let args: Vec<String> = std::env::args().collect();
    let w: u32 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(1920);
    let h: u32 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(1080);
    let fps: u32 = std::env::args().nth(3).and_then(|v| v.parse().ok()).unwrap_or(30);
    let want = CameraFormat::new(Resolution::new(w, h), FrameFormat::YUYV, fps);
    let req = RequestedFormat::new::<RgbAFormat>(RequestedFormatType::Closest(want));
    let mut cam = Camera::with_backend(idx, req, ApiBackend::AVFoundation)?;
    println!("协商结果：{:?}", cam.camera_format());
    cam.open_stream()?;

    let t0 = Instant::now();
    let mut frames = 0u32;
    let mut decode_total = std::time::Duration::ZERO;
    let mut saved = false;
    while t0.elapsed().as_secs_f32() < 6.0 {
        let buf = match cam.frame() {
            Ok(b) => b,
            Err(e) => {
                println!("取帧失败：{e}");
                break;
            }
        };
        frames += 1;
        let d0 = Instant::now();
        let img = match buf.decode_image::<RgbAFormat>() {
            Ok(i) => i,
            Err(e) => {
                println!("解码失败：{e}");
                break;
            }
        };
        decode_total += d0.elapsed();
        if frames == 5 {
            let (w, h) = (img.width(), img.height());
            let raw = img.into_raw();
            // 只存 RGBA 三通道（RgbAFormat 给的是 RGBA）
            let pixels: Vec<u8> = raw.chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
            image::RgbImage::from_raw(w, h, pixels)
                .ok_or_else(|| anyhow::anyhow!("构造图像失败"))?
                .save("/tmp/kvm-frame.png")?;
            println!("已保存 /tmp/kvm-frame.png（{w}x{h}）");
            saved = true;
        }
    }
    let secs = t0.elapsed().as_secs_f32();
    println!(
        "共 {} 帧 / {:.2}s = {:.1} fps，解码平均 {:.1} ms/帧，保存帧={}",
        frames,
        secs,
        frames as f32 / secs,
        decode_total.as_secs_f32() * 1000.0 / frames.max(1) as f32,
        saved
    );
    let _ = cam.stop_stream();
    Ok(())
}
