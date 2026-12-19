// 逐个尝试候选格式，看 macOS/AVFoundation 实际协商到什么。
use nokhwa::utils::{ApiBackend, CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution};
use nokhwa::Camera;

fn try_one(idx: &CameraIndex, w: u32, h: u32, fps: u32, fmt: FrameFormat) {
    let want = CameraFormat::new(Resolution::new(w, h), fmt, fps);
    let req = RequestedFormat::new::<nokhwa::pixel_format::RgbAFormat>(
        RequestedFormatType::Closest(want),
    );
    match Camera::with_backend(idx.clone(), req, ApiBackend::AVFoundation) {
        Ok(cam) => {
            let got = cam.camera_format();
            println!(
                "请求 {:?} {}x{}@{} => 得到 {:?} {}x{}@{}",
                fmt, w, h, fps,
                got.format(), got.resolution().width(), got.resolution().height(), got.frame_rate()
            );
        }
        Err(e) => println!("请求 {:?} {}x{}@{} => 失败：{e}", fmt, w, h, fps),
    }
}

fn main() {
    let idx = CameraIndex::Index(0);
    for (w, h, fps) in [(1920u32, 1080u32, 30u32), (1920, 1080, 60), (1280, 720, 60), (1280, 720, 30)] {
        try_one(&idx, w, h, fps, FrameFormat::MJPEG);
    }
    for (w, h, fps) in [(1920u32, 1080u32, 30u32), (1280, 720, 30), (640, 480, 30)] {
        try_one(&idx, w, h, fps, FrameFormat::YUYV);
    }
}
