//! KOU —— macOS 原生客户端（Rust 重写版）。
//!
//! 对应上游 `ElluIFX/KVM-Card-Mini-PySide6`（web 分支）的 WebUSB 客户端：
//! 用 CH582F 的 Vendor-Specific 接口发 10 字节报文控制键鼠，用 MS2131 的
//! UVC 采集卡取 HDMI 画面。macOS 上不需要浏览器、不需要 Python，直接走
//! IOKit/libusb + AVFoundation。
//!
//! 用法：
//!   kou             启动图形界面
//!   kou --probe     命令行自检（USB 描述符、状态应答、切换状态）
//!   kou --selftest-input 真发一遍键鼠报文
//!   kou --help      帮助

// 核心逻辑都在 lib（src/lib.rs）里，这里只保留桌面入口。
use kou::{app, audio, config, mcp, record, shot, usb, video};

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, ElementState, MouseScrollDelta, WindowEvent};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use egui_glow::glow;
use winit::window::WindowId;

const APP_TITLE: &str = "KOU";

/// `--net-diag`：把本机每块网卡的地址逐个真连一次网页服务。
///
/// 用户的典型现场：机器上挂着以太网 + EasyTier + 某 VPN 的 utun，浏览器打开
/// "app 显示的那个链接"却不通。这里一条一条打印通/不通，省得来回猜。
/// 中转接口地址（本机回环 + token）。
fn clip_bridge_url(cfg: &kou::config::Config) -> String {
    format!(
        "http://127.0.0.1:{}/api/clip?t={}",
        cfg.web_port, cfg.web_token
    )
}

/// `--clip-get`：把被控机经中转页上传的剪贴板取回，写进本机系统剪贴板。
fn clip_get() -> Result<()> {
    let cfg = kou::config::Config::load();
    let url = clip_bridge_url(&cfg);
    let body = kou::netinfo::http_request("GET", &url, &cfg.web_token, None)
        .map_err(|e| anyhow::anyhow!("{e}（浏览器访问没开？先启动客户端并在侧栏打开『远程访问』）"))?;
    let text = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["text"].as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    if text.is_empty() {
        println!("中转槽是空的：被控机还没上传。");
        return Ok(());
    }
    let n = text.chars().count();
    if kou::clipboard::write(&text) {
        println!("已取回 {n} 字，并写进系统剪贴板。");
    } else {
        println!("已取回 {n} 字，但写系统剪贴板失败。");
    }
    Ok(())
}

/// `--clip-put`：把本机系统剪贴板放进中转槽，等被控机在 /clip 页面取走。
fn clip_put() -> Result<()> {
    let cfg = kou::config::Config::load();
    let text = kou::clipboard::read().unwrap_or_default();
    if text.is_empty() {
        println!("系统剪贴板是空的。");
        return Ok(());
    }
    let url = clip_bridge_url(&cfg);
    let n = text.chars().count();
    kou::netinfo::http_request("POST", &url, &cfg.web_token, Some(&text))
        .map_err(|e| anyhow::anyhow!("{e}（浏览器访问没开？）"))?;
    println!("已放进中转槽（{n} 字）。");
    Ok(())
}

fn net_diag() -> Result<()> {
    let cfg = kou::config::Config::load();
    let port = cfg.web_port;
    let token = cfg.web_token.clone();
    println!("网页服务端口：{port}（token 长度 {}）", token.len());
    let addrs = kou::netinfo::ipv4_addrs();
    if addrs.is_empty() {
        println!("没有找到任何 IPv4 地址");
        return Ok(());
    }
    for a in &addrs {
        let r = kou::netinfo::probe(&a.ip.to_string(), port, &token);
        println!("  {:<16} {:<18} {}", a.ip.to_string(), a.label(), r.text());
        if a.is_tunnel() && !r.ok() {
            println!(
                "      ↑ 隧道地址在本机自己连自己经常握手成功却拿不到响应，换成物理网卡地址或从对端访问"
            );
        }
    }
    if let Some(best) = kou::netinfo::best_lan_ip() {
        println!("
建议分享的链接：http://{best}:{port}/?t={token}");
    }
    Ok(())
}

fn main() -> Result<()> {
    init_logging();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--probe") {
        return usb::probe();
    }
    if args.iter().any(|a| a == "--core") {
        return kou::bus::run_core();
    }
    if args.iter().any(|a| a == "--stop-core") {
        kou::bus::stop_core()?;
        println!("核心服务已停止。");
        return Ok(());
    }
    if args.iter().any(|a| a == "--web") {
        return run_web(&args);
    }
    if args.iter().any(|a| a == "--mcp") {
        return mcp::serve();
    }
    if args.iter().any(|a| a == "--record-test") {
        let secs = args
            .iter()
            .position(|a| a == "--record-test")
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(5);
        return record_test(secs);
    }
    if args.iter().any(|a| a == "--shot-once") {
        return shot_once();
    }
    if args.iter().any(|a| a == "--audio-probe") {
        return audio_probe();
    }
    if args.iter().any(|a| a == "--selftest-input") {
        return usb::selftest_input();
    }
    if args.iter().any(|a| a == "--probe-camera") {
        return probe_camera();
    }
    if args.iter().any(|a| a == "--net-diag") {
        return net_diag();
    }
    if args.iter().any(|a| a == "--clip-get") {
        return clip_get();
    }
    if args.iter().any(|a| a == "--clip-put") {
        return clip_put();
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("{} {}", APP_TITLE, env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    run_gui()
}

/// `--web` 入口。
///
/// 默认**不起第二个进程持卡**：优先让核心服务去监听（核心服务本来就在跑、
/// 已经持有 KVM 卡和采集卡），这样「桌面端 + 浏览器 + MCP」共用一份设备。
/// 只有显式加 `--standalone`，才回到"自己持卡自己监听"的老行为。
fn run_web(args: &[String]) -> Result<()> {
    let get = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let host = get("--host").unwrap_or_else(|| "127.0.0.1".to_string());
    let port = get("--port")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(7788);
    let token = get("--token").unwrap_or_default();
    let standalone = args.iter().any(|a| a == "--standalone");
    let lan = host != "127.0.0.1" && host != "localhost";
    // 绑到 0.0.0.0 却又不设 token 等于把机器交出去，直接拒绝
    if lan && token.is_empty() {
        anyhow::bail!("对外监听必须带 --token <字符串>，否则任何人都能控制这台机器");
    }

    if standalone {
        if kou::bus::core_running() {
            anyhow::bail!(
                "核心服务正在运行，它已经持有了 KVM 卡。\n\
                 --standalone 会再抢一次设备，必然失败（IOKit 独占，0xE00002C5）。\n\
                 三选一：\n\
                 · 去掉 --standalone（推荐）：网页访问由核心服务提供，和桌面端共用设备；\n\
                 · 先 `{} --stop-core`，再 --standalone；\n\
                 · 关掉桌面端后重试。",
                std::env::args().next().unwrap_or_default()
            );
        }
        return kou::web::serve(kou::web::WebOptions { host, port, token });
    }

    // 默认路径：让核心服务来监听
    match web_via_core(&host, port, &token) {
        Ok(url) => {
            println!("网页访问已交给核心服务：{url}");
            println!("（核心服务在后台常驻，本命令可以直接关掉窗口；桌面端关掉后浏览器仍可用）");
            Ok(())
        }
        Err(e) => {
            // 核心服务都拉不起来，才回落到"自己持卡"，并把原因说清楚
            eprintln!("核心服务不可用：{e:#}");
            eprintln!("改为本进程直接持卡监听（同一时间只能有一个进程用卡）。");
            kou::web::serve(kou::web::WebOptions { host, port, token })
        }
    }
}

/// 让核心服务按这次命令行参数开网页监听，返回可直接访问的 URL。
///
/// 为什么要写进配置：核心服务的监听参数（端口/token/是否对外）都从配置读，
/// `web restart` 会重读配置再对齐监听。命令行显式给的参数就落进配置，
/// 桌面端「远程访问（浏览器）」面板也会同步显示成打开状态。
fn web_via_core(host: &str, port: u16, token: &str) -> Result<String> {
    use kou::{bus, config::Config, web};

    if !bus::core_running() {
        let _ = bus::spawn_core();
        let mut up = false;
        for _ in 0..60 {
            if bus::core_running() {
                up = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !up {
            anyhow::bail!(
                "6 秒内没能拉起核心服务。看日志：{}",
                Config::path()
                    .parent()
                    .map(|d| d.join("core.log").display().to_string())
                    .unwrap_or_else(|| "core.log".into())
            );
        }
    }

    let mut cfg = Config::load();
    cfg.web_enabled = true;
    cfg.web_port = port;
    if !token.is_empty() {
        cfg.web_token = token.to_string();
    }
    cfg.ensure_web_token();
    cfg.web_allow_lan = host != "127.0.0.1" && host != "localhost";
    cfg.save().context("写入配置失败")?;
    let token = cfg.web_token.clone();

    if !bus::send_cmd(r#"{"cmd":"web","action":"restart"}"#) {
        anyhow::bail!("连不上核心服务，命令没发出去");
    }

    // 等它真正监听上（端口可能被占，这时 /api/status 一直不通）
    let mut last_err = String::new();
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(150));
        match probe_http(port, &token) {
            Ok(true) => {
                let shown_host = if cfg.web_allow_lan {
                    web::local_ip().unwrap_or_else(|| "127.0.0.1".into())
                } else {
                    "127.0.0.1".to_string()
                };
                return Ok(format!("http://{shown_host}:{port}/?t={token}"));
            }
            Ok(false) => last_err = "token 不对（401）".into(),
            Err(e) => last_err = e,
        }
    }
    anyhow::bail!(
        "核心服务没有把网页服务拉起来（{last_err}）。\n\
         常见原因：端口 {port} 被别的程序占了，或核心服务里已经开着另一个端口。\n\
         看日志：{}",
        Config::path()
            .parent()
            .map(|d| d.join("core.log").display().to_string())
            .unwrap_or_else(|| "core.log".into())
    )
}

/// 探一下网页服务是否已经在监听：`Ok(true)` 表示 200，`Ok(false)` 表示 401。
fn probe_http(port: u16, token: &str) -> std::result::Result<bool, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let addr = format!("127.0.0.1:{port}");
    let mut s = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(800)));
    let req = format!(
        "GET /api/status?t={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 128];
    let n = s.read(&mut buf).map_err(|e| e.to_string())?;
    let head = String::from_utf8_lossy(&buf[..n]);
    if head.contains(" 200 ") {
        Ok(true)
    } else if head.contains(" 401 ") {
        Ok(false)
    } else {
        Err("返回了非预期响应".into())
    }
}

/// 日志同时写 stderr 和 `~/Library/Logs/KOU.log`。
/// 从 Finder 双击 .app 启动时没有终端，日志文件是唯一能看到现场的地方。
fn init_logging() {
    struct Tee {
        file: Option<std::sync::Mutex<std::fs::File>>,
    }
    impl std::io::Write for Tee {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = std::io::stderr().write_all(buf);
            if let Some(file) = &self.file {
                if let Ok(mut f) = file.lock() {
                    let _ = f.write_all(buf);
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let _ = std::io::stderr().flush();
            if let Some(file) = &self.file {
                if let Ok(mut f) = file.lock() {
                    let _ = f.flush();
                }
            }
            Ok(())
        }
    }

    let path = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join("Library/Logs/KOU.log"));
    let file = path.and_then(|p| {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .ok()
    });

    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if file.is_some() {
        builder.target(env_logger::Target::Pipe(Box::new(Tee {
            file: file.map(std::sync::Mutex::new),
        })));
    }
    let _ = builder.try_init();
}

fn print_help() {
    println!(
        "{title} {ver} —— CH582F + MS2131 USB KVM 的 macOS 客户端

用法:
  {bin}                启动图形界面
  {bin} --probe        命令行自检：USB 描述符、读状态应答、USB 切换状态
  {bin} --probe-camera 列出系统摄像头（只枚举，不打开，不需要相机权限）
  {bin} --net-diag   逐个网卡探测网页服务（浏览器打不开时先跑这个）
  {bin} --clip-put   把系统剪贴板放进中转槽（被控机在 /clip 页面取走）
  {bin} --clip-get   取回被控机经 /clip 上传的剪贴板，写进系统剪贴板
  {bin} --selftest-input 真发一遍键鼠报文（验证卡是否接受写入）
  {bin} --audio-probe    打开采集卡的 UAC 输入 3 秒，看能否收到被控机声音
  {bin} --shot-once      取一帧存 PNG（验证截图链路，不开窗口）
  {bin} --record-test N  录 N 秒视频（验证硬编链路，默认 5 秒）
  {bin} --web           打开网页访问（默认交给核心服务，和桌面端共用同一张卡）
                      可加 --port N / --token T / --host 0.0.0.0
                      加 --standalone 才自己持卡监听（要和核心服务/桌面端错开）
  {bin} --core          只跑核心服务（GUI/网页/MCP 共用；一般由程序自动拉起）
  {bin} --stop-core     停掉后台核心服务
  {bin} --mcp            MCP 服务端（stdio JSON-RPC，给 AI 客户端接）
  {bin} -V, --version  版本
  {bin} -h, --help     本帮助

快捷键:
  Esc              退出鼠标相对模式（释放指针）
  Ctrl+Shift+F     全屏切换
  Ctrl+Shift+L     显示/隐藏调试日志

首次使用注意:
  1. 摄像头权限只对 .app 包生效；用 `cargo run` 直接跑会被 TCC 拒绝。
     请用 scripts/bundle.sh 生成 KOU.app，从那里启动。
  2. 同一张 KVM 卡同一时间只能被一个进程持有（macOS IOKit 独占，
     报 0xE00002C5 / exclusive access 就是这个原因）。
     桌面端、网页、MCP 共用同一个「核心服务」，所以正常用法是：
     桌面端开着 → 在它左侧栏打开「远程访问（浏览器）」，或命令行跑 --web。",
        title = APP_TITLE,
        ver = env!("CARGO_PKG_VERSION"),
        bin = std::env::args()
            .next()
            .unwrap_or_else(|| "kou".into()),
    );
}

/// `--record-test <秒>`：录一段视频，验证 AVAssetWriter 通路。
fn record_test(secs: u64) -> Result<()> {
    // 对照实验：KOU_REC_TEST_THREAD=1 时在子线程里跑，
    // 用来验证「录制是否只能在有 runloop 的线程上跑」。
    if std::env::var("KOU_REC_TEST_THREAD").is_ok() {
        let h = std::thread::Builder::new()
            .name("rec-test".into())
            .spawn(move || record_test_body(secs))?;
        return h.join().unwrap_or_else(|_| Ok(()));
    }
    record_test_body(secs)
}

fn record_test_body(secs: u64) -> Result<()> {
    let cfg = config::Config::load();
    println!("== 录制自检（{secs} 秒）==");
    let cams = video::list_cameras()?;
    let Some(cam) = cams
        .iter()
        .find(|c| c.likely_uvc)
        .or_else(|| cams.first())
        .cloned()
    else {
        println!("  没有找到摄像头");
        return Ok(());
    };
    let notify: app::Notify = Arc::new(|| {});
    let link = video::VideoLink::start(cam, notify, None)?;
    // 等第一帧，拿到真实分辨率
    let mut first = None;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(f) = link.shared.take() {
            first = Some(f);
            break;
        }
    }
    let Some(frame) = first else {
        println!("  4 秒内没有帧，放弃");
        return Ok(());
    };
    println!("  分辨率 {}x{}", frame.width, frame.height);
    let mut rec = record::Recorder::start(
        &cfg.record_dir,
        frame.width,
        frame.height,
        cfg.record_fps,
        cfg.record_mbps,
        true,
    )?;
    rec.push(&frame)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    let mut last_seq = frame.seq;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(8));
        if let Some(f) = link.shared.take() {
            if f.seq != last_seq {
                last_seq = f.seq;
                rec.push(&f)?;
            }
        }
    }
    let frames = rec.frames();
    let dropped = rec.dropped();
    let ablk = rec.audio_blocks();
    if let Some(note) = rec.audio_note() {
        println!("  音频：{note}");
    } else {
        println!("  音频块：{ablk}");
    }
    match rec.finish() {
        Ok(path) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            println!(
                "  ✓ 已保存 {}（{:.2} MB，写入 {frames} 帧，丢 {dropped} 帧）",
                path.display(),
                size as f64 / 1_048_576.0
            );
            if frames == 0 {
                println!("  ✗ 一帧都没写进去");
            }
        }
        Err(e) => println!("  ✗ 收尾失败：{e:#}"),
    }
    Ok(())
}

/// `--shot-once`：开一次相机取一帧，按配置的截图目录落 PNG（验证截图链路）。
fn shot_once() -> Result<()> {
    let cfg = config::Config::load();
    println!("== 截图自检 ==");
    let cams = video::list_cameras()?;
    let Some(cam) = cams
        .iter()
        .find(|c| c.likely_uvc)
        .or_else(|| cams.first())
        .cloned()
    else {
        println!("  没有找到摄像头");
        return Ok(());
    };
    println!("  打开：{}", cam.display());
    let notify: app::Notify = Arc::new(|| {});
    let link = video::VideoLink::start(cam, notify, None)?;
    let mut waited = Duration::ZERO;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        waited += Duration::from_millis(200);
        if let Some(frame) = link.shared.take() {
            match shot::save(&frame, &cfg.shot_dir) {
                Ok(s) => println!(
                    "  ✓ 已保存 {}（{}x{}，{:.1} KB）",
                    s.path.display(),
                    s.width,
                    s.height,
                    s.bytes as f64 / 1024.0
                ),
                Err(e) => println!("  ✗ 保存失败：{e:#}"),
            }
            break;
        }
        if waited > Duration::from_secs(8) {
            println!("  ✗ 8 秒内没拿到帧：{}", link.shared.error().unwrap_or_default());
            break;
        }
    }
    Ok(())
}

/// `--audio-probe`：打开 `ast-kvm` 的 UAC 输入 3 秒，看能不能收到声音。
fn audio_probe() -> Result<()> {
    println!("== 音频自检（3 秒）==");
    match audio::AudioLink::start("ast-kvm", 1.0, 80) {
        Ok(link) => {
            println!(
                "  输入设备：{}    输出：{}Hz / {}ch",
                link.device_name,
                link.shared.sample_rate(),
                link.shared.channels()
            );
            let mut peak = 0f32;
            for i in 1..=12 {
                std::thread::sleep(Duration::from_millis(250));
                let level = link.shared.level();
                peak = peak.max(level);
                let (chunks, dropped) = link.shared.stats();
                println!(
                    "  {:>4}ms  块={chunks:<5} 丢弃={dropped:<4} 瞬时电平={:.3}",
                    i * 250,
                    level
                );
            }
            let (chunks, _) = link.shared.stats();
            if chunks == 0 {
                println!("  ✗ 一帧音频都没收到：检查采集卡 UAC 是否被系统识别，或被控机是否把声音输出到 HDMI");
            } else if peak < 0.001 {
                println!("  ⚠ 收到 {chunks} 块但电平几乎为 0：被控机此时没有出声，或 HDMI 音频是静音的");
            } else {
                println!("  ✓ 收到 {chunks} 块音频，峰值 {peak:.3}");
            }
            if let Some(e) = link.shared.error() {
                println!("  错误：{e}");
            }
        }
        Err(e) => println!("  启动失败：{e:#}"),
    }
    Ok(())
}

fn probe_camera() -> Result<()> {
    match video::list_cameras() {
        Ok(list) => {
            println!("发现 {} 个摄像头：", list.len());
            for (i, cam) in list.iter().enumerate() {
                println!(
                    "  [{}] {}{}",
                    i,
                    cam.display(),
                    if cam.likely_uvc {
                        "  ← 疑似 UVC 采集卡"
                    } else {
                        ""
                    }
                );
            }
        }
        Err(e) => println!("枚举摄像头失败：{e}"),
    }
    Ok(())
}

// ============================ 窗口 ============================

/// glutin 窗口 + OpenGL 上下文（结构参考 egui_glow 官方 pure_glow 示例）。
struct GlWindow {
    window: winit::window::Window,
    gl_context: glutin::context::PossiblyCurrentContext,
    gl_display: glutin::display::Display,
    gl_surface: glutin::surface::Surface<glutin::surface::WindowSurface>,
}

impl GlWindow {
    unsafe fn new(event_loop: &winit::event_loop::ActiveEventLoop) -> Result<Self> {
        use glutin::display::GetGlDisplay as _;
        use glutin::display::GlDisplay as _;
        use glutin::prelude::GlSurface as _;
        use glutin::prelude::NotCurrentGlContext as _;
        use winit::raw_window_handle::HasWindowHandle as _;

        let attrs = winit::window::WindowAttributes::default()
            .with_title(APP_TITLE)
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 800.0))
            .with_min_inner_size(winit::dpi::LogicalSize::new(960.0, 600.0))
            .with_resizable(true)
            .with_visible(false);

        let template = glutin::config::ConfigTemplateBuilder::new()
            .prefer_hardware_accelerated(None)
            .with_depth_size(0)
            .with_stencil_size(0)
            .with_transparency(false);

        let (mut window, gl_config) = glutin_winit::DisplayBuilder::new()
            .with_window_attributes(Some(attrs.clone()))
            .build(event_loop, template, |mut configs| {
                configs.next().expect("找不到可用的 OpenGL 配置")
            })
            .map_err(|e| anyhow::anyhow!("创建 GL 配置失败: {e}"))?;

        let gl_display = gl_config.display();
        let raw_handle = window
            .as_ref()
            .map(|w| w.window_handle().expect("window handle").as_raw());

        let ctx_attrs = glutin::context::ContextAttributesBuilder::new().build(raw_handle);
        let fallback_attrs = glutin::context::ContextAttributesBuilder::new()
            .with_context_api(glutin::context::ContextApi::Gles(None))
            .build(raw_handle);
        let not_current = gl_display
            .create_context(&gl_config, &ctx_attrs)
            .or_else(|_| gl_display.create_context(&gl_config, &fallback_attrs))
            .context("创建 OpenGL 上下文失败")?;

        let window = match window.take() {
            Some(w) => w,
            None => glutin_winit::finalize_window(event_loop, attrs, &gl_config)
                .context("创建窗口失败")?,
        };

        let size = window.inner_size();
        let (w, h): (u32, u32) = size.into();
        let surface_attrs =
            glutin::surface::SurfaceAttributesBuilder::<glutin::surface::WindowSurface>::new()
                .build(
                    window.window_handle()?.as_raw(),
                    std::num::NonZeroU32::new(w.max(1)).unwrap(),
                    std::num::NonZeroU32::new(h.max(1)).unwrap(),
                );
        let gl_surface = gl_display
            .create_window_surface(&gl_config, &surface_attrs)
            .context("创建 GL 表面失败")?;
        let gl_context = not_current
            .make_current(&gl_surface)
            .context("激活 GL 上下文失败")?;
        let _ = gl_surface.set_swap_interval(
            &gl_context,
            glutin::surface::SwapInterval::Wait(std::num::NonZeroU32::new(1).unwrap()),
        );

        Ok(Self {
            window,
            gl_context,
            gl_display,
            gl_surface,
        })
    }

    fn window(&self) -> &winit::window::Window {
        &self.window
    }

    fn resize(&self, size: winit::dpi::PhysicalSize<u32>) {
        use glutin::prelude::GlSurface as _;
        if let (Some(w), Some(h)) = (
            std::num::NonZeroU32::new(size.width),
            std::num::NonZeroU32::new(size.height),
        ) {
            self.gl_surface.resize(&self.gl_context, w, h);
        }
    }

    fn swap_buffers(&self) {
        use glutin::prelude::GlSurface as _;
        let _ = self.gl_surface.swap_buffers(&self.gl_context);
    }

    fn proc_address(&self, addr: &std::ffi::CStr) -> *const std::ffi::c_void {
        use glutin::display::GlDisplay as _;
        self.gl_display.get_proc_address(addr)
    }
}

// ============================ 事件循环 ============================

#[derive(Debug)]
enum KvmEvent {
    Redraw(Duration),
    /// 原生菜单栏点了一下（动作在 AppKit 的 runloop 里产生，只能这样转回来）
    Menu(kou::MenuAction),
    /// 全局热键按下（CGEventTap 回调里投递过来）
    #[cfg(target_os = "macos")]
    Hot(kou::hotkey_global::GlobalHotkey),
}

impl Clone for KvmEvent {
    fn clone(&self) -> Self {
        match self {
            Self::Redraw(d) => Self::Redraw(*d),
            Self::Menu(a) => Self::Menu(*a),
            #[cfg(target_os = "macos")]
            Self::Hot(h) => Self::Hot(*h),
        }
    }
}

struct KvmApp {
    proxy: winit::event_loop::EventLoopProxy<KvmEvent>,
    gl_window: Option<GlWindow>,
    gl: Option<Arc<glow::Context>>,
    egui_glow: Option<egui_glow::EguiGlow>,
    app: Option<app::App>,
    mods: ModifiersState,
    repaint_delay: Duration,
}

impl KvmApp {
    fn new(proxy: winit::event_loop::EventLoopProxy<KvmEvent>) -> Self {
        Self {
            proxy,
            gl_window: None,
            gl: None,
            egui_glow: None,
            app: None,
            mods: ModifiersState::empty(),
            repaint_delay: Duration::from_millis(16),
        }
    }
}

impl ApplicationHandler<KvmEvent> for KvmApp {
    fn resumed(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        if self.gl_window.is_some() {
            return;
        }
        let (gl_window, gl) = match unsafe { GlWindow::new(event_loop) } {
            Ok(gl_window) => {
                let gl = unsafe {
                    glow::Context::from_loader_function(|s| {
                        let cs = std::ffi::CString::new(s).expect("GL 函数名非法");
                        gl_window.proc_address(&cs)
                    })
                };
                (gl_window, Arc::new(gl))
            }
            Err(e) => {
                log::error!("初始化图形环境失败：{e:#}");
                event_loop.exit();
                return;
            }
        };

        let egui_glow = egui_glow::EguiGlow::new(event_loop, Arc::clone(&gl), None, None, true);

        // macOS 顶部菜单栏：沉浸模式下画面里没有任何入口，菜单栏是唯一退路
        #[cfg(target_os = "macos")]
        {
            let proxy = self.proxy.clone();
            kou::macos_menu::install(move |action| {
                let _ = proxy.send_event(KvmEvent::Menu(action));
            });
        }
        let ctx = egui_glow.egui_ctx.clone();
        install_fonts(&ctx);
        app::apply_theme(&ctx);

        // egui 自己的重绘请求（动画等）
        let proxy_for_repaint = std::sync::Mutex::new(self.proxy.clone());
        ctx.set_request_repaint_callback(move |info| {
            if let Ok(p) = proxy_for_repaint.lock() {
                let _ = p.send_event(KvmEvent::Redraw(info.delay));
            }
        });

        // 后台线程（USB 状态、视频新帧）唤醒 UI 用
        let proxy_for_notify = std::sync::Mutex::new(self.proxy.clone());
        let notify: app::Notify = Arc::new(move || {
            if let Ok(p) = proxy_for_notify.lock() {
                let _ = p.send_event(KvmEvent::Redraw(Duration::ZERO));
            }
        });

        let shared = Arc::new(usb::Shared::new(Arc::clone(&notify)));
        let mut state = app::App::new(ctx, Arc::clone(&shared), notify);
        state.refresh_devices();
        state.refresh_cameras();
        if !state.devices.is_empty() {
            state.connect();
        }
        if !state.cameras.is_empty() {
            state.start_video();
        }

        {
            let w = gl_window.window();
            log::info!(
                "窗口：inner_size={:?} outer_position={:?} scale={} visible={:?}",
                w.inner_size(),
                w.outer_position(),
                w.scale_factor(),
                w.is_visible()
            );
        }
        gl_window.window().set_visible(true);
        // 启动就套上窗口偏好（置顶这类是持久设置，得在新窗口上重放一遍）
        state.apply_window_prefs(gl_window.window());
        // 调试/自动化用：KOU_FS=1 启动即全屏（远程盯屏、无键盘环境验证用）
        if std::env::var("KOU_FS").is_ok() {
            state.toggle_fullscreen(gl_window.window());
        }
        // 调试用：KOU_FIT=1 等第一帧到了自动适配一次窗口（无鼠标环境下验证尺寸）
        if std::env::var("KOU_FIT").is_ok() {
            state.fit_when_ready();
        }
        // 全局热键：给 App 塞一个"安装/关闭"的实现（要拿 EventLoopProxy 投事件）
        #[cfg(target_os = "macos")]
        {
            let proxy_hk = self.proxy.clone();
            state.hotkey_trusted = kou::hotkey_global::trusted();
            state.hotkey_toggle = Some(Box::new(move |on: bool| {
                if on {
                    let p = proxy_hk.clone();
                    kou::hotkey_global::install(move |hk| {
                        let _ = p.send_event(KvmEvent::Hot(hk));
                    })
                } else {
                    kou::hotkey_global::set_enabled(false);
                    Ok(())
                }
            }));
            // 上次开着就顺手装回来（权限撤了会失败，只记日志，不挡启动）
            if state.config.global_hotkeys {
                if let Some(toggle) = &state.hotkey_toggle {
                    if let Err(e) = toggle(true) {
                        log::warn!("全局热键未能恢复：{e}");
                    }
                }
            }
        }
        self.egui_glow = Some(egui_glow);
        self.gl = Some(gl);
        self.gl_window = Some(gl_window);
        self.app = Some(state);
    }

    fn window_event(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        _id: WindowId,
        event: WindowEvent,
    ) {
        // 快捷键先处理（要抢在转发给被控机之前）
        if let WindowEvent::KeyboardInput { event: key, .. } = &event {
            if key.state == ElementState::Pressed && !key.repeat {
                if let PhysicalKey::Code(code) = key.physical_key {
                    if self.handle_hotkey(code) {
                        return;
                    }
                }
            }
        }
        if matches!(
            event,
            WindowEvent::CloseRequested | WindowEvent::Destroyed
        ) {
            event_loop.exit();
            return;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            self.redraw(event_loop);
            return;
        }

        let Some(gl_window) = self.gl_window.as_mut() else {
            return;
        };
        let Some(app) = self.app.as_mut() else {
            return;
        };
        let Some(egui_glow) = self.egui_glow.as_mut() else {
            return;
        };

        match &event {
            WindowEvent::Resized(size) => {
                gl_window.resize(*size);
                // 用户可能用 macOS 原生方式进出全屏，这里回读真实状态
                if let Some(app) = self.app.as_mut() {
                    app.sync_fullscreen(gl_window.window().fullscreen().is_some());
                }
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::Focused(false) => app.on_focus_lost(),
            WindowEvent::MouseInput { state, button, .. } => {
                app.on_mouse_button(*button, *state == ElementState::Pressed);
            }
            WindowEvent::CursorMoved { position, .. } => {
                app.on_cursor_moved((position.x, position.y));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y,
                    MouseScrollDelta::PixelDelta(p) => (p.y as f32) / 40.0,
                };
                app.on_wheel(lines);
            }
            WindowEvent::KeyboardInput { event: key, .. } => {
                let pressed = key.state == ElementState::Pressed;
                if let PhysicalKey::Code(code) = key.physical_key {
                    app.on_key(code, pressed, key.repeat);
                }
            }
            _ => {}
        }

        let response = egui_glow.on_window_event(gl_window.window(), &event);
        if response.repaint {
            gl_window.window().request_redraw();
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &winit::event_loop::ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta } = event {
            if let Some(app) = self.app.as_mut() {
                app.on_raw_motion(delta.0, delta.1);
            }
        }
    }

    fn user_event(&mut self, _event_loop: &winit::event_loop::ActiveEventLoop, event: KvmEvent) {
        if let KvmEvent::Menu(action) = event {
            if let (Some(app), Some(gl)) = (self.app.as_mut(), self.gl_window.as_ref()) {
                match action {
                    kou::MenuAction::ToggleFullscreen => app.toggle_fullscreen(gl.window()),
                    kou::MenuAction::ToggleImmersive => app.toggle_immersive(gl.window()),
                    kou::MenuAction::ToggleSidebar => app.toggle_side_panel(),
                    kou::MenuAction::ToWindow => app.to_window(gl.window()),
                    kou::MenuAction::ToggleHud => app.toggle_hud(),
                    kou::MenuAction::ToggleAlwaysOnTop => app.toggle_always_on_top(gl.window()),
                }
            }
            return;
        }
        #[cfg(target_os = "macos")]
        if let KvmEvent::Hot(hk) = event {
            use kou::hotkey_global::GlobalHotkey as H;
            if let (Some(app), Some(gl)) = (self.app.as_mut(), self.gl_window.as_ref()) {
                match hk {
                    H::Paste => app.paste(),
                    H::Pause => app.toggle_input_passthrough(),
                    H::Fullscreen => app.toggle_fullscreen(gl.window()),
                    H::Immersive => app.toggle_immersive(gl.window()),
                    H::Hud => app.toggle_hud(),
                    H::Sidebar => app.toggle_side_panel(),
                    H::Shot => app.take_shot(),
                    H::Record => app.toggle_recording(),
                }
            }
            return;
        }
        match event {
            KvmEvent::Redraw(delay) => {
                self.repaint_delay = delay;
                if let Some(gl) = &self.gl_window {
                    gl.window().request_redraw();
                }
            }
            KvmEvent::Menu(_) => {} // 上面已处理
            #[cfg(target_os = "macos")]
            KvmEvent::Hot(_) => {} // 上面已处理
        }
    }

    fn new_events(
        &mut self,
        _event_loop: &winit::event_loop::ActiveEventLoop,
        cause: winit::event::StartCause,
    ) {
        if let winit::event::StartCause::ResumeTimeReached { .. } = cause {
            if let Some(gl) = &self.gl_window {
                gl.window().request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        let frame = self
            .app
            .as_ref()
            .map(|a| a.repaint_after())
            .unwrap_or(Duration::from_millis(250));
        let delay = frame.min(self.repaint_delay.max(Duration::from_millis(1)));
        event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
            std::time::Instant::now() + delay,
        ));
    }

    fn exiting(&mut self, _event_loop: &winit::event_loop::ActiveEventLoop) {
        if let Some(app) = self.app.as_mut() {
            app.shutdown();
        }
        if let Some(egui_glow) = self.egui_glow.as_mut() {
            egui_glow.destroy();
        }
    }
}

impl KvmApp {
    /// 处理应用内快捷键；返回 true 表示这个按键已被消费。
    fn handle_hotkey(&mut self, code: KeyCode) -> bool {
        let ctrl = self.mods.control_key() || self.mods.super_key();
        let shift = self.mods.shift_key();
        if ctrl && shift {
            match code {
                KeyCode::KeyF => {
                    if let (Some(app), Some(gl)) = (self.app.as_mut(), self.gl_window.as_ref()) {
                        app.toggle_fullscreen(gl.window());
                    }
                    return true;
                }
                KeyCode::KeyL => {
                    if let Some(app) = self.app.as_mut() {
                        app.toggle_log_panel();
                    }
                    return true;
                }
                KeyCode::KeyB => {
                    if let Some(app) = self.app.as_mut() {
                        app.toggle_side_panel();
                    }
                    return true;
                }
                KeyCode::KeyT => {
                    if let Some(app) = self.app.as_mut() {
                        app.toggle_fs_pin_bar();
                    }
                    return true;
                }
                KeyCode::KeyI => {
                    if let (Some(app), Some(gl)) = (self.app.as_mut(), self.gl_window.as_ref()) {
                        app.toggle_immersive(gl.window());
                    }
                    return true;
                }
                KeyCode::KeyS => {
                    if let Some(app) = self.app.as_mut() {
                        app.take_shot();
                    }
                    return true;
                }
                KeyCode::KeyR => {
                    if let Some(app) = self.app.as_mut() {
                        app.toggle_recording();
                    }
                    return true;
                }
                // ⌘⇧V：把本机剪贴板直接发到被控机（空编辑框时自动读系统剪贴板）
                KeyCode::KeyV => {
                    if let Some(app) = self.app.as_mut() {
                        app.paste();
                    }
                    return true;
                }
                // ⌘⇧D：帧率 / 画质 HUD
                KeyCode::KeyD => {
                    if let Some(app) = self.app.as_mut() {
                        app.toggle_hud();
                    }
                    return true;
                }
                // ⌘⇧P：暂停 / 恢复本机键鼠转发（参考软件的 Pause）
                KeyCode::KeyP => {
                    if let Some(app) = self.app.as_mut() {
                        app.toggle_input_passthrough();
                    }
                    return true;
                }
                _ => {}
            }
        }
        let in_rel = self.app.as_ref().map(|a| a.rel_mode).unwrap_or(false);
        if code == KeyCode::Escape && in_rel {
            self.exit_relative_pointer();
            if let Some(app) = self.app.as_mut() {
                app.exit_relative();
            }
            return true;
        }
        false
    }

    /// 释放指针抓取（相对模式退出/失焦时用）。
    fn exit_relative_pointer(&mut self) {
        if let Some(gl) = self.gl_window.as_ref() {
            let window = gl.window();
            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
            let _ = window.set_cursor_visible(true);
        }
    }

    fn redraw(&mut self, event_loop: &winit::event_loop::ActiveEventLoop) {
        let (Some(gl_window), Some(app), Some(egui_glow)) = (
            self.gl_window.as_mut(),
            self.app.as_mut(),
            self.egui_glow.as_mut(),
        ) else {
            return;
        };

        app.tick();
        if app.rel_mode {
            app.keep_pointer_centered(gl_window.window());
        }

        let window = gl_window.window();
        egui_glow.run(window, |ui| app.paint(ui, window));

        if let Some(gl) = &self.gl {
            unsafe {
                use glow::HasContext as _;
                // egui_glow 画完会留着 scissor，这里必须先关掉，
                // 否则 gl.clear 只清最后一个裁剪矩形，窗口底部会残留“花屏”。
                gl.disable(glow::SCISSOR_TEST);
                let size = window.inner_size();
                gl.viewport(0, 0, size.width as i32, size.height as i32);
                gl.clear_color(0.063, 0.071, 0.086, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
        }
        egui_glow.paint(window);
        gl_window.swap_buffers();

        if app.should_quit {
            event_loop.exit();
        }
    }
}

// ============================ 字体 ============================

/// 装一套中文字体。egui 自带字体没有 CJK，不装的话界面中文全是方框。
fn install_fonts(ctx: &egui::Context) {
    let Some(bytes) = load_cjk_font() else {
        log::warn!("没有找到可用的中文字体，界面中文会显示为方框");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk".to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "cjk".to_owned());
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .push("cjk".to_owned());
    ctx.set_fonts(fonts);
}

fn load_cjk_font() -> Option<Vec<u8>> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    // 1) 随 .app 打包的字体（scripts/bundle.sh 会把系统字体拷进去，换机器也能用）
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent().and_then(|p| p.parent()) {
            for name in ["cjk.ttf", "cjk.ttc", "cjk.otf"] {
                candidates.push(dir.join("Resources").join("fonts").join(name));
            }
        }
    }
    // 2) 系统字体（macOS 自带，CJK 覆盖够用）
    for p in [
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/Library/Fonts/Arial Unicode.ttf",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
    ] {
        candidates.push(std::path::PathBuf::from(p));
    }

    for path in candidates {
        match std::fs::read(&path) {
            Ok(bytes) if bytes.len() > 1024 => {
                log::info!("使用中文字体：{}", path.display());
                return Some(bytes);
            }
            _ => continue,
        }
    }
    None
}

// ============================ 入口 ============================

fn run_gui() -> Result<()> {
    let event_loop = winit::event_loop::EventLoop::<KvmEvent>::with_user_event()
        .build()
        .context("创建事件循环失败")?;
    let proxy = event_loop.create_proxy();
    let mut app = KvmApp::new(proxy);
    event_loop.run_app(&mut app).context("事件循环异常退出")?;
    Ok(())
}
