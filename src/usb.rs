//! USB 传输层：设备发现、EP1 收发、状态轮询。
//!
//! **为什么用 hidapi 而不是 libusb**：这块卡跑的是 CH582F 的 HID 固件
//! （report descriptor 是 usage_page 0xFF00 / 10 字节 IN + 10 字节 OUT 的
//! vendor usage）。设备枚举时 bInterfaceClass 落在 HID 类上，macOS 的
//! IOHIDFamily 会先把接口认领走，libusb 想 claim 接口会拿到
//! `kIOReturnExclusiveAccess`（Access denied）。hidapi 走的是系统自带的
//! IOHIDManager，跟键盘鼠标一个通道，不需要任何权限，也不抢内核驱动。
//!
//! HID 报告的封装方式：设备没有定义 report ID（descriptor 里没有 Report ID
//! 项），所以 hidapi 写入时必须自己补一个 0x00 作为 report ID，即
//! 65 字节 = `[0x00][10 字节报文]`；读取时拿到的是裸 10 字节。
//!
//! 所有 USB I/O 都在同一个后台线程里串行执行：固件的 EP1 是一问一答式的
//! 中断端点，多线程并发读写会互相抢应答。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use hidapi::{HidApi, HidDevice};

use crate::protocol::*;

/// 状态轮询周期。固件无主动上报，只能定时询问。
const POLL_INTERVAL: Duration = Duration::from_millis(1000);
/// 读应答超时（设备不应答时正常会超时）。
const READ_TIMEOUT: Duration = Duration::from_millis(150);
/// 日志最多保留多少条。
const LOG_CAP: usize = 300;
/// HID 写入缓冲：1 字节 report ID + 10 字节报文。
const OUT_BUF_LEN: usize = PACKET_LEN + 1;

type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    pub path: String,
    pub interface: i32,
    pub serial: Option<String>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
}

impl DeviceEntry {
    pub fn label(&self) -> String {
        let mut parts = vec![self
            .product
            .clone()
            .unwrap_or_else(|| "KOU".into())];
        if self.interface >= 0 {
            parts.push(format!("接口 {}", self.interface));
        }
        if let Some(s) = self.serial.as_ref().filter(|s| !s.is_empty()) {
            parts.push(s.clone());
        }
        parts.join(" · ")
    }
}

/// 枚举匹配 VID/PID 的设备（只能在常驻的 USB 线程里调用）。
fn list_devices_raw() -> Result<Vec<DeviceEntry>> {
    let api = HidApi::new().context("无法初始化 HID 子系统")?;
    Ok(api
        .device_list()
        .filter(|d| d.vendor_id() == VENDOR_ID && d.product_id() == PRODUCT_ID)
        .map(|d| DeviceEntry {
            path: d.path().to_string_lossy().into_owned(),
            interface: d.interface_number(),
            serial: d.serial_number().map(|s| s.to_string()),
            manufacturer: d.manufacturer_string().map(|s| s.to_string()),
            product: d.product_string().map(|s| s.to_string()),
        })
        .collect())
}

/// 连接层共享状态：UI 直接读，后台线程写。
/// 网页服务的对外状态（由核心服务写，其它端只读）。
#[derive(Clone, Debug, Default)]
pub struct WebInfo {
    pub on: bool,
    pub port: u16,
    /// 带 token 的完整地址
    pub url: String,
    /// 启动失败的原因（端口被占等）
    pub error: Option<String>,
}

/// 录制状态（核心服务写，其它端只读）。
#[derive(Clone, Debug)]
pub struct RecordInfo {
    /// idle / recording / finalizing
    pub state: String,
    pub elapsed: f64,
    pub frames: u64,
    pub dropped: u64,
    pub path: String,
    pub audio: bool,
    pub error: Option<String>,
}

impl Default for RecordInfo {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            elapsed: 0.0,
            frames: 0,
            dropped: 0,
            path: String::new(),
            audio: false,
            error: None,
        }
    }
}

/// 一台已连上的被控机（UI 展示用）。
#[derive(Clone, Debug, Default)]
pub struct AgentPeer {
    pub name: String,
    pub os: String,
    pub addr: String,
    pub clips_in: u64,
    pub clips_out: u64,
}

/// 一条聊天记录。
#[derive(Clone, Debug, Default)]
pub struct AgentChat {
    pub from_target: bool,
    pub text: String,
    pub at: String,
}

/// 被控机 agent 会话状态（核心服务广播）。
#[derive(Clone, Debug, Default)]
pub struct AgentState {
    pub on: bool,
    pub port: u16,
    pub auto_sync: bool,
    pub peers: Vec<AgentPeer>,
    pub last_from_target: String,
    pub error: Option<String>,
    /// 是否已让被控机屏蔽本机键鼠。
    pub blocked: bool,
    /// 被控机自述：OS / 版本 / 输入法 / MAC …
    pub target: Vec<(String, String)>,
    /// 聊天记录。
    pub chat: Vec<AgentChat>,
    /// 终端输出。
    pub shell: Vec<String>,
    /// 输入法体检 / 修复输出。
    pub ime: Vec<String>,
    /// 最近收齐的文件：(文件名, 字节数)。
    pub file: Option<(String, u64)>,
    /// 被控机当前目录列表（文件浏览器用）。
    pub ls: Option<crate::agent::DirListing>,
    /// 正在接收的文件进度：(名字, 已完成片数, 总片数)。
    pub rx: Option<(String, u64, u64)>,
    /// 最近一次续传探针结果（上传前查"已经传了多少"）。
    pub probe: Option<crate::agent::ProbeInfo>,
}

pub struct Shared {
    pub connected: AtomicBool,
    pub status: Mutex<Option<StatusReport>>,
    pub switch: Mutex<Option<SwitchReport>>,
    pub error: Mutex<Option<String>>,
    pub log: Mutex<VecDeque<String>>,
    pub packets_sent: AtomicU64,
    /// 每次状态更新自增，UI 用来判断要不要重绘。
    pub version: AtomicU64,
    /// 枚举到的设备列表（由 USB 线程写，UI 只读）。
    pub devices: Mutex<Vec<DeviceEntry>>,
    pub devices_version: AtomicU64,
    /// 网页服务状态（核心服务广播下来）。
    pub web: Mutex<Option<WebInfo>>,
    /// 录制状态（核心服务广播下来）。
    pub record: Mutex<Option<RecordInfo>>,
    /// 被控机 agent 状态（核心服务广播下来）。
    pub agent: Mutex<Option<AgentState>>,
    notify: Notify,
}

impl Shared {
    pub fn new(notify: Notify) -> Self {
        Self {
            connected: AtomicBool::new(false),
            status: Mutex::new(None),
            switch: Mutex::new(None),
            error: Mutex::new(None),
            log: Mutex::new(VecDeque::new()),
            packets_sent: AtomicU64::new(0),
            version: AtomicU64::new(0),
            devices: Mutex::new(Vec::new()),
            devices_version: AtomicU64::new(0),
            web: Mutex::new(None),
            record: Mutex::new(None),
            agent: Mutex::new(None),
            notify,
        }
    }

    /// 被控机 agent 状态快照。
    pub fn agent_info(&self) -> Option<AgentState> {
        self.agent.lock().ok().and_then(|g| g.clone())
    }

    /// 网页服务状态快照。
    pub fn web_info(&self) -> Option<WebInfo> {
        self.web.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_web_info(&self, info: Option<WebInfo>) {
        if let Ok(mut slot) = self.web.lock() {
            *slot = info;
        }
        self.version.fetch_add(1, Ordering::Relaxed);
        (self.notify)();
    }

    /// 录制状态快照。
    pub fn record_info(&self) -> Option<RecordInfo> {
        self.record.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_record_info(&self, info: Option<RecordInfo>) {
        if let Ok(mut slot) = self.record.lock() {
            *slot = info;
        }
        (self.notify)();
    }

    pub fn log(&self, msg: impl Into<String>) {
        let line = format!("{} {}", now_stamp(), msg.into());
        log::info!("{line}");
        if let Ok(mut log) = self.log.lock() {
            log.push_back(line);
            while log.len() > LOG_CAP {
                log.pop_front();
            }
        }
        (self.notify)();
    }

    pub fn clear_error(&self) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = None;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> Option<StatusReport> {
        self.status.lock().ok()?.clone()
    }

    pub fn switch(&self) -> Option<SwitchReport> {
        self.switch.lock().ok()?.clone()
    }

    #[allow(dead_code)]
    pub fn last_error(&self) -> Option<String> {
        self.error.lock().ok()?.clone()
    }

    pub fn packets_sent(&self) -> u64 {
        self.packets_sent.load(Ordering::Relaxed)
    }

    pub fn devices(&self) -> Vec<DeviceEntry> {
        self.devices
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default()
    }

    pub fn set_devices(&self, list: Vec<DeviceEntry>) {
        if let Ok(mut slot) = self.devices.lock() {
            *slot = list;
        }
        self.devices_version.fetch_add(1, Ordering::Relaxed);
        (self.notify)();
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.log
            .lock()
            .map(|l| l.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn now_stamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

enum Msg {
    Packet([u8; PACKET_LEN]),
    QuerySwitch,
    /// 要求连接 / 断开。
    SetConnect(bool),
    /// 重新枚举设备。
    Refresh,
    Shutdown,
}

/// 可克隆的报文发送端，给「逐字粘贴」这类后台线程用。
///
/// 两种后端：本进程直接持有 USB 线程（单机模式），或转发给核心服务（总线模式）。
#[derive(Clone)]
pub struct PacketTx {
    local: Option<Sender<Msg>>,
    bus: Option<Arc<crate::bus::BusClient>>,
}

impl PacketTx {
    fn local(tx: Sender<Msg>) -> Self {
        Self {
            local: Some(tx),
            bus: None,
        }
    }

    fn bus(client: Arc<crate::bus::BusClient>) -> Self {
        Self {
            local: None,
            bus: Some(client),
        }
    }

    /// 带超时发送；返回 false 表示连接已关闭或队列长期阻塞。
    pub fn send_timeout(&self, packet: [u8; PACKET_LEN], timeout: Duration) -> bool {
        let _ = timeout;
        if let Some(client) = &self.bus {
            return client.send_packet(packet, true);
        }
        match &self.local {
            Some(tx) => tx.send_timeout(Msg::Packet(packet), timeout).is_ok(),
            None => false,
        }
    }
}

/// 到 KVM 卡的服务端：一条常驻线程包办「枚举 / 连接 / 收发 / 轮询」。
///
/// **为什么必须是常驻线程**：hidapi 的 macOS 后端把 IOHIDDevice 调度到
/// 「调用它的那个线程」的 CFRunLoop 上。如果那个线程用完就退出（比如临时
/// `thread::scope` 线程），runloop 被销毁，再访问就 `EXC_BREAKPOINT`
/// （`IOHIDDeviceScheduleWithRunLoop` → `CFRunLoopAddSource` → SIGTRAP）。
/// 所以所有 hidapi 操作都留在这个名字固定、活到进程结束的线程里。
pub struct UsbService {
    tx: Sender<Msg>,
}

impl UsbService {
    pub fn start(shared: Arc<Shared>) -> Result<Self> {
        let (tx, rx) = bounded::<Msg>(256);
        let worker_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("kvm-usb".into())
            .spawn(move || service_loop(rx, worker_shared))
            .context("无法创建 USB 线程")?;
        let service = Self { tx };
        service.refresh_devices();
        Ok(service)
    }

    /// 发一个报文。队列满时丢弃（鼠标移动属于可丢信息）。
    pub fn send(&self, packet: [u8; PACKET_LEN]) -> bool {
        self.tx.try_send(Msg::Packet(packet)).is_ok()
    }

    /// 拿一个可克隆的发送端（给后台线程用）。
    pub fn packet_tx(&self) -> PacketTx {
        PacketTx::local(self.tx.clone())
    }

    /// 发一个报文，队列满时阻塞一会儿（按键不能丢）。
    pub fn send_urgent(&self, packet: [u8; PACKET_LEN]) {
        let _ = self
            .tx
            .send_timeout(Msg::Packet(packet), Duration::from_millis(50));
    }

    pub fn query_switch(&self) {
        let _ = self.tx.try_send(Msg::QuerySwitch);
    }

    pub fn refresh_devices(&self) {
        let _ = self.tx.try_send(Msg::Refresh);
    }

    pub fn set_connect(&self, on: bool) {
        let _ = self.tx.try_send(Msg::SetConnect(on));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Msg::Shutdown);
    }
}

impl Drop for UsbService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_device_raw() -> Result<HidDevice> {
    let api = HidApi::new().context("无法初始化 HID 子系统")?;
    let dev = api
        .open(VENDOR_ID, PRODUCT_ID)
        .map_err(|e| map_open_error(&e))?;

    // 清掉可能残留的上一轮应答，避免把旧包当成握手结果。
    let mut scratch = [0u8; 64];
    for _ in 0..8 {
        match dev.read_timeout(&mut scratch, 20) {
            Ok(n) if n > 0 => continue,
            _ => break,
        }
    }

    // 握手：cmd 3 必须有应答，否则说明固件不是这一套协议。
    write_packet(&dev, &read_status_packet()).context("写入握手报文失败")?;
    match dev.read_timeout(&mut scratch, 400) {
        Ok(n) if n >= 3 && scratch[0] == CMD_READ_STATUS => {}
        Ok(n) if n > 0 => {
            return Err(anyhow!(
                "设备有应答但不是预期格式（{} 字节：{}）。固件版本可能不兼容。",
                n,
                hex(&scratch[..n])
            ))
        }
        Ok(_) => {
            return Err(anyhow!(
                "设备没有响应读状态命令。请确认固件已烧录（HID 版或 WebUSB 版均可），\
                 并换一个 USB 口试试。"
            ))
        }
        Err(e) => return Err(anyhow!("读握手应答失败：{e}")),
    }
    Ok(dev)
}

fn map_open_error(e: &hidapi::HidError) -> anyhow::Error {
    let text = e.to_string();
    let lower = text.to_lowercase();
    // macOS 独占失败有两种表现：hidapi 的 "exclusive access" 文案，
    // 或 IOKit 原始码 kIOReturnExclusiveAccess = 0xE00002C5（十进制 3758097093）。
    let exclusive = lower.contains("exclusive")
        || lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("0xe00002c5")
        || lower.contains("e00002c5")
        || text.contains("3758097093")
        || lower.contains("kiorreturnexclusiveaccess");
    if exclusive {
        anyhow!(
            "KVM 卡被另一个进程独占了，打不开（{text}）。\n\
             同一张卡同一时间只能有一个进程持有。最常见的情况：\n\
             · 桌面端（KOU.app）正在运行 —— 网页访问请在桌面端左侧栏\
              「远程访问（浏览器）」里打开，这样桌面端和浏览器共用同一个核心服务；\n\
             · 另开了一个 --web --standalone / --mcp 进程 —— 先退掉它；\n\
             · 旧版进程没退干净 —— 执行 `pkill -f kou` 后重试。\n\
             查当前是谁持卡：`lsof | grep -i KVM` 或活动监视器里搜 kou。"
        )
    } else {
        anyhow!(
            "没有找到可用的 KVM 卡（VID:PID = {VENDOR_ID:04X}:{PRODUCT_ID:04X}）：{text}。\n\
             请确认卡片已插好，且没有别的程序把它拔走。"
        )
    }
}

/// 常驻线程主循环：连接管理 + 收发包 + 定时轮询。
fn service_loop(rx: Receiver<Msg>, shared: Arc<Shared>) {
    let mut dev: Option<HidDevice> = None;
    let mut want_connect = false;
    let mut last_try = Instant::now() - Duration::from_secs(10);
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    let mut last_error: Option<String> = None;
    let mut buf = [0u8; 64];
    let mut shutting_down = false;

    while !shutting_down {
        // ---- 1) 连接管理 ----
        if want_connect && dev.is_none() && last_try.elapsed() >= Duration::from_secs(1) {
            last_try = Instant::now();
            match open_device_raw() {
                Ok(d) => {
                    let label = shared
                        .devices()
                        .first()
                        .map(|e| e.label())
                        .unwrap_or_else(|| "KOU".into());
                    shared.log(format!(
                        "已连接 {label}（VID:PID = {VENDOR_ID:04X}:{PRODUCT_ID:04X}，HID 通道）"
                    ));
                    shared.clear_error();
                    shared.connected.store(true, Ordering::Relaxed);
                    last_error = None;
                    dev = Some(d);
                    last_poll = Instant::now() - Duration::from_secs(10);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if last_error.as_deref() != Some(msg.as_str()) {
                        shared.log(msg.clone());
                        if let Ok(mut slot) = shared.error.lock() {
                            *slot = Some(msg.clone());
                        }
                        last_error = Some(msg);
                    }
                }
            }
        }
        if !want_connect && dev.is_some() {
            dev = None;
            shared.connected.store(false, Ordering::Relaxed);
            shared.log("已断开 KVM 卡");
        }

        // ---- 2) 定时轮询状态 ----
        if dev.is_some() && last_poll.elapsed() >= POLL_INTERVAL {
            last_poll = Instant::now();
            if let Some(d) = &dev {
                if let Err(e) = query_status(d, &mut buf, &shared) {
                    shared.log(format!("轮询状态失败：{e}"));
                    dev = None;
                    shared.connected.store(false, Ordering::Relaxed);
                }
            }
        }

        // ---- 3) 处理命令（有设备时先发队列里的报文）----
        let msg = rx.recv_timeout(Duration::from_millis(20));
        let Ok(msg) = msg else {
            continue;
        };
        match msg {
            Msg::Shutdown => shutting_down = true,
            Msg::SetConnect(on) => {
                want_connect = on;
                if !on {
                    dev = None;
                    shared.connected.store(false, Ordering::Relaxed);
                } else {
                    last_try = Instant::now() - Duration::from_secs(10);
                }
            }
            Msg::Refresh => match list_devices_raw() {
                Ok(list) => {
                    if list.is_empty() {
                        shared.log(format!(
                            "没有发现 KVM 卡（VID:PID = {VENDOR_ID:04X}:{PRODUCT_ID:04X}）"
                        ));
                    }
                    shared.set_devices(list);
                }
                Err(e) => shared.log(format!("枚举设备失败：{e:#}")),
            },
            Msg::QuerySwitch => {
                if let Some(d) = &dev {
                    if let Err(e) = query_switch(d, &mut buf, &shared) {
                        shared.log(format!("查询切换状态失败：{e}"));
                        dev = None;
                        shared.connected.store(false, Ordering::Relaxed);
                    }
                }
            }
            Msg::Packet(p) => {
                if let Some(d) = &dev {
                    if let Err(e) = write_packet(d, &p) {
                        shared.log(format!("写入失败：{e}"));
                        dev = None;
                        shared.connected.store(false, Ordering::Relaxed);
                    } else {
                        shared.packets_sent.fetch_add(1, Ordering::Relaxed);
                        // 诊断开关：KOU_DEBUG_INPUT=1 时把键盘报文原样打进日志，
                        // 用来判断「报文发对了但被控机没吃到」还是「报文本身不对」。
                        if std::env::var_os("KOU_DEBUG_INPUT").is_some() {
                            static PKT_DIAG: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(0);
                            if p[0] == 0x01 && PKT_DIAG.fetch_add(1, Ordering::Relaxed) < 200 {
                                shared.log(format!("键盘报文 {:02X?}", &p[..]));
                            }
                        }
                    }
                }
            }
        }
    }
    shared.connected.store(false, Ordering::Relaxed);
    (shared.notify)();
}

/// 写一个 10 字节报文（自动补 report ID 0）。
fn write_packet(dev: &HidDevice, packet: &[u8; PACKET_LEN]) -> Result<()> {
    let mut buf = [0u8; OUT_BUF_LEN];
    buf[0] = 0x00; // report ID
    buf[1..].copy_from_slice(packet);
    let n = dev.write(&buf).context("HID 写入被拒绝")?;
    if n == 0 {
        return Err(anyhow!("HID 写入返回 0 字节"));
    }
    Ok(())
}

fn read_packet(dev: &HidDevice, buf: &mut [u8; 64]) -> Result<Option<usize>> {
    match dev.read_timeout(buf, READ_TIMEOUT.as_millis() as i32) {
        Ok(0) => Ok(None),
        Ok(n) => Ok(Some(n)),
        Err(e) => Err(anyhow!("HID 读取失败：{e}")),
    }
}

fn query_status(dev: &HidDevice, buf: &mut [u8; 64], shared: &Arc<Shared>) -> Result<()> {
    write_packet(dev, &read_status_packet())?;
    if let Some(n) = read_packet(dev, buf)? {
        if let Some(st) = parse_status(&buf[..n]) {
            if let Ok(mut slot) = shared.status.lock() {
                *slot = Some(st);
            }
            shared.version.fetch_add(1, Ordering::Relaxed);
            (shared.notify)();
        }
    }
    Ok(())
}

fn query_switch(dev: &HidDevice, buf: &mut [u8; 64], shared: &Arc<Shared>) -> Result<()> {
    write_packet(dev, &switch_packet(SWITCH_QUERY))?;
    if let Some(n) = read_packet(dev, buf)? {
        if let Some(sw) = parse_switch(&buf[..n]) {
            if let Ok(mut slot) = shared.switch.lock() {
                *slot = Some(sw);
            }
            shared.version.fetch_add(1, Ordering::Relaxed);
            (shared.notify)();
        }
    }
    Ok(())
}

/// 命令行自检：把能查到的硬件信息全部打出来，方便排查环境问题。
pub fn probe() -> Result<()> {
    println!("== KOU 自检 ==");
    let api = HidApi::new().context("无法初始化 HID 子系统（hidapi）")?;

    let mut matched = false;
    for info in api.device_list() {
        if info.vendor_id() != VENDOR_ID || info.product_id() != PRODUCT_ID {
            continue;
        }
        matched = true;
        println!(
            "设备：{:04X}:{:04X}  接口 {}  usage_page=0x{:04X} usage=0x{:04X}",
            info.vendor_id(),
            info.product_id(),
            info.interface_number(),
            info.usage_page(),
            info.usage()
        );
        println!(
            "  厂商={:?} 产品={:?} 序列号={:?}",
            info.manufacturer_string().unwrap_or(""),
            info.product_string().unwrap_or(""),
            info.serial_number().unwrap_or("")
        );
        println!("  路径={}", info.path().to_string_lossy());
    }
    if !matched {
        println!(
            "未发现 KVM 卡（VID:PID = {VENDOR_ID:04X}:{PRODUCT_ID:04X}）。请检查 USB 线与接线。"
        );
        return Ok(());
    }

    let dev = match api.open(VENDOR_ID, PRODUCT_ID) {
        Ok(d) => d,
        Err(e) => {
            println!("  打开失败：{}", map_open_error(&e));
            return Ok(());
        }
    };

    let mut desc = [0u8; 1024];
    if let Ok(n) = dev.get_report_descriptor(&mut desc) {
        println!("  HID 报告描述符（{n} 字节）：{}", hex(&desc[..n]));
    }

    let mut buf = [0u8; 64];
    write_packet(&dev, &read_status_packet())?;
    match dev.read_timeout(&mut buf, 400) {
        Ok(0) => println!("  读状态：无应答（固件未就绪或需复位）"),
        Ok(n) => {
            println!("  读状态应答（{n} 字节）：{}", hex(&buf[..n]));
            match parse_status(&buf[..n]) {
                Some(st) => println!(
                    "  → 就绪={} USB1={} USB2={} 键盘活动={} 鼠标活动={} 大写={} 数字={} 滚动={} LED自动={}",
                    st.ready(),
                    st.usb1_ok(),
                    st.usb2_ok(),
                    st.kbd_active(),
                    st.mouse_active(),
                    st.caps_lock(),
                    st.num_lock(),
                    st.scroll_lock(),
                    st.led_auto
                ),
                None => println!("  → 应答不是 0x03 状态包"),
            }
        }
        Err(e) => println!("  读状态失败：{e}"),
    }

    write_packet(&dev, &switch_packet(SWITCH_QUERY))?;
    match dev.read_timeout(&mut buf, 400) {
        Ok(0) => println!("  切换状态查询：无应答"),
        Ok(n) => match parse_switch(&buf[..n]) {
            Some(sw) => println!(
                "  切换状态：供电={} 数据线={} 使能={}",
                sw.power,
                if sw.direction_target {
                    "被控端"
                } else {
                    "上位机"
                },
                sw.enabled
            ),
            None => println!("  切换应答：{}", hex(&buf[..n])),
        },
        Err(e) => println!("  切换状态查询失败：{e}"),
    }
    Ok(())
}

/// `--selftest-input`：把一整套键鼠报文真发一遍，确认卡照单全收。
///
/// 和 `--probe` 的区别是它不只看状态，而是真的往被控端送键鼠。
/// 如果被控端是一台电脑，屏幕上会看到 A 被敲、指针跳到画面中线。
pub fn selftest_input() -> Result<()> {
    println!("== 键鼠报文自检 ==");
    let api = HidApi::new().context("无法初始化 HID 子系统（hidapi）")?;
    let dev = match api.open(VENDOR_ID, PRODUCT_ID) {
        Ok(d) => d,
        Err(e) => {
            println!("  打开失败：{}", map_open_error(&e));
            return Ok(());
        }
    };

    // 清掉上一轮残留应答，免得后面把旧包当结果。
    let mut buf = [0u8; 64];
    for _ in 0..8 {
        match dev.read_timeout(&mut buf, 20) {
            Ok(n) if n > 0 => continue,
            _ => break,
        }
    }

    let center = ABS_MAX / 2;
    let steps: [(&str, [u8; PACKET_LEN]); 6] = [
        ("键盘 A 按下", keyboard_packet(0, &[0x04])),
        ("键盘 A 释放", keyboard_packet(0, &[])),
        ("绝对鼠标 → 画面中心", abs_mouse_packet(0, center, center, 0)),
        ("绝对鼠标 → 右下 1/4", abs_mouse_packet(0, 0x6000, 0x6000, 0)),
        ("相对鼠标 +20,0", rel_mouse_packet(0, 20, 0, 0)),
        ("滚轮下滚 1 格", rel_mouse_packet(0, 0, 0, -1)),
    ];
    let mut ok = 0;
    for (name, packet) in steps {
        match write_packet(&dev, &packet) {
            Ok(()) => {
                ok += 1;
                println!("  ✓ {name}：写入 {OUT_BUF_LEN} 字节（report ID + 10 字节报文）");
            }
            Err(e) => println!("  ✗ {name}：{e:#}"),
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    println!("  成功 {ok}/{} 步", steps.len());

    write_packet(&dev, &read_status_packet())?;
    match dev.read_timeout(&mut buf, 400) {
        Ok(n) if n > 0 => match parse_status(&buf[..n]) {
            Some(st) => println!(
                "  发完读状态：键盘活动={} 鼠标活动={} USB1={} USB2={}",
                st.kbd_active(),
                st.mouse_active(),
                st.usb1_ok(),
                st.usb2_ok()
            ),
            None => println!("  状态应答：{}", hex(&buf[..n])),
        },
        _ => println!("  发完读状态：无应答"),
    }
    println!("  提示：键盘活动 / 鼠标活动 只有在被控端真的枚举到这对 HID 设备时才会亮。");
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}


/// 一个入口（GUI / `--web` / `--mcp`）到 KVM 卡的连接。
///
/// 有核心服务在跑就走总线（`Bus`），否则退回单机（`Local`，自己开 USB 线程）。
/// 这样「GUI 开着就不能开网页」的独占冲突就没有了。
pub enum Service {
    Local(UsbService),
    Bus(Arc<crate::bus::BusClient>),
}

impl Service {
    /// 优先连核心服务；没有就把核心服务拉起来；都失败才自己持卡。
    ///
    /// 设 `KOU_NO_CORE=1` 可强制单机模式（老行为）。
    pub fn open(shared: Arc<Shared>, notify: crate::video::Notify) -> Result<Self> {
        if std::env::var("KOU_NO_CORE").is_err() {
            if let Some(client) =
                crate::bus::BusClient::connect(Arc::clone(&shared), notify.clone())?
            {
                return Ok(Service::Bus(Arc::new(client)));
            }
            if crate::bus::spawn_core().is_ok() {
                for _ in 0..40 {
                    std::thread::sleep(Duration::from_millis(80));
                    if let Some(client) =
                        crate::bus::BusClient::connect(Arc::clone(&shared), notify.clone())?
                    {
                        return Ok(Service::Bus(Arc::new(client)));
                    }
                }
            }
        }
        Ok(Service::Local(UsbService::start(shared)?))
    }

    /// 被控机 agent 指令（只有走核心服务时才有意义）。
    pub fn agent_cmd(&self, action: &str, text: Option<&str>, auto: Option<bool>) -> bool {
        match self {
            Service::Bus(b) => {
                b.agent_cmd(action, text, auto);
                true
            }
            Service::Local(_) => false,
        }
    }

    /// 被控机能力（信息 / 阻止输入 / 聊天 / 终端 / 文件）透传给核心服务。
    pub fn agent_more(&self, v: serde_json::Value) -> bool {
        match self {
            Service::Bus(b) => {
                b.agent_more(v);
                true
            }
            Service::Local(_) => false,
        }
    }

    pub fn is_bus(&self) -> bool {
        matches!(self, Service::Bus(_))
    }

    pub fn bus(&self) -> Option<&Arc<crate::bus::BusClient>> {
        match self {
            Service::Bus(b) => Some(b),
            _ => None,
        }
    }

    pub fn packet_tx(&self) -> PacketTx {
        match self {
            Service::Local(s) => s.packet_tx(),
            Service::Bus(b) => PacketTx::bus(Arc::clone(b)),
        }
    }

    pub fn send(&self, packet: [u8; PACKET_LEN]) -> bool {
        match self {
            Service::Local(s) => s.send(packet),
            Service::Bus(b) => b.send_packet(packet, false),
        }
    }

    pub fn send_urgent(&self, packet: [u8; PACKET_LEN]) {
        match self {
            Service::Local(s) => s.send_urgent(packet),
            Service::Bus(b) => {
                b.send_packet(packet, true);
            }
        }
    }

    pub fn query_switch(&self) {
        match self {
            Service::Local(s) => s.query_switch(),
            Service::Bus(b) => b.query_switch(),
        }
    }

    pub fn refresh_devices(&self) {
        match self {
            Service::Local(s) => s.refresh_devices(),
            // 总线模式下设备表由核心服务维护，随状态一起下发；
            // 客户端再发 refresh 会和「状态更新→UI 再刷新」形成死循环。
            Service::Bus(_) => {}
        }
    }

    pub fn set_connect(&self, on: bool) {
        match self {
            Service::Local(s) => s.set_connect(on),
            Service::Bus(b) => b.set_connect(on),
        }
    }

    /// 让核心服务按配置重启网页监听（GUI 里拨开关时调）。
    pub fn web_restart(&self) -> bool {
        match self {
            Service::Local(_) => false,
            Service::Bus(b) => b.web_action("restart"),
        }
    }

    /// 让核心服务开始/停止录制（`start` / `stop`）。
    pub fn record(&self, action: &str) -> bool {
        match self {
            Service::Local(_) => false,
            Service::Bus(b) => b.record_action(action),
        }
    }

    /// 换采集设备：`None` = 自动（优先采集卡）。总线模式返回 true。
    pub fn set_video_device(&self, name: Option<&str>) -> bool {
        match self {
            Service::Local(_) => false,
            Service::Bus(b) => b.set_video_device(name),
        }
    }

    /// 换采集分辨率：总线模式交给核心服务重开采集卡，单机模式返回 false。
    pub fn set_video_res(&self, res: &str) -> bool {
        match self {
            Service::Local(_) => false,
            Service::Bus(b) => b.set_video_res(res),
        }
    }

    pub fn web_stop(&self) -> bool {
        match self {
            Service::Local(_) => false,
            Service::Bus(b) => b.web_action("stop"),
        }
    }

    pub fn shutdown(&self) {
        match self {
            Service::Local(s) => s.shutdown(),
            //核心服务不归客户端管：断开自己这条连接就好
            Service::Bus(b) => b.stop(),
        }
    }
}
