//! MCP（Model Context Protocol）服务端：让 AI 直接操作这台 KVM。
//!
//! 传输是 **stdio + 换行分隔的 JSON-RPC 2.0**（MCP 的标准做法，Claude Desktop、
//! 各类 Agent 客户端都这么接）。跑法：`kvm-card-mini --mcp`。
//!
//! 为什么单独开一个进程而不是挂在 GUI 里：HID 设备是独占的（hidapi 打开后
//! 别的进程再开会被拒），GUI 与 MCP 必须有一个独占者。MCP 模式自己开
//! UsbService 和视频流，不需要窗口。
//!
//! 铁律：stdout 只能出现协议报文，日志一律走 stderr 与日志文件。

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::config::Config;
use crate::protocol::*;
use crate::shot;
use crate::usb::{Service, Shared};
use crate::video::{self, Frame, VideoLink, VideoSource};

/// 一次按下的默认保持时间（毫秒）。被控机是轮询读 HID 的（Windows 约 8–10ms），
/// 两次报文落在同一轮询周期里按下那一帧会被盖掉：实测 5ms 全丢、40ms 全过。
/// 实际值读配置（侧栏可调）。
const KEY_HOLD_MS: u64 = 40;
/// 逐字打字时每个字符的间隔。
const TYPE_GAP_MS: u64 = 12;
/// 协议版本：跟主流客户端对齐，客户端要新的自己协商。
const PROTOCOL_VERSION: &str = "2024-11-05";

struct Server {
    shared: Arc<Shared>,
    service: Service,
    video: Option<VideoSource>,
    config: Config,
    /// 最近一次下发的绝对坐标（固件不回读光标位置）。
    pos: (u16, u16),
}

impl Server {
    fn new() -> Result<Self> {
        let config = Config::load();
        let shared = Arc::new(Shared::new(Arc::new(|| {})));
        let notify: crate::app::Notify = Arc::new(|| {});
        let service = Service::open(shared.clone(), notify)?;
        service.set_connect(true);
        // 等第一轮枚举+握手完成，客户端拿到 --mcp 就立刻问状态也不会报"未连接"
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !shared.is_connected() {
            std::thread::sleep(Duration::from_millis(50));
        }
        log::info!(
            "MCP 服务已就绪（connected={}）",
            shared.is_connected()
        );
        Ok(Self {
            shared,
            service,
            video: None,
            config,
            pos: (ABS_MAX / 2, ABS_MAX / 2),
        })
    }

    fn wait_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.shared.is_connected() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn send(&self, packet: [u8; PACKET_LEN]) -> bool {
        self.service.send(packet)
    }

    // ================= 视频 =================

    fn ensure_video(&mut self) -> Result<()> {
        if self.video.is_some() {
            return Ok(());
        }
        // 有核心服务就直接用它的画面，别再去抢采集卡
        if let Some(bus) = self.service.bus().cloned() {
            self.video = Some(VideoSource::Remote(bus.video()));
            return Ok(());
        }
        let cams = video::list_cameras()?;
        let cam = cams
            .iter()
            .find(|c| c.likely_uvc)
            .or_else(|| cams.first())
            .cloned()
            .ok_or_else(|| anyhow!("没有找到采集卡（UVC 设备）"))?;
        let notify: crate::app::Notify = Arc::new(|| {});
        self.video = Some(VideoSource::Local(VideoLink::start(cam, notify, None)?));
        Ok(())
    }

    fn stop_video(&mut self) {
        if let Some(mut v) = self.video.take() {
            v.stop();
        }
    }

    fn grab_frame(&mut self, timeout: Duration) -> Result<Arc<Frame>> {
        self.ensure_video()?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(link) = &self.video {
                if let Some(f) = link.shared().take() {
                    return Ok(f);
                }
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        Err(anyhow!(
            "等画面超时（相机没出帧，可能没有画面信号或被别的程序占用）"
        ))
    }

    fn video_fps(&self) -> f32 {
        self.video
            .as_ref()
            .map(|v| {
                f32::from_bits(v.shared().fps.load(std::sync::atomic::Ordering::Relaxed))
            })
            .unwrap_or(0.0)
    }

    // ================= 键鼠 =================

    /// 按一下组合键，例如 `ctrl+alt+del`、`f2`、`enter`。
    fn require_connected(&self) -> Result<()> {
        if self.shared.is_connected() {
            return Ok(());
        }
        Err(anyhow!(
            "KVM 卡还没连上：检查卡是否插好；如果 GUI 版本正在运行，它独占着设备，需要先关掉"
        ))
    }

    fn hold_ms(&self) -> u64 {
        let ms = self.config.key_hold_ms as u64;
        if ms == 0 {
            KEY_HOLD_MS
        } else {
            ms
        }
    }

    fn tap_combo(&self, combo: &str) -> Result<()> {
        self.require_connected()?;
        let (mods, keys) = parse_combo(combo)?;
        self.send(keyboard_packet(mods, &keys));
        std::thread::sleep(Duration::from_millis(self.hold_ms()));
        self.send(keyboard_packet(0, &[]));
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<usize> {
        self.require_connected()?;
        let mut typed = 0;
        let mut skipped = 0;
        for ch in text.chars() {
            let Some((usage, shift)) = crate::keymap::char_usage(ch) else {
                skipped += 1;
                continue;
            };
            let mods = if shift { MOD_LSHIFT } else { 0 };
            if self.send(keyboard_packet(mods, &[usage])) {
                typed += 1;
            }
            std::thread::sleep(Duration::from_millis(self.hold_ms()));
            self.send(keyboard_packet(0, &[]));
            std::thread::sleep(Duration::from_millis(TYPE_GAP_MS));
        }
        if skipped > 0 {
            log::info!("打字时跳过 {skipped} 个无法映射的字符（非 ASCII）");
        }
        Ok(typed)
    }

    fn mouse_abs(&mut self, nx: f32, ny: f32) -> Result<()> {
        self.require_connected()?;
        let nx = nx.clamp(0.0, 1.0);
        let ny = ny.clamp(0.0, 1.0);
        let x = (nx * ABS_MAX as f32).round() as u16;
        let y = (ny * ABS_MAX as f32).round() as u16;
        self.pos = (x, y);
        self.send(abs_mouse_packet(0, x, y, 0));
        Ok(())
    }

    fn mouse_rel(&self, dx: i32, dy: i32) -> Result<()> {
        self.require_connected()?;
        for (sx, sy) in crate::input::split_rel(dx as f32, dy as f32) {
            self.send(rel_mouse_packet(0, sx, sy, 0));
            std::thread::sleep(Duration::from_millis(6));
        }
        Ok(())
    }

    fn mouse_click(&self, button: &str, count: u32) -> Result<()> {
        self.require_connected()?;
        let bit = match button {
            "left" | "l" => BTN_LEFT,
            "right" | "r" => BTN_RIGHT,
            "middle" | "m" => BTN_MIDDLE,
            other => return Err(anyhow!("不认识的鼠标键：{other}（left/right/middle）")),
        };
        let (x, y) = self.pos;
        for _ in 0..count.max(1) {
            self.send(abs_mouse_packet(bit, x, y, 0));
            std::thread::sleep(Duration::from_millis(45));
            self.send(abs_mouse_packet(0, x, y, 0));
            std::thread::sleep(Duration::from_millis(60));
        }
        Ok(())
    }

    fn mouse_scroll(&self, amount: i32) -> Result<()> {
        let (x, y) = self.pos;
        let mut left = amount;
        while left != 0 {
            let step = left.clamp(-127, 127) as i8;
            self.send(abs_mouse_packet(0, x, y, step));
            left -= step as i32;
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    }
}

/// 键名 → HID usage。够用即可：字母数字、功能键、方向键、编辑键。
fn key_usage(name: &str) -> Option<u8> {
    let v = match name {
        "enter" | "return" => 0x28,
        "esc" | "escape" => 0x29,
        "backspace" | "bksp" => 0x2A,
        "tab" => 0x2B,
        "space" | "spc" => 0x2C,
        "caps" | "capslock" => 0x39,
        "f1" => 0x3A,
        "f2" => 0x3B,
        "f3" => 0x3C,
        "f4" => 0x3D,
        "f5" => 0x3E,
        "f6" => 0x3F,
        "f7" => 0x40,
        "f8" => 0x41,
        "f9" => 0x42,
        "f10" => 0x43,
        "f11" => 0x44,
        "f12" => 0x45,
        "prtsc" | "printscreen" => 0x46,
        "scrolllock" => 0x47,
        "pause" => 0x48,
        "ins" | "insert" => 0x49,
        "home" => 0x4A,
        "pgup" | "pageup" => 0x4B,
        "del" | "delete" => 0x4C,
        "end" => 0x4D,
        "pgdn" | "pagedown" => 0x4E,
        "right" | "arrowright" => 0x4F,
        "left" | "arrowleft" => 0x50,
        "down" | "arrowdown" => 0x51,
        "up" | "arrowup" => 0x52,
        "numlock" => 0x53,
        _ => {
            let bytes = name.as_bytes();
            if bytes.len() == 1 {
                return crate::keymap::char_usage(bytes[0] as char).map(|(u, _)| u);
            }
            return None;
        }
    };
    Some(v)
}

/// `ctrl+shift+t` → (修饰位, [HID usage])
fn parse_combo(combo: &str) -> Result<(u8, Vec<u8>)> {
    let mut mods = 0u8;
    let mut keys: Vec<u8> = Vec::new();
    for part in combo.split('+').map(|s| s.trim().to_ascii_lowercase()) {
        match part.as_str() {
            "" => continue,
            "ctrl" | "control" => mods |= MOD_LCTRL,
            "shift" => mods |= MOD_LSHIFT,
            "alt" | "option" | "opt" => mods |= MOD_LALT,
            "cmd" | "gui" | "super" | "win" | "meta" => mods |= MOD_LGUI,
            other => {
                let usage =
                    key_usage(other).ok_or_else(|| anyhow!("不认识的按键：{other}"))?;
                keys.push(usage);
            }
        }
    }
    if keys.is_empty() && mods == 0 {
        return Err(anyhow!("按键为空"));
    }
    if keys.len() > 6 {
        return Err(anyhow!("一次最多 6 个普通键（6KRO 限制）"));
    }
    Ok((mods, keys))
}

// ================= 图片编码 =================

/// RGBA → PNG（纯 Rust，image crate 已在依赖里）。
fn frame_to_png(frame: &Frame) -> Result<Vec<u8>> {
    let buf = image::RgbaImage::from_raw(frame.width as u32, frame.height as u32, frame.rgba.clone())
        .ok_or_else(|| anyhow!("帧尺寸与像素数据不匹配"))?;
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(buf)
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| anyhow!("PNG 编码失败：{e}"))?;
    Ok(out.into_inner())
}

/// 标准 base64（带 padding），避免为了一个函数再加依赖。
fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            s.push(T[(n >> 6) as usize & 63] as char);
        } else {
            s.push('=');
        }
        if chunk.len() > 2 {
            s.push(T[n as usize & 63] as char);
        } else {
            s.push('=');
        }
    }
    s
}

// ================= 工具定义 =================

fn tools() -> Value {
    json!([
        {
            "name": "kvm_status",
            "description": "查看 KVM 卡连接状态、USB 切换状态、键盘鼠标活动位、视频流状态。先调这个确认设备在线。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "kvm_key",
            "description": "按一下组合键，发给被控机。例：enter、f2、esc、del、ctrl+alt+del、win+r、ctrl+shift+esc。支持 a-z、0-9、f1-f12、方向键、home/end/pgup/pgdn/ins/del/tab/space/backspace 等。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "combo": { "type": "string", "description": "组合键，用 + 连接，如 ctrl+alt+del" }
                },
                "required": ["combo"]
            }
        },
        {
            "name": "kvm_type",
            "description": "把一段 ASCII 文本逐字敲进被控机（相当于真人打字）。中文等非 ASCII 字符会被跳过——被控机上的输入法不归我们管。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "要输入的文本" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "kvm_mouse_move",
            "description": "把被控机鼠标移到画面的相对位置。x/y 取 0..1，左上角是 (0,0)，右下角是 (1,1)。绝对定位不依赖被控机分辨率。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "水平位置 0..1" },
                    "y": { "type": "number", "description": "垂直位置 0..1" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "kvm_mouse_click",
            "description": "在当前光标位置点击。可先 kvm_mouse_move 再点。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "哪个键，默认 left" },
                    "count": { "type": "integer", "description": "点几下，默认 1（2 = 双击）" }
                }
            }
        },
        {
            "name": "kvm_mouse_scroll",
            "description": "滚轮。正数向下滚，负数向上滚。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "amount": { "type": "integer", "description": "滚动格数，如 3 或 -3" }
                },
                "required": ["amount"]
            }
        },
        {
            "name": "kvm_screenshot",
            "description": "抓一帧被控机画面。返回 PNG 图片（MCP image content）+ 保存路径。save=false 只返回图片不落盘。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "save": { "type": "boolean", "description": "是否存到截图目录，默认 true" }
                }
            }
        },
        {
            "name": "kvm_video",
            "description": "开/关/查被控机画面流。截图和查看画面都需要流开着（截图会自动开）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop", "status"], "description": "操作" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "kvm_usb_switch",
            "description": "切换 KVM 卡的 USB 数据线走向：host=接本机（本机当键盘用）、target=接被控机（被控机能识别键鼠）、off=断电悬空。危险操作：切到 off 相当于拔掉被控机的键盘鼠标。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "enum": ["host", "target", "off", "query"], "description": "目标状态" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "kvm_clip_get",
            "description": "取回被控机剪贴板：读剪贴板中转槽（被控机需在浏览器打开 /clip 并点过「上传给主控」），返回文本并同时写进本机系统剪贴板。KVM 卡没有数据回传通道，所以这是被控机→主控唯一的通路。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "kvm_agent_status",
            "description": "看被控机 agent（剪贴板直通）是否在线：返回在线台数与最近一次被控机剪贴板。装了 kvm-agent 的被控机，剪贴板是全自动双向同步的，比 HID 逐字打字快且支持中文。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "kvm_clip_put",
            "description": "把文本放进剪贴板中转槽，被控机在浏览器 /clip 页面点「取回主控剪贴板」即可粘贴使用（不受 HID 只能打 ASCII 的限制，支持中文/emoji）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "要共享的文本" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "kvm_reset",
            "description": "软复位 KVM 卡上的 MCU（等同于重新插拔卡，不影响被控机）。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "kvm_devices",
            "description": "列出本机识别到的 KVM 卡与所有 UVC 采集设备（含分辨率格式）。",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "kvm_logs",
            "description": "看 KVM 客户端最近的日志（连接、切换、错误）。排查“为什么没反应”时用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "最多几条，默认 40" }
                }
            }
        }
    ])
}

// ================= 工具执行 =================

/// 返回 (文本, 可选 PNG)
fn call_tool(srv: &mut Server, name: &str, args: &Value) -> Result<(String, Option<Vec<u8>>)> {
    match name {
        "kvm_status" => {
            let connected = srv.shared.is_connected();
            let status = srv.shared.status();
            let switch = srv.shared.switch();
            let devices = srv.shared.devices().len();
            let video = srv.video.as_ref().map(|v| {
                json!({
                    "fps": f32::from_bits(v.shared().fps.load(std::sync::atomic::Ordering::Relaxed)),
                    "frames": v.shared().frames.load(std::sync::atomic::Ordering::Relaxed),
                    "format": v.shared().format(),
                    "error": v.shared().error(),
                })
            });
            let text = json!({
                "connected": connected,
                "kvm_devices": devices,
                "usb_switch": switch.map(|s| json!({
                    "power": s.power,
                    "data_to_target": s.direction_target,
                    "enabled": s.enabled,
                })),
                "mcu": status.map(|s| json!({
                    "ready": s.ready(),
                    "usb1_ok": s.usb1_ok(),
                    "usb2_ok": s.usb2_ok(),
                    "keyboard_active": s.kbd_active(),
                    "mouse_active": s.mouse_active(),
                    "num_lock": s.num_lock(),
                    "caps_lock": s.caps_lock(),
                    "scroll_lock": s.scroll_lock(),
                })),
                "packets_sent": srv.shared.packets_sent(),
                "video": video,
                "pointer": { "x": srv.pos.0, "y": srv.pos.1, "max": ABS_MAX },
                "shot_dir": srv.config.shot_dir,
                "record_dir": srv.config.record_dir,
            });
            Ok((text.to_string(), None))
        }
        "kvm_key" => {
            let combo = args
                .get("combo")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("缺少 combo 参数"))?;
            srv.tap_combo(combo)?;
            Ok((format!("已发送 {combo}"), None))
        }
        "kvm_type" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("缺少 text 参数"))?;
            let n = srv.type_text(text)?;
            Ok((format!("已输入 {n} 个字符"), None))
        }
        "kvm_mouse_move" => {
            let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.5) as f32;
            let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.5) as f32;
            srv.mouse_abs(x, y)?;
            Ok((
                format!("鼠标移到 x={x:.3} y={y:.3}（{}×{}）", srv.pos.0, srv.pos.1),
                None,
            ))
        }
        "kvm_mouse_click" => {
            let button = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left");
            let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            srv.mouse_click(button, count)?;
            Ok((format!("点击 {button} ×{count}"), None))
        }
        "kvm_mouse_scroll" => {
            let amount = args.get("amount").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            srv.mouse_scroll(amount)?;
            Ok((format!("滚轮 {amount}"), None))
        }
        "kvm_screenshot" => {
            let save = args.get("save").and_then(|v| v.as_bool()).unwrap_or(true);
            let frame = srv.grab_frame(Duration::from_secs(4))?;
            let png = frame_to_png(&frame)?;
            let mut note = format!(
                "画面 {}×{}（PNG {:.0} KB）",
                frame.width,
                frame.height,
                png.len() as f64 / 1024.0
            );
            if save {
                match shot::save(&frame, &srv.config.shot_dir) {
                    Ok(s) => note.push_str(&format!("，已保存 {}", s.path.display())),
                    Err(e) => note.push_str(&format!("，保存失败：{e}")),
                }
            }
            Ok((note, Some(png)))
        }
        "kvm_video" => {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("缺少 action 参数"))?;
            match action {
                "start" => {
                    srv.ensure_video()?;
                    std::thread::sleep(Duration::from_millis(300));
                    let fps = srv.video_fps();
                    Ok((format!("视频流已启动（{fps:.1} fps）"), None))
                }
                "stop" => {
                    srv.stop_video();
                    Ok(("视频流已停止".to_string(), None))
                }
                "status" => {
                    let running = srv.video.is_some();
                    let fps = srv.video_fps();
                    Ok((format!("running={running} fps={fps:.1}"), None))
                }
                other => Err(anyhow!("不认识的 action：{other}")),
            }
        }
        "kvm_clip_get" => {
            let cfg = crate::config::Config::load();
            let base = format!("http://127.0.0.1:{}", cfg.web_port);

            // 1) 有 agent 在线就直接用它缓存的那份（最实时、无需被控机开浏览器）
            let mut via = "bridge";
            let mut text = String::new();
            if let Ok(body) = crate::netinfo::http_request(
                "GET",
                &format!("{base}/api/agent?t={}", cfg.web_token),
                &cfg.web_token,
                None,
            ) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                    let peers = v["peers"].as_array().map(|a| a.len()).unwrap_or(0);
                    let last = v["last_from_target"].as_str().unwrap_or("").to_string();
                    if peers > 0 && !last.is_empty() {
                        text = last;
                        via = "agent";
                    }
                }
            }

            // 2) 没有 agent 就退回中转槽
            if text.is_empty() {
                let body = crate::netinfo::http_request(
                    "GET",
                    &format!("{base}/api/clip?t={}", cfg.web_token),
                    &cfg.web_token,
                    None,
                )
                .map_err(|e| anyhow!("{e}（浏览器访问没开？）"))?;
                text = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v["text"].as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
            }

            let wrote = !text.is_empty() && crate::clipboard::write(&text);
            Ok((
                json!({
                    "text": text,
                    "chars": text.chars().count(),
                    "wrote_system_clipboard": wrote,
                    "via": via,
                })
                .to_string(),
                None,
            ))
        }
        "kvm_agent_status" => {
            let cfg = crate::config::Config::load();
            let url = format!(
                "http://127.0.0.1:{}/api/agent?t={}",
                cfg.web_port, cfg.web_token
            );
            let body = crate::netinfo::http_request("GET", &url, &cfg.web_token, None)
                .map_err(|e| anyhow!("{e}（浏览器访问没开？）"))?;
            Ok((body, None))
        }
        "kvm_clip_put" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("缺少 text 参数"))?;
            let cfg = crate::config::Config::load();
            let url = format!(
                "http://127.0.0.1:{}/api/clip?t={}",
                cfg.web_port, cfg.web_token
            );
            crate::netinfo::http_request("POST", &url, &cfg.web_token, Some(text))
                .map_err(|e| anyhow!("{e}（浏览器访问没开？）"))?;
            Ok((json!({ "ok": true, "chars": text.chars().count() }).to_string(), None))
        }
        "kvm_usb_switch" => {
            let target = args
                .get("target")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("缺少 target 参数"))?;
            let sub = match target {
                "off" | "none" => SWITCH_FLOAT,
                "host" | "master" => SWITCH_MASTER,
                "target" => SWITCH_TARGET,
                "query" => SWITCH_QUERY,
                other => return Err(anyhow!("不认识的 target：{other}")),
            };
            srv.send(switch_packet(sub));
            if sub == SWITCH_QUERY {
                srv.service.query_switch();
                std::thread::sleep(Duration::from_millis(200));
                let s = srv.shared.switch();
                let text = json!({
                    "power": s.map(|x| x.power),
                    "data_to_target": s.map(|x| x.direction_target),
                    "enabled": s.map(|x| x.enabled),
                });
                return Ok((text.to_string(), None));
            }
            Ok((format!("USB 切换 → {target}"), None))
        }
        "kvm_reset" => {
            srv.send(reset_packet());
            Ok(("已发送 MCU 软复位".to_string(), None))
        }
        "kvm_devices" => {
            let kvm: Vec<Value> = srv
                .shared
                .devices()
                .into_iter()
                .map(|d| json!({ "path": d.path, "interface": d.interface, "label": d.label() }))
                .collect();
            let cams: Vec<Value> = video::list_cameras()
                .unwrap_or_default()
                .into_iter()
                .map(|c| json!({ "name": c.display(), "uvc": c.likely_uvc }))
                .collect();
            Ok((json!({ "kvm": kvm, "cameras": cams }).to_string(), None))
        }
        "kvm_logs" => {
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(40) as usize;
            let lines: Vec<String> = srv
                .shared
                .log_lines()
                .into_iter()
                .rev()
                .take(limit)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            Ok((lines.join("\n"), None))
        }
        other => Err(anyhow!("没有这个工具：{other}")),
    }
}

// ================= JSON-RPC 主循环 =================

pub fn serve() -> Result<()> {
    let mut srv = Server::new()?;
    let mut out = std::io::stdout();
    let stdin = std::io::stdin();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0", "id": Value::Null,
                    "error": { "code": -32700, "message": format!("JSON 解析失败：{e}") }
                });
                writeln!(out, "{err}")?;
                out.flush()?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // 通知（没有 id）不需要应答
        if id.is_none() || id == Some(Value::Null) {
            if method == "notifications/initialized" {
                log::info!("MCP 客户端初始化完成");
            }
            continue;
        }
        let id = id.unwrap();

        let result: Result<Value> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "kvm-card-mini",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "这是 CH582F + MS2131 USB KVM 卡的控制端：能看被控机画面、发键鼠、切 USB、截图。先 kvm_status 确认设备在线。"
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match call_tool(&mut srv, name, &args) {
                    Ok((text, image)) => {
                        let mut content = vec![json!({ "type": "text", "text": text })];
                        if let Some(png) = image {
                            content.push(json!({
                                "type": "image",
                                "data": base64(&png),
                                "mimeType": "image/png"
                            }));
                        }
                        Ok(json!({ "content": content, "isError": false }))
                    }
                    Err(e) => Ok(json!({
                        "content": [{ "type": "text", "text": format!("{e:#}") }],
                        "isError": true
                    })),
                }
            }
            "resources/list" => Ok(json!({ "resources": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            other => Err(anyhow!("不支持的方法：{other}")),
        };

        let reply = match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(e) => json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("{e:#}") }
            }),
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}
