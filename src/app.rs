//! 应用状态与界面（egui）。
//!
//! 布局沿用 Web 版的信息结构，但按桌面习惯重排：
//!   顶部工具条：连接状态 / MCU 状态 / LED / 摄像头 / 全屏
//!   右侧栏：输入开关、鼠标模式、特殊键、剪贴板、RGB、USB 切换
//!   中央：视频画面（信箱式缩放），鼠标坐标直接映射到被控机
//!   底部：调试日志
//!
//! 输入规则和 Web 版一致：
//!   * 键盘只在「键盘开启 + 窗口有焦点 + 没在输入框里打字」时透传；
//!   * 鼠标绝对模式只在指针位于画面内时发送，按画面矩形归一化到 0..0x7FFF；
//!   * 鼠标相对模式锁定指针、隐藏光标，用原始位移（±127 分片）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, RichText};
use winit::keyboard::KeyCode;
use winit::window::Window;

use crate::audio::AudioLink;
use crate::config::{self, Config};
use crate::i18n::t;
use crate::input::{self, KeyboardState, MouseState};
use crate::keymap::{char_usage, hid_usage, modifier_bit};
use crate::protocol::*;
use crate::shot;
use crate::usb::{DeviceEntry, Service, Shared};
use crate::video::{self, CameraEntry, VideoLink, VideoSource};

/// 「粘贴板」一次发送任务：进度、跳过数、停止开关。
///
/// 为什么不用一条线程跑到底：参考软件的粘贴板只能硬等（有进度条但停止要等
/// 下一轮循环），这里把停止做成原子开关，线程每敲一个字看一次，点「停止」
/// 上半秒内就停。
#[derive(Default)]
pub struct PasteJob {
    pub total: std::sync::atomic::AtomicUsize,
    pub done: std::sync::atomic::AtomicUsize,
    pub skipped: std::sync::atomic::AtomicUsize,
    pub running: std::sync::atomic::AtomicBool,
    pub stop: std::sync::atomic::AtomicBool,
}

impl PasteJob {
    fn frac(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            0.0
        } else {
            (self.done.load(Ordering::Relaxed) as f32 / total as f32).min(1.0)
        }
    }
}

/// 全屏浮层要让开 macOS 菜单栏的高度。
///
/// 菜单栏在鼠标到达屏幕顶端时滑下来（标准 24、带刘海机型约 37），
/// 正好盖在贴顶的浮层上；留出这段空间，浮层永远是完整的。
const MENU_BAR_INSET: f32 = 40.0;

/// 最近一次"有下拉菜单正在画"的时间戳（毫秒）。
///
/// `Context::any_popup_open()` 依赖当前 pass 的 layer 状态，在帧开头
/// （我们要决定顶栏画不画的时候）还没被菜单填上，返回 false；
/// 结果就是鼠标一离开顶部，顶栏以为没菜单而收起，菜单跟着被销毁。
/// 所以自己记一个时间戳：只要菜单还在画就刷新，顶栏据此判断"菜单还开着"。
static MENU_ALIVE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn mark_menu_alive() {
    MENU_ALIVE_MS.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
}

fn menu_alive_recent() -> bool {
    let t = MENU_ALIVE_MS.load(std::sync::atomic::Ordering::Relaxed);
    t != 0 && now_ms().saturating_sub(t) < 200
}

/// 鼠标离开下拉菜单就关掉（egui 默认只在点别处时关，鼠标滑走会一直挂着）。
///
/// 判两块矩形：菜单本身，以及屏幕顶部顶栏所在的那一条。
/// 顶部条带算"还在"是因为从按钮滑到菜单、或者菜单两边晃一下时不该判成离开；
/// 一旦移到画面里就立刻关。
fn close_menu_on_leave(ui: &egui::Ui) {
    // 这一帧菜单确实在画 —— 给顶栏一个"别收"的信号
    mark_menu_alive();
    let ctx = ui.ctx();
    let Some(p) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let menu = ui.min_rect().expand(8.0);
    // 菜单布局还没完成（矩形还没撑开）时不能拿来判，否则刚打开就被自己关掉
    if menu.width() < 40.0 || menu.height() < 20.0 {
        return;
    }
    let content = ctx.content_rect();
    let strip = egui::Rect::from_min_max(
        content.left_top(),
        egui::pos2(content.right(), content.top() + 130.0),
    );
    if !menu.contains(p) && !strip.contains(p) {
        ui.close();
    }
}

// ── 配色 ─────────────────────────────────────────────────────────────
// 深浅两套，运行时按主题切换（原来是一组写死的 const，只能用深色）。
#[derive(Clone, Copy)]
pub struct Pal {
    pub accent: Color32,
    pub warn: Color32,
    pub bad: Color32,
    pub dim: Color32,
    pub bg: Color32,
    pub panel: Color32,
    pub card: Color32,
    pub card_hi: Color32,
    pub line: Color32,
    pub text: Color32,
    /// 输入框、代码块这类"最深/最亮"的底
    pub extreme: Color32,
    /// 视频画布底色：两种主题下都保持深色，画面才有画框感
    pub video: Color32,
}

const DARK_PAL: Pal = Pal {
    accent: Color32::from_rgb(0x4C, 0xC2, 0xA0),
    warn: Color32::from_rgb(0xE6, 0xA2, 0x3C),
    bad: Color32::from_rgb(0xE0, 0x5A, 0x5A),
    dim: Color32::from_rgb(0x8A, 0x90, 0x99),
    bg: Color32::from_rgb(0x10, 0x12, 0x16),
    panel: Color32::from_rgb(0x17, 0x1a, 0x1f),
    card: Color32::from_rgb(0x1e, 0x22, 0x28),
    card_hi: Color32::from_rgb(0x27, 0x2c, 0x34),
    line: Color32::from_rgb(0x2b, 0x31, 0x3a),
    text: Color32::from_rgb(0xdd, 0xe3, 0xea),
    extreme: Color32::from_rgb(0x0c, 0x0e, 0x11),
    video: Color32::from_rgb(0x12, 0x13, 0x16),
};

const LIGHT_PAL: Pal = Pal {
    accent: Color32::from_rgb(0x0E, 0x7C, 0x62),
    warn: Color32::from_rgb(0xA8, 0x66, 0x0B),
    bad: Color32::from_rgb(0xC0, 0x33, 0x33),
    dim: Color32::from_rgb(0x69, 0x72, 0x7E),
    bg: Color32::from_rgb(0xF2, 0xF4, 0xF7),
    panel: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    card: Color32::from_rgb(0xF7, 0xF9, 0xFB),
    card_hi: Color32::from_rgb(0xEA, 0xEF, 0xF4),
    line: Color32::from_rgb(0xDC, 0xE2, 0xE8),
    text: Color32::from_rgb(0x1D, 0x23, 0x2B),
    extreme: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    video: Color32::from_rgb(0x12, 0x13, 0x16),
};

static IS_DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// 当前主题的一套颜色。绘制代码里所有颜色都从这里取，别再写死。
#[inline]
pub fn pal() -> Pal {
    if IS_DARK.load(std::sync::atomic::Ordering::Relaxed) {
        DARK_PAL
    } else {
        LIGHT_PAL
    }
}

#[inline]
pub fn is_dark() -> bool {
    IS_DARK.load(std::sync::atomic::Ordering::Relaxed)
}

/// 按深/浅生成一套 egui 样式。两套都装进 Context，egui 自己按当前主题挑。
fn build_style(dark: bool) -> egui::Style {
    let p = if dark { DARK_PAL } else { LIGHT_PAL };
    let mut style = if dark {
        (*egui::Context::default().style_of(egui::Theme::Dark)).clone()
    } else {
        (*egui::Context::default().style_of(egui::Theme::Light)).clone()
    };
    style.visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    let v = &mut style.visuals;
    v.panel_fill = p.bg;
    v.window_fill = p.panel;
    v.extreme_bg_color = p.extreme;
    v.faint_bg_color = p.card;
    v.override_text_color = Some(p.text);
    v.widgets.noninteractive.bg_fill = p.panel;
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.line);
    v.widgets.inactive.bg_fill = p.card;
    v.widgets.inactive.weak_bg_fill = p.card;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.line);
    v.widgets.hovered.bg_fill = p.card_hi;
    v.widgets.hovered.weak_bg_fill = p.card_hi;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent.gamma_multiply(0.6));
    v.widgets.active.bg_fill = p.accent.gamma_multiply(if dark { 0.35 } else { 0.22 });
    v.widgets.active.weak_bg_fill = p.accent.gamma_multiply(if dark { 0.35 } else { 0.22 });
    v.widgets.active.bg_stroke = egui::Stroke::new(1.0, p.accent);
    let r = egui::CornerRadius::same(7);
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.corner_radius = r;
    v.widgets.open.corner_radius = r;
    v.widgets.noninteractive.corner_radius = r;
    v.selection.bg_fill = p.accent.gamma_multiply(if dark { 0.32 } else { 0.20 });
    v.selection.stroke = egui::Stroke::new(1.0, p.accent);
    v.window_corner_radius = egui::CornerRadius::same(12);
    v.window_stroke = egui::Stroke::new(1.0, p.line);
    v.menu_corner_radius = egui::CornerRadius::same(8);
    style.spacing.item_spacing = egui::vec2(8.0, 7.0);
    style.spacing.button_padding = egui::vec2(10.0, 4.0);
    style.spacing.interact_size.y = 26.0;
    style.spacing.slider_width = 130.0;
    style
}

/// 启动时装两套样式；之后由 `sync_theme` 每帧把配置里的偏好喂给 egui。
pub fn apply_theme(ctx: &egui::Context) {
    ctx.set_style_of(egui::Theme::Dark, build_style(true));
    ctx.set_style_of(egui::Theme::Light, build_style(false));
    let dark = matches!(ctx.theme(), egui::Theme::Dark);
    IS_DARK.store(dark, std::sync::atomic::Ordering::Relaxed);
}

/// 每帧调用：把 "auto"/"dark"/"light" 变成 egui 的主题偏好。
/// `auto` 时 egui 用 winit 报上来的系统主题，系统切换深浅色会实时跟上。
pub fn sync_theme(ctx: &egui::Context, pref: &str) {
    let want = match pref {
        "dark" => egui::ThemePreference::Dark,
        "light" => egui::ThemePreference::Light,
        _ => egui::ThemePreference::System,
    };
    if ctx.options(|o| o.theme_preference) != want {
        ctx.options_mut(|o| o.theme_preference = want);
        // 切主题要立刻重画一帧，否则自绘颜色（pal()）会晚一帧才跟上
        ctx.request_repaint();
    }
    let dark = matches!(ctx.theme(), egui::Theme::Dark);
    IS_DARK.store(dark, std::sync::atomic::Ordering::Relaxed);
}

/// 鼠标绝对模式最小发送间隔（约 125Hz）。
const MOUSE_SEND_INTERVAL: Duration = Duration::from_millis(8);

/// 回报率（Hz）→ 最小发送间隔。60Hz=16.6ms、125Hz=8ms、1000Hz=1ms。
fn mouse_interval_for(hz: u32) -> Duration {
    Duration::from_micros(1_000_000 / hz.clamp(30, 1000).max(1) as u64)
}
/// 自动重连间隔。
const RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);

pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// 要改哪个保存目录。
#[derive(Clone, Copy)]
enum WhichDir {
    Shot,
    Record,
}

/// 一次鼠标点击的视觉反馈（画面上扩散的涟漪）。
struct ClickFx {
    /// 位置不确定时先留空，等下一帧拿到真实指针位置再补。
    pos: Option<egui::Pos2>,
    at: Instant,
    /// 0=左键 1=右键 2=其它
    button: u8,
}

pub struct App {
    ctx: egui::Context,
    notify: Notify,

    // —— 连接 ——
    pub shared: Arc<Shared>,
    service: Option<Service>,
    pub devices: Vec<DeviceEntry>,
    pub auto_connect: bool,
    /// 启动时刻（自动开播用）。
    started: Instant,
    /// 还等着自动开播（用户手动停止后就不再自动开）。
    auto_video_pending: bool,
    next_reconnect: Option<Instant>,

    // —— 视频 ——
    video: Option<VideoSource>,
    /// 最近一次指针位置：滚轮要不要发给被控机，要看它落在哪个区域。
    pointer_pos: Option<egui::Pos2>,
    pub cameras: Vec<CameraEntry>,
    cam_sel: usize,
    texture: Option<egui::TextureHandle>,
    last_frame_seq: u64,
    /// 暂停画面：把当前帧冻在贴图上，不再往里灌新帧。
    paused: bool,
    /// 最近几次点击（画涟漪，最多留 8 个）。
    clicks: Vec<ClickFx>,
    stretch: bool,
    video_rect: Option<egui::Rect>,
    /// 调试/自动化：到点后自动适配一次窗口（KOU_FIT=1）。
    fit_at: Option<Instant>,
    /// 全局热键开关的落地实现（由 main 注入，因为要拿 EventLoopProxy）。
    #[allow(clippy::type_complexity)]
    pub hotkey_toggle: Option<Box<dyn Fn(bool) -> Result<(), String>>>,
    /// 全局热键已开但系统没授权时，侧栏提示用。
    pub hotkey_trusted: bool,

    // —— 输入 ——
    kbd: KeyboardState,
    mouse: MouseState,
    pub kbd_enabled: bool,
    pub mouse_enabled: bool,
    /// 单次按键保持时长（毫秒），从配置里来，侧栏可调。
    pub key_hold_ms: u32,
    pub rel_mode: bool,
    rel_accum: (f32, f32),
    wheel_accum: i32,
    last_abs_send: Instant,
    last_rel_flush: Instant,
    /// 鼠标报文最小间隔（由 `config.mouse_hz` 换算，改档位立刻生效）。
    mouse_interval: Duration,
    held_mods: u8,
    /// 每个按下的键何时按下，用于保证最小保持时长。
    key_down_at: std::collections::HashMap<KeyCode, Instant>,

    // —— 记录 ——
    pub config: Config,
    audio: Option<AudioLink>,
    next_audio_try: Option<Instant>,
    /// 上次看到的录制状态（用来捕捉"录制结束"做提示）
    last_rec_state: String,

    // —— 界面 ——
    clipboard: String,
    /// 上一次「从被控机取回」拿到的文本：用来判断中转槽到底有没有更新过。
    last_pull: Option<String>,
    /// 切过 U 盘口之后，等固件动作完再回读一次状态。
    switch_after: Option<Instant>,
    /// 指示灯手写颜色（WS2812B）；固件自动模式下会被状态色覆盖。
    led_rgb: [u8; 3],
    /// 上手提示卡片是否还开着（启动时按 config.show_tips 决定）。
    tip_open: bool,
    /// 粘贴板面板：是否显示 / 编辑区文本 / 当前任务。
    show_paste: bool,
    paste_text: String,
    paste_job: Option<Arc<PasteJob>>,
    /// 快捷键库编辑器：名称 / 组合键表达式草稿。
    sc_name: String,
    sc_combo: String,
    // —— 被控机能力面板（B 档） ——
    show_chat: bool,
    show_term: bool,
    show_files: bool,
    chat_input: String,
    shell_input: String,
    file_local: String,
    file_remote: String,
    // —— 文件浏览器（参考 RustDesk：点目录进去，不手打绝对路径） ——
    /// 被控机当前目录
    fs_path: String,
    /// 路径输入框里的文本（回车/转到 才跳）
    fs_path_edit: String,
    /// 当前目录列表
    fs_list: Option<crate::agent::DirListing>,
    /// 已经渲染过的回包 id（防止旧回包倒灌）
    fs_loaded_id: u64,
    /// 列表里选中的条目名
    fs_sel: Option<String>,
    /// 列目录错误
    fs_err: Option<String>,
    /// 本机待发送的文件（可多选 / 整目录）
    fs_local: Vec<std::path::PathBuf>,
    /// 是否已经自动请求过一次目录（开面板即有内容）
    fs_asked: bool,
    /// 新建文件夹输入框
    fs_newdir: String,
    /// 本机浏览器：当前目录 / 内容 / 选中
    fs_local_path: String,
    fs_local_entries: Vec<(String, bool, u64)>,
    fs_local_sel: Option<String>,
    /// 待发清单（多选 / 整目录 / 拖拽进来的）
    fs_pending: Vec<std::path::PathBuf>,
    /// 传输任务（发出去的文件）
    fs_jobs: Vec<FsJob>,
    fs_job_tx: std::sync::mpsc::Sender<JobMsg>,
    fs_job_rx: std::sync::mpsc::Receiver<JobMsg>,
    fs_job_seq: u64,
    /// 远端同名覆盖确认：(冲突文件名, 待发文件)
    fs_confirm: Option<(Vec<String>, Vec<std::path::PathBuf>)>,
    /// 正在改名的远端条目：(原名, 输入框)
    fs_rename: Option<(String, String)>,
    /// 等发送的队列：(本机路径, 目标全路径)
    fs_queue: Vec<(String, String)>,
    /// 正在探测续传点的任务 id
    fs_probing: Option<u64>,
    /// 已经处理过的探针结果 id（避免同一结果重复消费）
    fs_probe_seen: u64,
    /// 正在等校验回包的任务 id（发送完成后再问一次被控机）
    fs_verifying: Option<u64>,
    /// `--send <文件>` 启动时丢进待发清单的文件（命令行直发，也方便自动化测试）
    fs_autosend: Vec<std::path::PathBuf>,
    /// 两栏的搜索框（按名字过滤当前目录）
    fs_local_filter: String,
    fs_remote_filter: String,
    show_log: bool,
    fullscreen: bool,
    /// 沉浸模式：全屏 + 一个栏都不画，鼠标贴屏幕顶部也不浮出顶栏
    immersive: bool,
    /// 全屏浮层顶栏当前是否显示（只在状态变化时写日志，不做别的用途）。
    fs_bar_shown: bool,
    /// 鼠标刚离开顶部时，顶栏再撑到这一刻才收（给"移到下拉菜单上"留时间）
    fs_bar_hide_at: Option<std::time::Instant>,
    /// 刚进沉浸模式的时刻：用来在画面底部浮一条"怎么退出"的提示
    immersive_hint_at: Option<std::time::Instant>,
    /// 上一帧浮层顶栏占的屏幕矩形：鼠标还在这一块里就不收（比算 y 阈值靠谱）
    fs_bar_rect: Option<egui::Rect>,
    toast: Option<(String, Instant)>,
    /// 侧栏里真正吃键盘的控件（多行输入框 / 可键入的数字框）当前有焦点。
    text_focus: bool,
    pasting: Arc<AtomicBool>,
    pub should_quit: bool,
    devices_version: u64,
    was_connected: bool,
    /// 网页服务自检结果：(地址, 网卡, 结果)。空 = 还没测过。
    net_probe: Arc<Mutex<Vec<(String, String, crate::netinfo::Probe)>>>,
    net_probing: Arc<AtomicBool>,

    // —— 危险动作 / 按键序列 ——
    /// 等用户点「确认」的破坏性动作。
    pub pending_confirm: Option<Confirm>,
    /// 正在按计划逐步发送的键序列（远端重启用）：(修饰键, HID usage)。
    seq_plan: Vec<(u8, u8)>,
    /// 序列当前步。
    seq_i: usize,
    /// 下一步的发送时刻。
    seq_at: Option<Instant>,
}

/// 需要二次确认的破坏性动作。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    /// 重启被控机
    Restart,
    /// 关机被控机
    Shutdown,
}

impl App {
    pub fn new(ctx: egui::Context, shared: Arc<Shared>, notify: Notify) -> Self {
        // `kou --files`：启动就打开文件传输面板（调试/常用入口都方便）
        let start_files = std::env::args().any(|a| a == "--files");
        // `kou --paste`：启动就打开粘贴板（调试与常用入口）
        let start_paste = std::env::args().any(|a| a == "--paste");
        let (fs_job_tx, fs_job_rx) = std::sync::mpsc::channel::<JobMsg>();
        // USB 服务线程必须在 UI 线程之外常驻（见 usb.rs 里 UsbService 的说明）
        let config = Config::load();
        let tips_on = config.show_tips;
        crate::i18n::set_lang(&config.lang);
        let service = match Service::open(Arc::clone(&shared), Arc::clone(&notify)) {
            Ok(s) => {
                if s.is_bus() {
                    shared.log("已连上本机核心服务（键鼠与画面走总线）");
                }
                Some(s)
            }
            Err(e) => {
                shared.log(format!("启动 USB 服务失败：{e:#}"));
                None
            }
        };
        Self {
            ctx,
            notify,
            shared,
            service,
            devices: Vec::new(),
            auto_connect: true,
            started: Instant::now(),
            auto_video_pending: true,
            next_reconnect: None,
            video: None,
            pointer_pos: None,
            cameras: Vec::new(),
            cam_sel: 0,
            texture: None,
            last_frame_seq: 0,
            paused: false,
            clicks: Vec::new(),
            stretch: false,
            video_rect: None,
            fit_at: None,
            hotkey_toggle: None,
            hotkey_trusted: false,
            kbd: KeyboardState::new(),
            mouse: MouseState::new(),
            kbd_enabled: true,
            mouse_enabled: true,
            key_hold_ms: config.key_hold_ms,
            rel_mode: false,
            rel_accum: (0.0, 0.0),
            wheel_accum: 0,
            last_abs_send: Instant::now() - MOUSE_SEND_INTERVAL,
            last_rel_flush: Instant::now(),
            mouse_interval: mouse_interval_for(config.mouse_hz),
            held_mods: 0,
            key_down_at: std::collections::HashMap::new(),
            config,
            audio: None,
            next_audio_try: None,
            last_rec_state: String::new(),
            clipboard: String::new(),
            last_pull: None,
            switch_after: None,
            led_rgb: [24, 96, 200],
            tip_open: tips_on,
            show_paste: start_paste,
            // 用 --paste 直接打开面板时顺手带上系统剪贴板里的内容
            paste_text: if start_paste {
                Self::system_clipboard_read().unwrap_or_default()
            } else {
                String::new()
            },
            paste_job: None,
            sc_name: String::new(),
            sc_combo: String::new(),
            show_chat: false,
            show_term: false,
            show_files: start_files,
            chat_input: String::new(),
            shell_input: String::new(),
            file_local: String::new(),
            file_remote: String::new(),
            fs_path: String::new(),
            fs_path_edit: String::new(),
            fs_list: None,
            fs_loaded_id: 0,
            fs_sel: None,
            fs_err: None,
            fs_local: Vec::new(),
            fs_asked: false,
            fs_newdir: String::new(),
            fs_local_path: String::new(),
            fs_local_entries: Vec::new(),
            fs_local_sel: None,
            fs_pending: Vec::new(),
            fs_jobs: Vec::new(),
            fs_job_tx: fs_job_tx.clone(),
            fs_job_rx,
            fs_job_seq: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1),
            fs_confirm: None,
            fs_rename: None,
            fs_queue: Vec::new(),
            fs_probing: None,
            fs_probe_seen: 0,
            fs_verifying: None,
            fs_local_filter: String::new(),
            fs_remote_filter: String::new(),
            fs_autosend: std::env::args()
                .collect::<Vec<String>>()
                .windows(2)
                .filter(|w| w[0] == "--send")
                .map(|w| std::path::PathBuf::from(&w[1]))
                .collect(),
            show_log: false,
            fullscreen: false,
            immersive: false,
            fs_bar_shown: false,
            fs_bar_hide_at: None,
            immersive_hint_at: None,
            fs_bar_rect: None,
            toast: None,
            text_focus: false,
            pasting: Arc::new(AtomicBool::new(false)),
            should_quit: false,
            devices_version: u64::MAX,
            was_connected: false,
            net_probe: Arc::new(Mutex::new(Vec::new())),
            net_probing: Arc::new(AtomicBool::new(false)),
            pending_confirm: None,
            seq_plan: Vec::new(),
            seq_i: 0,
            seq_at: None,
        }
    }

    // ================= 连接管理 =================

    /// 请求重新枚举设备（真正干活的是 USB 线程，结果通过 `Shared` 回灌）。
    pub fn refresh_devices(&mut self) {
        if let Some(service) = &self.service {
            service.refresh_devices();
        }
        self.devices = self.shared.devices();
    }

    /// 从 USB 线程同步「发现了哪些卡」。
    fn sync_devices(&mut self) {
        let version = self.shared.devices_version.load(Ordering::Relaxed);
        if version != self.devices_version {
            self.devices_version = version;
            self.devices = self.shared.devices();
            if !self.devices.is_empty() {
                let first = self.devices[0].label();
                self.shared.log(format!("发现 {} 个 KVM 设备：{first}", self.devices.len()));
            }
        }
    }

    pub fn connected(&self) -> bool {
        self.shared.is_connected()
    }

    pub fn connect(&mut self) {
        let Some(service) = &self.service else {
            self.toast("USB 服务未启动", pal().bad);
            return;
        };
        if self.connected() {
            return;
        }
        service.set_connect(true);
        self.shared.clear_error();
        self.toast("正在连接…", pal().accent);
        self.next_reconnect = None;
    }

    pub fn disconnect(&mut self) {
        if self.config.auto_lock && self.connected() {
            self.lock_remote_silent();
            std::thread::sleep(Duration::from_millis(150));
        }
        self.release_all_input();
        if let Some(service) = &self.service {
            service.set_connect(false);
        }
        self.exit_relative();
        self.next_reconnect = None;
    }

    fn release_all_input(&mut self) {
        let mut kb = std::mem::take(&mut self.kbd);
        kb.release_all();
        if let Some(service) = &self.service {
            service.send_urgent(kb.packet());
        }
        self.kbd = KeyboardState::new();
        self.mouse.release_all();
        self.held_mods = 0;
        self.key_down_at.clear();
    }

    pub fn reset_mcu(&mut self) {
        if let Some(service) = &self.service {
            service.send_urgent(reset_packet());
            service.set_connect(false);
            self.shared.log("已发送 MCU 复位命令");
        }
        self.toast("MCU 正在重启，稍候会自动重连", pal().warn);
        self.next_reconnect = Some(Instant::now() + Duration::from_millis(2500));
    }

    /// 鼠标回报率（Hz）换档：写配置 + 立刻生效。
    ///
    /// 参考软件把 report_frequency 放在配置里；这里多给一个即时生效，
    /// 用户换档后甩一下鼠标就能感觉出来，不用重启。
    pub fn set_mouse_hz(&mut self, hz: u32) {
        self.config.mouse_hz = hz;
        self.mouse_interval = mouse_interval_for(hz);
        self.save_config();
        self.toast(format!("鼠标回报率 {hz} Hz"), pal().accent);
    }

    /// 窗口置顶开关（macOS 原生菜单和 egui 菜单都走这里）。
    pub fn toggle_always_on_top(&mut self, window: &Window) {
        self.config.always_on_top = !self.config.always_on_top;
        self.apply_window_prefs(window);
        self.save_config();
        let on = self.config.always_on_top;
        self.toast(
            if on {
                "窗口已置顶：切到别的应用也压在上面"
            } else {
                "已取消置顶"
            },
            pal().accent,
        );
    }

    /// 把窗口相关的持久偏好套到真实窗口上（启动 + 菜单切换共用）。
    pub fn apply_window_prefs(&self, window: &Window) {
        window.set_window_level(if self.config.always_on_top {
            winit::window::WindowLevel::AlwaysOnTop
        } else {
            winit::window::WindowLevel::Normal
        });
    }

    /// 窗口收成「刚好装下画面」：画面 1:1 + 顶栏 + 状态条 + 侧栏。
    /// 参考软件的 resize window to video。做成菜单项而不是自动，是因为
    /// 有人喜欢留空白方便拖窗口，强制贴合反而烦。
    pub fn fit_window_to_video(&mut self, window: &Window) {
        let dims = self
            .video
            .as_ref()
            .and_then(|v| {
                v.shared()
                    .latest
                    .lock()
                    .ok()
                    .and_then(|l| l.as_ref().map(|f| (f.width as f64, f.height as f64)))
            })
            .or_else(|| {
                self.texture
                    .as_ref()
                    .map(|t| (t.resolution()[0] as f64, t.resolution()[1] as f64))
            });
        let Some((vw, vh)) = dims else {
            self.toast("还没开播：先有画面再适配窗口", pal().warn);
            return;
        };
        // 全屏 / 沉浸下没有"窗口大小"这回事，先回普通窗口态
        if self.immersive || self.fullscreen || window.fullscreen().is_some() {
            self.to_window(window);
        }
        let ppp = self.ctx.pixels_per_point().max(0.5) as f64;
        let bar = 42.0; // 顶栏
        let status = 26.0; // 状态条
        let side = if self.config.show_side { 288.0 } else { 0.0 };
        let mut w = vw / ppp + side;
        let mut h = vh / ppp + bar + status;
        // 别超出当前屏幕可用区（外接屏分辨率低的时候尤其要收）
        if let Some(mon) = window.current_monitor() {
            let size = mon.size();
            let sf = mon.scale_factor().max(0.5);
            let max_w = size.width as f64 / sf - 40.0;
            let max_h = size.height as f64 / sf - 80.0;
            let sc = (max_w / w).min(max_h / h).min(1.0);
            w *= sc;
            h *= sc;
        }
        let _ = window.request_inner_size(winit::dpi::LogicalSize::new(w, h));
        self.toast(format!("窗口已适配画面 {}×{}", vw as u32, vh as u32), pal().accent);
    }

    /// 调试/自动化：等第一帧到了自动适配一次窗口（KOU_FIT=1 时启动调用）。
    pub fn fit_when_ready(&mut self) {
        self.fit_at = Some(Instant::now() + Duration::from_secs(3));
    }

    /// 打开 / 关闭全局热键。没授权时给出可操作的提示，不静默失败。
    pub fn set_global_hotkeys(&mut self, on: bool) {
        if self.hotkey_toggle.is_none() {
            self.toast("全局热键在当前平台不可用", pal().warn);
            return;
        }
        // 借用要在调用结束前就放开，后面还要改 self（toast / 配置）
        let result = (self.hotkey_toggle.as_ref().unwrap())(on);
        match result {
            Ok(()) => {
                self.config.global_hotkeys = on;
                self.save_config();
                let msg = if on {
                    "全局热键已开：KOU 不在前台时 ⌘⇧V / ⌘⇧P / ⌘⇧F 也生效"
                } else {
                    "全局热键已关"
                };
                self.toast(msg, pal().accent);
            }
            Err(e) => {
                self.config.global_hotkeys = false;
                self.save_config();
                self.toast(format!("开不了全局热键：{e}"), pal().bad);
                self.shared.log(format!(
                    "全局热键安装失败：{e}（系统设置 → 隐私与安全性 → 辅助功能 里给 KOU 打勾后重开）"
                ));
                #[cfg(target_os = "macos")]
                crate::hotkey_global::open_accessibility_settings();
            }
        }
        self.hotkey_trusted = self.hotkey_allowed();
    }

    /// 当前系统是否已经给了辅助功能权限（macOS）。
    fn hotkey_allowed(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            crate::hotkey_global::trusted()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// 一键暂停 / 恢复本机键鼠转发（egui 菜单和 ⌘⇧P 共用）。
    pub fn toggle_input_passthrough(&mut self) {
        let resume = !self.kbd_enabled && !self.mouse_enabled;
        self.kbd_enabled = resume;
        self.mouse_enabled = resume;
        self.release_all_input();
        let msg = if resume {
            "已恢复：本机键鼠重新发给被控机"
        } else {
            "已暂停：本机键鼠不会动被控机（⌘⇧P 恢复）"
        };
        self.toast(msg, pal().accent);
        self.ctx.request_repaint();
    }

    /// 本机键鼠当前是否处于"不转发"状态。
    pub fn input_paused(&self) -> bool {
        !self.kbd_enabled && !self.mouse_enabled
    }

    fn toast(&mut self, msg: impl Into<String>, _color: Color32) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub fn save_config(&mut self) {
        if let Err(e) = self.config.save() {
            self.shared.log(format!("保存配置失败：{e}"));
        }
    }

    // ================= 截图 =================

    /// 截当前画面：落 PNG + 放进剪贴板。
    /// 让核心服务按当前配置重启网页监听（GUI 只发命令，不自己起服务）。
    fn apply_web(&mut self) {
        match &self.service {
            Some(s) if s.is_bus() => {
                s.web_restart();
            }
            _ => {
                self.shared
                    .log("浏览器访问需要核心服务托管（当前是单机模式）");
            }
        }
    }

    pub fn take_shot(&mut self) {
        let Some(link) = &self.video else {
            self.toast("还没有画面，先开播再截", pal().warn);
            return;
        };
        let Some(frame) = link.shared().take() else {
            self.toast("还没收到帧，稍等一下", pal().warn);
            return;
        };
        let dir = self.config.shot_dir.clone();
        match shot::save(&frame, &dir) {
            Ok(s) => {
                shot::to_clipboard(&self.ctx, &frame);
                let name = s
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| s.path.display().to_string());
                self.shared.log(format!(
                    "截图已保存：{}（{}x{}，{:.1} KB）",
                    s.path.display(),
                    s.width,
                    s.height,
                    s.bytes as f64 / 1024.0
                ));
                self.toast(format!("已截图 {name}"), pal().accent);
            }
            Err(e) => {
                self.shared.log(format!("截图失败：{e:#}"));
                self.toast(format!("截图失败：{e}"), pal().bad);
            }
        }
    }

    /// 选目录；不可写就拒掉并保留原目录。
    fn pick_and_set(&mut self, which: WhichDir) {
        let (cur, title) = match which {
            WhichDir::Shot => (self.config.shot_dir.clone(), "选择截图保存目录"),
            WhichDir::Record => (self.config.record_dir.clone(), "选择录像保存目录"),
        };
        let Some(dir) = config::pick_dir(&cur, title) else {
            return;
        };
        match config::ensure_dir(&dir) {
            Ok(()) => {
                match which {
                    WhichDir::Shot => self.config.shot_dir = dir.clone(),
                    WhichDir::Record => self.config.record_dir = dir.clone(),
                }
                self.save_config();
                self.shared.log(format!("目录已改为 {}", dir.display()));
                self.toast("目录已更新", pal().accent);
            }
            Err(e) => {
                self.shared.log(format!("目录不可用：{e}"));
                self.toast("这个目录不可写，已保留原目录", pal().bad);
            }
        }
    }

    // ================= 音频 =================

    fn ensure_audio(&mut self) {
        if !self.config.audio_enabled {
            if self.audio.take().is_some() {
                self.shared.log("音频已关闭");
            }
            return;
        }
        if self.audio.is_some() {
            return;
        }
        if let Some(at) = self.next_audio_try {
            if Instant::now() < at {
                return;
            }
        }
        match AudioLink::start(
            &self.config.audio_device,
            self.config.audio_volume,
            self.config.audio_offset_ms,
        ) {
            Ok(link) => {
                self.shared.log(format!(
                    "音频已启动：{} → {}Hz/{}ch（音画偏移 {}ms）",
                    link.device_name,
                    link.shared.sample_rate(),
                    link.shared.channels(),
                    self.config.audio_offset_ms
                ));
                self.audio = Some(link);
                self.next_audio_try = None;
            }
            Err(e) => {
                self.shared.log(format!("音频未启动：{e:#}"));
                self.toast("没有取到被控机声音，见日志", pal().warn);
                self.next_audio_try = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }

    /// 设置变更后立刻作用到正在跑的音频链路上。
    fn apply_audio_settings(&mut self) {
        let (vol, offset, on) = (
            self.config.audio_volume,
            self.config.audio_offset_ms,
            self.config.audio_enabled,
        );
        if let Some(a) = &self.audio {
            a.shared.set_volume(vol);
            a.shared.set_offset_ms(offset);
            a.shared.set_enabled(on);
        }
    }

    // ================= 录制 =================

    pub fn record_info(&self) -> Option<crate::usb::RecordInfo> {
        self.shared.record_info()
    }

    pub fn record_elapsed_text(&self) -> String {
        let secs = self
            .record_info()
            .map(|r| r.elapsed.max(0.0) as u64)
            .unwrap_or(0);
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }

    pub fn is_recording(&self) -> bool {
        self.record_info()
            .map(|r| r.state == "recording" || r.state == "finalizing")
            .unwrap_or(false)
    }

    pub fn toggle_recording(&mut self) {
        log::info!("录制开关被触发，当前 recording={}", self.is_recording());
        if self.is_recording() {
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    /// 录制由核心服务执行：GUI 只发命令。
    /// 这样关掉窗口录像不断，网页/手机发起的录制也落在同一处。
    pub fn start_recording(&mut self) {
        let Some(service) = &self.service else {
            self.toast("还没连上核心服务", pal().warn);
            return;
        };
        if !service.is_bus() {
            self.toast("录制需要核心服务（当前是单机模式）", pal().warn);
            return;
        }
        if service.record("start") {
            self.toast("开始录制", pal().bad);
        } else {
            self.toast("录制命令没发出去，检查核心服务", pal().bad);
        }
    }

    pub fn stop_recording(&mut self) {
        let Some(service) = &self.service else { return };
        if !service.record("stop") {
            log::info!("停止录制：命令没发出去");
        }
    }

    /// 捕获"录制结束"这一刻：把保存路径告诉用户。
    fn watch_record_state(&mut self) {
        let Some(info) = self.record_info() else { return };
        if self.last_rec_state == "recording" && info.state != "recording" {
            match (&info.error, info.path.is_empty()) {
                (Some(e), _) => self.toast(format!("录制失败：{e}"), pal().bad),
                (None, false) => self.toast(
                    format!("已保存 {}", short(&info.path, 40)),
                    pal().accent,
                ),
                _ => {}
            }
        }
        if let Some(e) = &info.error {
            if info.state == "idle" && self.last_rec_state != "idle" && !e.is_empty() {
                // 启动阶段失败（没画面/磁盘不足）也要说一声
                self.toast(format!("录制未开始：{e}"), pal().bad);
            }
        }
        self.last_rec_state = info.state;
    }

    pub fn audio_level(&self) -> Option<f32> {
        self.audio.as_ref().map(|a| a.shared.level())
    }

    // ================= 视频管理 =================

    pub fn refresh_cameras(&mut self) {
        match video::list_cameras() {
            Ok(list) => {
                self.shared.log(format!("发现 {} 个摄像头", list.len()));
                self.cameras = list;
                // 选中顺序：配置里记住的那台 → 疑似 UVC 采集卡 → 保持原索引
                let want = self.config.camera.clone().unwrap_or_default();
                if let Some(idx) = self
                    .cameras
                    .iter()
                    .position(|c| !want.is_empty() && c.display().contains(&want))
                {
                    self.cam_sel = idx;
                } else if let Some(idx) = self.cameras.iter().position(|c| c.likely_uvc) {
                    self.cam_sel = idx;
                }
                self.cam_sel = self.cam_sel.min(self.cameras.len().saturating_sub(1));
            }
            Err(e) => {
                self.shared.log(format!("{e}"));
                self.cameras.clear();
            }
        }
    }

    /// 把下拉框里选中的采集设备应用下去：写配置 → 让持卡的那一方重开采集。
    ///
    /// 为什么要显式"应用"：换设备意味着先把旧相机完全放掉再重新打开，
    /// 每次点下拉就重开会让画面在这期间闪断，做成按钮更可控。
    fn apply_camera(&mut self, name: Option<String>) {
        let picked = match &name {
            Some(n) if !n.is_empty() => self
                .cameras
                .iter()
                .find(|c| c.display().contains(n) || c.label == *n)
                .map(|c| (c.label.clone(), c.display())),
            _ => None,
        };
        let (label, shown) = match picked {
            Some(x) => (Some(x.0), x.1),
            None => (None, "自动（优先采集卡）".to_string()),
        };
        self.config.camera = label.clone();
        self.save_config();
        // 让下拉框跟着落到实际选中的那台
        if let Some(n) = &label {
            if let Some(idx) = self.cameras.iter().position(|c| c.label == *n) {
                self.cam_sel = idx;
            }
        }
        let is_bus = self.service.as_ref().map(|s| s.is_bus()).unwrap_or(false);
        if is_bus {
            let ok = self
                .service
                .as_ref()
                .map(|s| s.set_video_device(label.as_deref()))
                .unwrap_or(false);
            if ok {
                self.toast(
                    format!("采集设备 → {shown}（核心服务正在重开设备）"),
                    pal().accent,
                );
            } else {
                self.toast("换设备命令没发出去，检查核心服务", pal().warn);
            }
            return;
        }
        // 单机模式：自己重开
        self.start_video();
        self.toast(format!("采集设备 → {shown}"), pal().accent);
    }

    /// 换采集分辨率：写配置 + 让真正持卡的那一方重开采集。
    fn apply_cam_res(&mut self, res: Option<String>) {
        self.config.cam_res = res.clone();
        self.save_config();
        let res_str = res.clone().unwrap_or_else(|| "auto".into());
        let bus = self.service.as_ref().map(|s| s.is_bus()).unwrap_or(false);
        if bus {
            if let Some(svc) = &self.service {
                if svc.set_video_res(&res_str) {
                    self.toast(
                        format!("采集分辨率 → {res_str}（核心服务正在重开采集）"),
                        pal().accent,
                    );
                    return;
                }
            }
            self.toast("换分辨率命令没发出去，检查核心服务", pal().warn);
            return;
        }
        // 单机模式：自己重开采集
        self.start_video();
        self.toast(format!("采集分辨率 → {res_str}"), pal().accent);
    }

    /// 后台探测每个本机地址能不能真的访问到网页服务。
    ///
    /// 为什么放后台：连不通的地址要等 900ms 超时，几条地址串起来会把界面卡住。
    fn run_net_probe(&mut self) {
        if self.net_probing.swap(true, Ordering::Relaxed) {
            return;
        }
        let port = self.config.web_port;
        let token = self.config.web_token.clone();
        let slot = Arc::clone(&self.net_probe);
        let busy = Arc::clone(&self.net_probing);
        let notify = Arc::clone(&self.notify);
        std::thread::Builder::new()
            .name("kvm-netprobe".into())
            .spawn(move || {
                let result = crate::netinfo::probe_all(port, &token);
                if let Ok(mut g) = slot.lock() {
                    *g = result;
                }
                busy.store(false, Ordering::Relaxed);
                notify();
            })
            .ok();
    }

    /// 配置里的采集分辨率（None = 自动）。
    fn cam_want(&self) -> Option<(u32, u32)> {
        self.config
            .cam_res
            .as_deref()
            .and_then(crate::video::parse_size)
    }

    pub fn start_video(&mut self) {
        // 总线模式：画面由核心服务采一次、广播给所有入口，不再自己开摄像头
        if let Some(bus) = self.service.as_ref().and_then(|s| s.bus()).cloned() {
            self.stop_video();
            bus.request_status();
            self.video = Some(VideoSource::Remote(bus.video()));
            self.shared.log("画面来自核心服务（总线），本机不再重复打开采集卡");
            return;
        }
        let Some(entry) = self.cameras.get(self.cam_sel).cloned() else {
            self.shared.log("没有可用的摄像头，请先刷新列表");
            return;
        };
        self.stop_video();
        self.shared.log(format!("开始采集：{}", entry.display()));
        let want = self.cam_want();
        match VideoLink::start(entry, Arc::clone(&self.notify), want) {
            Ok(link) => self.video = Some(VideoSource::Local(link)),
            Err(e) => self.shared.log(format!("启动视频失败：{e}")),
        }
    }

    pub fn stop_video(&mut self) {
        // 用户手动停止：先收掉录制，别再自动开播
        self.stop_recording();
        self.auto_video_pending = false;
        if let Some(mut v) = self.video.take() {
            v.stop();
        }
        self.texture = None;
        self.last_frame_seq = 0;
    }

    fn sync_texture(&mut self) {
        // 暂停：贴图保持当前这帧，新帧直接丢掉（丢掉的帧本来也没人看）
        if self.paused {
            return;
        }
        let Some(link) = &self.video else {
            return;
        };
        let Some(frame) = link.shared().take() else {
            return;
        };
        if frame.seq == self.last_frame_seq {
            return;
        }
        self.last_frame_seq = frame.seq;
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [frame.width, frame.height],
            &frame.rgba,
        );
        match &mut self.texture {
            Some(tex) if tex.resolution() == [frame.width, frame.height] => {
                tex.set(image, egui::TextureOptions::LINEAR);
            }
            _ => {
                self.texture = Some(self.ctx.load_texture(
                    "kvm-video",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
    }

    // ================= 每帧推进 =================

    pub fn tick(&mut self) {
        self.sync_texture();
        self.watch_record_state();

        // 设备列表由 USB 线程维护，这里只同步快照
        self.sync_devices();

        // 音频：配置要求开就保持一条流，失败隔 5 秒重试
        self.ensure_audio();
        self.apply_audio_settings();

        // 断线自动重连
        let now_connected = self.connected();
        if self.was_connected && !now_connected {
            self.release_all_input();
            self.next_reconnect = Some(Instant::now() + RECONNECT_INTERVAL);
            self.toast("设备已断开", pal().bad);
        }
        self.was_connected = now_connected;
        if !self.connected() && self.auto_connect && !self.devices.is_empty() {
            // 第一次发现设备（或断线后到点）就自动连上
            if self.next_reconnect.is_none() {
                self.next_reconnect = Some(Instant::now());
            }
            if let Some(at) = self.next_reconnect {
                if Instant::now() >= at {
                    self.next_reconnect = None;
                    self.connect();
                }
            }
        }

        // 启动后自动开播（仅一次）
        if self.auto_video_pending && self.config.auto_video && self.video.is_none() {
            if !self.cameras.is_empty() && self.started.elapsed() > Duration::from_millis(700) {
                self.auto_video_pending = false;
                self.start_video();
            }
        }

        // 远端重启/关机的按键序列（Win+X → U → R，每步之间要留时间给开始菜单）
        self.tick_seq();

        // 相对模式下的位移定时下发（即使窗口没事件也要发）
        self.flush_mouse();
    }

    /// 请求重绘的节奏：有视频就按 60Hz 跑，否则 4Hz 省电。
    pub fn repaint_after(&self) -> Duration {
        if self.video.is_some() {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        }
    }

    // ================= 输入事件（由 winit 转发） =================

    fn can_capture_keys(&self) -> bool {
        self.connected() && self.kbd_enabled && !self.text_focus
    }

    pub fn on_key(&mut self, code: KeyCode, pressed: bool, repeat: bool) {
        // 诊断用（KOU_DEBUG_INPUT=1 才开）：键盘“没反应”时，先分清是
        // 事件没到、还是被我们自己挡了。只打前若干条，避免日志被刷爆。
        static KEY_DIAG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = KEY_DIAG.fetch_add(1, Ordering::Relaxed);
        if n < 200 && std::env::var_os("KOU_DEBUG_INPUT").is_some() {
            self.shared.log(format!(
                "键事件 {code:?} pressed={pressed} repeat={repeat} 连接={} 透传={} 侧栏占键盘={} → {}",
                self.connected(),
                self.kbd_enabled,
                self.text_focus,
                if self.can_capture_keys() { "转发" } else { "拦下" }
            ));
        }
        if repeat && pressed {
            return;
        }
        if !self.can_capture_keys() {
            return;
        }

        let Some(service) = &self.service else { return };
        if let Some(bit) = modifier_bit(code) {
            self.kbd.set_modifier(bit, pressed);
            service.send_urgent(self.kbd.packet());
            return;
        }
        if pressed {
            if self.kbd.press(code) {
                service.send_urgent(self.kbd.packet());
            }
            self.key_down_at.insert(code, Instant::now());
            return;
        }

        // 松键：如果按下到松开不足“保持时长”，就把松键报文往后推，
        // 让被控机的 HID 轮询至少能读到一帧按下。真手打字一般 >60ms，不受影响；
        // 但自动打字、脚本、快速轻点会短到 1–2ms，原来会被整帧盖掉。
        let held = self
            .key_down_at
            .remove(&code)
            .map(|t| t.elapsed())
            .unwrap_or_default();
        if !self.kbd.release(code) {
            return;
        }
        let packet = self.kbd.packet();
        let want = Duration::from_millis(self.key_hold_ms.clamp(5, 300) as u64);
        if held >= want {
            service.send_urgent(packet);
        } else {
            let wait = want - held;
            let tx = service.packet_tx();
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                let _ = tx.send_timeout(packet, Duration::from_millis(200));
            });
        }
    }

    pub fn on_focus_lost(&mut self) {
        self.release_all_input();
        self.exit_relative();
    }

    pub fn on_mouse_button(&mut self, button: winit::event::MouseButton, pressed: bool) {
        if !self.connected() || !self.mouse_enabled {
            return;
        }
        let Some(mut bit) = input::button_bit(button) else {
            return;
        };
        // 交换左右键：给习惯左手的人，或者被控机上装了反直觉的键位映射时用。
        if self.config.swap_lr {
            bit = match bit {
                BTN_LEFT => BTN_RIGHT,
                BTN_RIGHT => BTN_LEFT,
                other => other,
            };
        }
        self.mouse.set_button(bit, pressed);
        if self.rel_mode {
            self.flush_relative(true);
        } else {
            self.send_absolute(0);
        }
        if pressed {
            self.note_click(button);
        }
    }

    /// 记一次点击，稍后在画面上画涟漪（只有真的发出去了才画）。
    ///
    /// 位置先不填：winit 的按钮事件比 egui 那一帧早，此刻 `pointer_pos`
    /// 还是上一次的位置（鼠标可能刚被移进画面），画出来会偏到别处。
    fn note_click(&mut self, button: winit::event::MouseButton) {
        if !self.config.click_fx || self.video_rect.is_none() {
            return;
        }
        let idx = match button {
            winit::event::MouseButton::Left => 0u8,
            winit::event::MouseButton::Right => 1,
            _ => 2,
        };
        self.clicks.push(ClickFx {
            pos: None,
            at: Instant::now(),
            button: idx,
        });
        let n = self.clicks.len();
        if n > 8 {
            self.clicks.drain(0..n - 8);
        }
        self.ctx.request_repaint();
    }

    /// 光标在窗口内移动。
    pub fn on_cursor_moved(&mut self, pos: (f64, f64)) {
        if !self.connected() || !self.mouse_enabled || self.rel_mode {
            return;
        }
        let Some(rect) = self.video_rect else {
            return;
        };
        // winit 给的是物理像素，egui 用逻辑点，这里统一用 egui 的换算
        let ppp = self.ctx.pixels_per_point() as f64;
        let p = egui::pos2((pos.0 / ppp) as f32, (pos.1 / ppp) as f32);
        if !rect.contains(p) {
            return;
        }
        let nx = (p.x - rect.min.x) / rect.width().max(1.0);
        let ny = (p.y - rect.min.y) / rect.height().max(1.0);
        // 指针校准：采集画面和被控机桌面差几行/几列时，整体按百分比平移
        let nx = (nx + self.config.cursor_offset_x / 100.0).clamp(0.0, 1.0);
        let ny = (ny + self.config.cursor_offset_y / 100.0).clamp(0.0, 1.0);
        if self.mouse.set_abs_normalized(nx, ny) {
            self.send_absolute(0);
        }
    }

    pub fn on_wheel(&mut self, lines: f32) {
        if !self.connected() || !self.mouse_enabled {
            return;
        }
        // 反转滚轮：macOS 的「自然滚动」方向和 Windows 相反，很多人两边手感要一致
        let lines = if self.config.invert_wheel { -lines } else { lines };
        // 指针在侧栏/工具栏上滚动是「看界面」，不是「滚被控机」。
        // 不判这个的话，用户在侧栏往下翻设置，被控机那边也跟着滚。
        let over_video = self
            .video_rect
            .zip(self.pointer_pos)
            .map(|(r, p)| r.contains(p))
            .unwrap_or(false);
        if !over_video && !self.rel_mode {
            return;
        }
        if lines.abs() < 1.0 && lines != 0.0 {
            // 触控板像素级滚动：累到 1 格再发
            self.wheel_accum += if lines > 0.0 { 1 } else { -1 };
        } else {
            self.wheel_accum += lines.round() as i32;
        }
        if self.rel_mode {
            self.flush_relative(true);
        } else {
            let step = self.wheel_accum.clamp(-1, 1) as i8;
            self.send_absolute(step);
            self.wheel_accum = 0;
        }
    }

    /// 相对模式的原始位移（winit `DeviceEvent::MouseMotion`）。
    pub fn on_raw_motion(&mut self, dx: f64, dy: f64) {
        if !self.rel_mode || !self.connected() || !self.mouse_enabled {
            return;
        }
        self.rel_accum.0 += dx as f32;
        self.rel_accum.1 += dy as f32;
    }

    fn send_absolute(&mut self, wheel: i8) {
        if self.last_abs_send.elapsed() < self.mouse_interval && wheel == 0 {
            return;
        }
        self.last_abs_send = Instant::now();
        if let Some(service) = &self.service {
            service.send(self.mouse.abs_packet(wheel));
        }
    }

    fn flush_mouse(&mut self) {
        if self.rel_mode {
            self.flush_relative(false);
        }
    }

    fn flush_relative(&mut self, force: bool) {
        if !force && self.last_rel_flush.elapsed() < self.mouse_interval {
            return;
        }
        let gain = self.config.pointer_gain.clamp(0.3, 3.0);
        let (dx, dy) = (self.rel_accum.0 * gain, self.rel_accum.1 * gain);
        let wheel = self.wheel_accum.clamp(-127, 127) as i8;
        if dx == 0.0 && dy == 0.0 && wheel == 0 && self.mouse.buttons == 0 {
            return;
        }
        self.rel_accum = (0.0, 0.0);
        self.wheel_accum = 0;
        self.last_rel_flush = Instant::now();

        let Some(service) = &self.service else { return };
        let chunks = input::split_rel(dx, dy);
        let last = chunks.len().saturating_sub(1);
        for (i, (sx, sy)) in chunks.iter().enumerate() {
            let w = if i == last { wheel } else { 0 };
            service.send(self.mouse.rel_packet(*sx, *sy, w));
        }
    }

    pub fn enter_relative(&mut self, window: &Window) {
        if self.rel_mode {
            return;
        }
        self.rel_mode = true;
        self.rel_accum = (0.0, 0.0);
        let _ = window.set_cursor_visible(false);
        // macOS 不支持 Locked，退而求其次 Confined + 每帧把指针拉回中心
        if window
            .set_cursor_grab(winit::window::CursorGrabMode::Locked)
            .or_else(|_| window.set_cursor_grab(winit::window::CursorGrabMode::Confined))
            .is_err()
        {
            self.shared.log("指针锁定失败，相对模式仍可通过原始位移使用");
        }
        self.shared.log("鼠标：相对模式（Esc 退出）");
    }

    pub fn exit_relative(&mut self) {
        if !self.rel_mode {
            return;
        }
        self.rel_mode = false;
        self.rel_accum = (0.0, 0.0);
        self.wheel_accum = 0;
    }

    /// 相对模式下把指针拉回窗口中心，避免顶到屏幕边缘后没有位移。
    pub fn keep_pointer_centered(&mut self, window: &Window) {
        if !self.rel_mode {
            return;
        }
        let size = window.inner_size();
        let _ = window.set_cursor_position(winit::dpi::PhysicalPosition::new(
            size.width as f64 / 2.0,
            size.height as f64 / 2.0,
        ));
    }

    pub fn toggle_log_panel(&mut self) {
        self.show_log = !self.show_log;
    }

    /// 收起/展开右侧控制栏（画面随之铺满）。
    pub fn toggle_side_panel(&mut self) {
        self.config.show_side = !self.config.show_side;
        self.save_config();
    }

    /// 退出前收尾：释放按键、断开连接、停采集。
    pub fn shutdown(&mut self) {
        if self.config.auto_lock && self.connected() {
            self.lock_remote_silent();
            std::thread::sleep(Duration::from_millis(150));
        }
        self.release_all_input();
        self.exit_relative();
        if let Some(service) = &self.service {
            service.set_connect(false);
        }
        self.stop_video();
    }

    /// 用窗口真实状态校正 `fullscreen`。
    ///
    /// 用户可能用 macOS 原生方式退出全屏（绿点 / 三指上滑 / 菜单），
    /// winit 不会发"我退出全屏了"这种事件，只能靠 Resized 时回读窗口状态。
    /// 不同步的话会出鬼：窗口已经是普通窗口了，界面还按全屏画浮层，
    /// 结果浮层贴在标题栏底下被切掉一半。
    pub fn sync_fullscreen(&mut self, on: bool) {
        if on != self.fullscreen {
            self.fullscreen = on;
            self.fs_bar_shown = false;
            // 用系统方式退出全屏时一并退出沉浸，否则既没全屏也没顶栏，只能碰快捷键
            if !on && self.immersive {
                self.immersive = false;
                log::info!("退出全屏，沉浸模式一并关闭");
            }
            log::info!(
                "全屏状态被系统改变：{}（顶栏{}）",
                if on { "全屏" } else { "窗口" },
                if self.config.fs_pin_bar { "常显" } else { "自动隐藏" }
            );
            self.fs_hint(on);
        }
    }

    /// 进入全屏时统一提示顶栏快捷键。
    ///
    /// 不管是 ⌘⇧F、绿点、三指上滑还是菜单栏进的，都走这里，避免只有快捷键那条路径有提示。
    fn fs_hint(&mut self, on: bool) {
        let msg = if !on {
            "已退出全屏 · ⌘/Ctrl+Shift+F 再次全屏"
        } else if self.config.fs_pin_bar {
            "全屏 · ⌘/Ctrl+Shift+F 退出 · 顶栏常显，⌘/Ctrl+Shift+T 切回自动"
        } else {
            "全屏 · ⌘/Ctrl+Shift+F 退出 · 鼠标贴屏幕顶部唤出顶栏 · ⌘/Ctrl+Shift+T 常显"
        };
        self.toast(msg, pal().dim);
    }

    pub fn toggle_fullscreen(&mut self, window: &Window) {
        self.fullscreen = window.fullscreen().is_none();
        log::info!(
            "全屏：{}（顶栏{}）",
            if self.fullscreen { "开" } else { "关" },
            if self.config.fs_pin_bar { "常显" } else { "自动隐藏" }
        );
        if self.fullscreen {
            window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
            self.fs_hint(true);
        } else {
            window.set_fullscreen(None);
            self.fs_hint(false);
        }
    }

    /// 沉浸模式：只剩画面。
    ///
    /// 和全屏的区别就一点——全屏还会在鼠标贴屏幕顶部时把顶栏浮出来，
    /// 沉浸模式下什么都不浮出，看片、演示、盯长时间任务时不会被打断。
    /// 进入时自动进全屏，退出回全屏的"顶栏自动隐藏"形态。
    pub fn toggle_immersive(&mut self, window: &Window) {
        self.immersive = !self.immersive;
        if self.immersive {
            // 以窗口真实状态为准：内部 fullscreen 标志可能和系统状态不同步
            // （比如从菜单栏进入、或系统空间切换被打断），否则会出现"沉浸了但没全屏"
            log::debug!("进入沉浸：窗口当前全屏状态 = {:?}", window.fullscreen().is_some());
            if window.fullscreen().is_none() {
                self.fullscreen = true;
                window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
            } else {
                self.fullscreen = true;
            }
            self.fs_bar_shown = false;
            // 提示只留画面底部那一条（顶部 toast 会和它重复）
            self.immersive_hint_at = Some(Instant::now());
        } else {
            self.toast("已退出沉浸模式", pal().dim);
        }
        log::info!("沉浸模式：{}", if self.immersive { "开" } else { "关" });
    }

    /// 当前是否在沉浸模式（顶栏/侧栏/状态条都不画）。
    pub fn immersive(&self) -> bool {
        self.immersive
    }

    /// 回到普通窗口态：退出全屏、退出沉浸（macOS 原生菜单「窗口」用）。
    pub fn to_window(&mut self, window: &Window) {
        if self.immersive {
            self.toggle_immersive(window);
        }
        if self.fullscreen || window.fullscreen().is_some() {
            self.toggle_fullscreen(window);
        }
    }

    /// 画质 HUD（帧率/分辨率/丢帧）开关。
    pub fn toggle_hud(&mut self) {
        self.config.hud = !self.config.hud;
        self.save_config();
    }

    // ================= 特殊键 / 剪贴板 =================

    /// 按一下某个 HID 键：按下、按住 `hold_ms`、松开。
    ///
    /// 不能按下立刻松开——被控机是轮询读 HID 的（Windows 约 8–10ms 一轮），
    /// 两次报文落在同一个轮询间隔里的话，按下那一帧会被直接盖掉，键就丢了。
    /// 实测 5ms 全丢、40ms 全过，所以默认 40ms 并放进后台线程，避免卡住界面。
    fn tap_hid_held(&mut self, hid: u8, modifiers: u8) {
        let Some(service) = &self.service else { return };
        let tx = service.packet_tx();
        let hold = self.key_hold_ms.clamp(5, 300) as u64;
        std::thread::spawn(move || {
            let _ = tx.send_timeout(
                keyboard_packet(modifiers, &[hid]),
                Duration::from_millis(200),
            );
            std::thread::sleep(Duration::from_millis(hold));
            let _ = tx.send_timeout(keyboard_packet(0, &[]), Duration::from_millis(200));
        });
    }

    fn tap_key(&mut self, code: KeyCode) {
        if let Some(hid) = crate::keymap::hid_usage(code) {
            self.tap_hid_held(hid, 0);
        }
    }

    fn tap_hid(&mut self, hid: u8, modifiers: u8) {
        self.tap_hid_held(hid, modifiers);
    }

    /// 发一个组合键过去，表达式写法同快捷键库：`"ctrl+alt+del"` / `"win+r"`。
    ///
    /// 「快捷热键」菜单用这个。有些组合（Ctrl+Alt+Del、Alt+F4、Win+D/R/L、F10–F12）
    /// 本机会吃掉或被系统截走，只有在菜单里点才保证是被控机收。
    fn tap_combo(&mut self, expr: &str) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        match crate::keymap::parse_combo(expr) {
            Some((mods, key)) => {
                self.tap_hid_held(key, mods);
                let label = crate::keymap::combo_label(mods, key);
                self.toast(format!("已发送 {label}"), pal().accent);
            }
            None => self.toast(format!("不认识的组合键：{expr}"), pal().bad),
        }
    }

    /// 暂停 / 继续画面（冻结当前帧）。
    pub fn toggle_pause(&mut self) {
        if self.video.is_none() {
            self.toast("没有画面可暂停", pal().warn);
            return;
        }
        self.paused = !self.paused;
        let msg = if self.paused {
            "画面已暂停（再点一次继续）"
        } else {
            "画面已继续"
        };
        self.toast(msg, pal().accent);
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    /// 把被控机的 Num / Caps / Scroll 全部切到「关」。
    ///
    /// 这就是「同步指示器」里唯一能硬验收的一半：粘贴或打字大小写不对，
    /// 基本都是被控机 Caps 开着而操作者以为关着。点一次后读回来的 LED
    /// 全灭，后续输入的大小写就回到直觉状态。读的是 0x03 回报的真实 LED
    /// （那几个位实测准确），不是猜的。
    pub fn sync_locks(&mut self) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        let Some(status) = self.shared.status() else {
            self.toast("还没读到被控机键盘状态，过一秒再点", pal().warn);
            if let Some(bus) = self.service.as_ref().and_then(|s| s.bus()).cloned() {
                bus.request_status();
            }
            return;
        };
        let mut keys: Vec<u8> = Vec::new();
        if status.num_lock() {
            keys.push(0x53); // NumLock
        }
        if status.caps_lock() {
            keys.push(0x39); // CapsLock
        }
        if status.scroll_lock() {
            keys.push(0x47); // ScrollLock
        }
        if keys.is_empty() {
            self.toast("被控机锁定键已经全是关的", pal().dim);
            return;
        }
        let Some(service) = &self.service else { return };
        let tx = service.packet_tx();
        let hold = self.key_hold_ms.clamp(5, 300) as u64;
        let n = keys.len();
        let bus = service.bus().cloned();
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || {
            for k in keys {
                let _ = tx.send_timeout(keyboard_packet(0, &[k]), Duration::from_millis(200));
                std::thread::sleep(Duration::from_millis(hold));
                let _ = tx.send_timeout(keyboard_packet(0, &[]), Duration::from_millis(200));
                std::thread::sleep(Duration::from_millis(25));
            }
            shared.log(format!("已同步锁定键：切换 {n} 个"));
            // 给 LED 一点时间更新，再问一次真实状态
            std::thread::sleep(Duration::from_millis(180));
            if let Some(bus) = bus {
                bus.request_status();
            }
        });
        self.toast(
            format!("已切换 {n} 个锁定键，LED 会在半秒内刷新"),
            pal().accent,
        );
    }

    /// 发一条快捷库组合键：修饰位与主键一起按下，按住 `key_hold_ms` 后全松。
    pub fn send_shortcut(&mut self, sc: &crate::config::Shortcut) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        let Some(service) = &self.service else { return };
        let tx = service.packet_tx();
        let hold = self.key_hold_ms.clamp(5, 300) as u64;
        let mods = sc.mods;
        let keys = sc.keys.clone();
        let name = sc.name.clone();
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || {
            let _ = tx.send_timeout(keyboard_packet(mods, &keys), Duration::from_millis(200));
            std::thread::sleep(Duration::from_millis(hold));
            let _ = tx.send_timeout(keyboard_packet(0, &[]), Duration::from_millis(200));
            shared.log(format!("已发送快捷键「{name}」"));
        });
    }

    /// 被控机下载 agent 用的地址：`http://<本机局域网 IP>:<网页端口>/agent.exe`。
    ///
    /// 用 `best_lan_ip()` 而不是 127.0.0.1——这条地址是给**另一台机器**用的。
    fn agent_download_url(&self) -> String {
        let ip = crate::netinfo::best_lan_ip().unwrap_or_else(|| "127.0.0.1".into());
        format!("http://{}:{}/agent.exe", ip, self.config.web_port)
    }

    /// 一行能在被控机 PowerShell / cmd 里直接跑的安装命令。
    ///
    /// 只用 `curl.exe`（Win10 1803+ 自带）+ `%TEMP%`，不依赖 PowerShell 执行策略，
    /// 也不落盘到需要管理员权限的目录；整行都是 ASCII，HID 逐字敲得出来。
    fn agent_bootstrap_cmd(&self) -> String {
        let ip = crate::netinfo::best_lan_ip().unwrap_or_else(|| "127.0.0.1".into());
        let port = self.config.web_port;
        let token = if self.config.web_token.is_empty() {
            String::new()
        } else {
            format!(" --token {}", self.config.web_token)
        };
        format!(
            "curl.exe -o ka.exe http://{ip}:{port}/agent.exe && ka.exe --host {ip}{token}"
        )
    }

    /// 被控机 agent 是否在线（在线就能走 Unicode 直输 / 文件 / 终端 / 体检）。
    fn agent_online(&self) -> bool {
        self.shared
            .agent_info()
            .map(|a| !a.peers.is_empty())
            .unwrap_or(false)
    }

    /// 文本里有没有"HID 敲不出来"的字符（中文、emoji…）。
    fn needs_unicode(text: &str) -> bool {
        text.chars().any(|c| !c.is_ascii())
    }

    // ================= RustDesk 同类动作 =================

    /// 逐字把 ASCII 文本敲进被控机；`enter` = 末尾补一个回车。
    ///
    /// 和 `paste()` 的区别：这里给「密码」用——密码不该进剪贴板。
    pub fn type_text_hid(&mut self, text: String, enter: bool) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        if self.pasting.swap(true, Ordering::Relaxed) {
            return;
        }
        // 中文/emoji 优先交给被控机的 agent 做 Unicode 直输，绕开输入法
        if Self::needs_unicode(&text) && self.agent_online() {
            if let Some(service) = &self.service {
                service.agent_more(serde_json::json!({
                    "cmd": "agent", "action": "type", "text": text, "enter": enter
                }));
            }
            self.pasting.store(false, Ordering::Relaxed);
            self.toast(
                format!("已走 Unicode 直输（{} 字，不需要被控机输入法）", text.chars().count()),
                pal().accent,
            );
            return;
        }
        let Some(service) = &self.service else {
            self.pasting.store(false, Ordering::Relaxed);
            return;
        };
        let tx = service.packet_tx();
        let flag = Arc::clone(&self.pasting);
        let shared = Arc::clone(&self.shared);
        let hold = self.key_hold_ms.clamp(5, 300) as u64;
        std::thread::spawn(move || {
            let mut sent = 0usize;
            let mut skipped = 0usize;
            let mut emit = |hid: u8, mods: u8| -> bool {
                if !tx.send_timeout(keyboard_packet(mods, &[hid]), Duration::from_millis(200)) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(hold));
                if !tx.send_timeout(keyboard_packet(0, &[]), Duration::from_millis(200)) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(12));
                true
            };
            for ch in text.chars() {
                match char_usage(ch) {
                    Some((hid, shift)) => {
                        if !emit(hid, if shift { MOD_LSHIFT } else { 0 }) {
                            break;
                        }
                        sent += 1;
                    }
                    None => skipped += 1,
                }
            }
            if enter {
                let _ = emit(0x28, 0);
            }
            if skipped > 0 {
                shared.log(format!(
                    "已输入 {sent} 个字符，跳过 {skipped} 个（非 ASCII 无法用 HID 直发）"
                ));
            } else {
                shared.log(format!("已输入 {sent} 个字符"));
            }
            flag.store(false, Ordering::Relaxed);
        });
    }

    /// Win+L：不弹提示，内部用（断开时自动锁屏）。
    fn lock_remote_silent(&mut self) {
        if let Some(hid) = hid_usage(KeyCode::KeyL) {
            self.tap_hid_held(hid, MOD_LGUI);
        }
    }

    pub fn send_lock(&mut self) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        self.lock_remote_silent();
        self.toast("已发送 Win+L（锁定被控机）", pal().accent);
    }

    pub fn send_host_password(&mut self) {
        if self.config.host_password.is_empty() {
            self.toast("先在设置里填被控机密码", pal().warn);
            return;
        }
        let pwd = self.config.host_password.clone();
        self.type_text_hid(pwd, true);
        self.toast("正在逐字输入被控机密码", pal().accent);
    }

    /// 破坏性动作先挂起，等界面上的确认框。
    pub fn request_confirm(&mut self, c: Confirm) {
        self.pending_confirm = Some(c);
    }

    pub fn apply_confirm(&mut self) {
        let Some(c) = self.pending_confirm.take() else {
            return;
        };
        match c {
            Confirm::Restart => {
                // Win+X（快速链接）→ U（关机或注销）→ R（重启）
                self.start_seq(vec![(MOD_LGUI, 0x1B), (0, 0x18), (0, 0x15)]);
                self.toast("已发送 Win+X → U → R（重启）", pal().accent);
            }
            Confirm::Shutdown => {
                // Win+X → U → U（关机）
                self.start_seq(vec![(MOD_LGUI, 0x1B), (0, 0x18), (0, 0x18)]);
                self.toast("已发送 Win+X → U → U（关机）", pal().accent);
            }
        }
    }

    /// 按计划逐步发键：每步之间留 650ms，等被控机的开始菜单弹出来。
    fn start_seq(&mut self, plan: Vec<(u8, u8)>) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        self.seq_plan = plan;
        self.seq_i = 0;
        self.seq_at = Some(Instant::now());
    }

    fn tick_seq(&mut self) {
        let Some(at) = self.seq_at else {
            return;
        };
        if Instant::now() < at {
            return;
        }
        if self.seq_i >= self.seq_plan.len() {
            self.seq_at = None;
            self.seq_plan.clear();
            return;
        }
        let (m, h) = self.seq_plan[self.seq_i];
        self.seq_i += 1;
        self.tap_hid_held(h, m);
        self.seq_at = Some(Instant::now() + Duration::from_millis(650));
    }

    /// 重开采集（分辨率不变）：画面卡住、花屏、换线之后用。
    pub fn refresh_video(&mut self) {
        if self.video.is_none() {
            self.start_video();
            self.toast("正在启动采集", pal().accent);
            return;
        }
        let res = self.config.cam_res.clone();
        self.apply_cam_res(res);
        self.toast("正在重开采集卡…", pal().warn);
    }

    /// 当前画质档位：clear / standard / smooth / custom。
    pub fn quality_tier(&self) -> &'static str {
        match self.config.cam_res.as_deref() {
            None => "clear",
            Some("1920x1080") => "standard",
            Some("1280x720") => "smooth",
            _ => "custom",
        }
    }

    /// 画质三档：本质就是换采集分辨率（采集卡没有软件编码器可调）。
    pub fn set_quality(&mut self, tier: &str) {
        let (res, name) = match tier {
            "clear" => (None, "清晰（自动最高）"),
            "standard" => (Some("1920x1080".to_string()), "标准 1080p"),
            "smooth" => (Some("1280x720".to_string()), "流畅 720p"),
            _ => return,
        };
        self.apply_cam_res(res);
        self.toast(format!("画质 → {name}"), pal().accent);
    }

    fn toggle_modifier(&mut self, bit: u8) {
        let Some(service) = &self.service else { return };
        self.held_mods ^= bit;
        self.kbd.set_modifier(bit, self.held_mods & bit != 0);
        service.send_urgent(self.kbd.packet());
    }

    fn system_clipboard_read() -> Option<String> {
        crate::clipboard::read()
    }

    fn system_clipboard_write(text: &str) -> bool {
        crate::clipboard::write(text)
    }

    /// 剪贴板中转接口地址（本机回环，带 token）。
    fn clip_bridge_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/api/clip?t={}",
            self.config.web_port, self.config.web_token
        )
    }

    /// 被控机用的中转页地址（给用户复制/打开）。
    fn clip_page_url(&self) -> String {
        let host = crate::web::local_ip().unwrap_or_else(|| "127.0.0.1".into());
        format!(
            "http://{host}:{}/clip?t={}",
            self.config.web_port, self.config.web_token
        )
    }

    /// 取回被控机经网页中转上传的剪贴板，写进本机系统剪贴板。
    fn fetch_remote_clip(&mut self) {
        let url = self.clip_bridge_url();
        let token = self.config.web_token.clone();
        match crate::netinfo::http_request("GET", &url, &token, None) {
            Ok(body) => {
                let text = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v["text"].as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
                if text.is_empty() {
                    self.toast("中转槽是空的：被控机还没上传", pal().warn);
                    return;
                }
                let n = text.chars().count();
                // 槽里还是上次那段：不是“取回失败”，而是被控机那边压根没上传新内容。
                // 直接写进剪贴板会让用户以为成功了，所以要说清楚。
                let same = self.last_pull.as_deref() == Some(text.as_str());
                self.last_pull = Some(text.clone());
                let head: String = text.chars().take(16).collect();
                let tail = if n > 16 { "…" } else { "" };
                if Self::system_clipboard_write(&text) {
                    self.clipboard = text;
                    if same {
                        self.toast(
                            format!("中转槽没更新（还是上次那 {n} 字：「{head}{tail}」），被控机那边还没上传成功"),
                            pal().warn,
                        );
                    } else {
                        self.toast(format!("已取回被控机上传的 {n} 字：「{head}{tail}」，已写进系统剪贴板"), pal().accent);
                    }
                } else {
                    self.clipboard = text;
                    self.toast("已取回内容到输入框，但写系统剪贴板失败", pal().warn);
                }
            }
            Err(e) => self.toast(
                format!("取回失败：{e}（浏览器访问没开？看侧栏「远程访问」）"),
                pal().bad,
            ),
        }
    }

    /// 把本机剪贴板放进中转槽（被控机在 /clip 页面点「取回主控剪贴板」）。
    fn push_clip_to_bridge(&mut self) {
        let Some(text) = Self::system_clipboard_read() else {
            self.toast("读不到系统剪贴板", pal().bad);
            return;
        };
        if text.is_empty() {
            self.toast("系统剪贴板是空的", pal().warn);
            return;
        }
        let url = self.clip_bridge_url();
        let token = self.config.web_token.clone();
        let n = text.chars().count();
        match crate::netinfo::http_request("POST", &url, &token, Some(&text)) {
            Ok(_) => {
                self.clipboard = text;
                self.toast(format!("已放进中转槽（{n} 字），被控机可在 /clip 取走"), pal().accent);
            }
            Err(e) => self.toast(format!("放进中转失败：{e}"), pal().bad),
        }
    }

    /// 「发送剪贴板」：永远以**此刻系统剪贴板**为准（⌘⇧V / 顶栏菜单）。
    ///
    /// 以前的实现发的是侧栏编辑框里的缓存：编辑框空着就静默发 0 个字；
    /// 编辑框里留着上次的内容就重复发旧内容。用户看到的现象就是
    /// 「剪贴板功能没用」，所以默认语义必须改成读真实系统剪贴板。
    pub fn paste(&mut self) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        match Self::system_clipboard_read() {
            Some(t) if !t.trim().is_empty() => {
                self.clipboard = t.clone();
                self.dispatch_text(t);
            }
            Some(_) => {
                self.toast("本机剪贴板是空的：先复制点东西", pal().warn);
                log::info!("剪贴板：本机剪贴板为空，未发送");
            }
            None => {
                self.toast("读不到系统剪贴板（pbpaste 不可用）", pal().bad);
                log::info!("剪贴板：pbpaste 读取失败");
            }
        }
    }

    /// 「发送输入框」：把侧栏编辑框里的内容发过去（给手打文本用）。
    pub fn send_input_text(&mut self) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        let text = self.clipboard.clone();
        if text.trim().is_empty() {
            self.toast("输入框是空的", pal().warn);
            return;
        }
        self.dispatch_text(text);
    }

    /// 真正把一段文本送到被控机：有 agent 走 Unicode 直输，没有就 HID 逐字敲。
    fn dispatch_text(&mut self, text: String) {
        // 含中文/emoji 且有 agent 直连：走 Unicode 直输，不再被 HID 键码限制
        if Self::needs_unicode(&text) {
            if self.agent_online() {
                if let Some(service) = &self.service {
                    service.agent_more(serde_json::json!({
                        "cmd": "agent", "action": "type", "text": text
                    }));
                }
                self.toast(
                    format!("已走 Unicode 直输（{} 字，不需要被控机输入法）", text.chars().count()),
                    pal().accent,
                );
                return;
            }
            // 没有 agent：HID 只能敲 ASCII，含中文就整段发不了。不要打
            // 半截（"abc中文"只打出 abc，看着像乱码），整体转存中转页：
            // 被控机浏览器打开 /clip 点「复制到本机剪贴板」再 Ctrl+V 即可，
            // 不需要装 agent。
            let url = self.clip_bridge_url();
            let token = self.config.web_token.clone();
            let n = text.chars().count();
            match crate::netinfo::http_request("POST", &url, &token, Some(&text)) {
                Ok(_) => {
                    self.toast(
                        format!("含中文/emoji，HID 打不出来：已放进中转页（{n} 字）。被控机开着 /clip 页会自动收到并全选，按 Ctrl+C 即可"),
                        pal().warn,
                    );
                    self.shared.log("剪贴板：含非 ASCII，HID 无法直发，已转存中转页");
                    log::info!("剪贴板：含非 ASCII，HID 无法直发，已转存中转页（{n} 字）");
                }
                Err(e) => {
                    self.toast(
                        "这段含中文/emoji：没装 agent 时 HID 打不出来，侧栏「剪贴板」可复制 agent 命令",
                        pal().bad,
                    );
                    self.shared.log(format!("剪贴板：含非 ASCII 且中转页写入失败：{e}"));
                    log::info!("剪贴板：含非 ASCII，未装 kou-agent 且中转页失败，无法发送");
                }
            }
            return;
        }
        if self.pasting.swap(true, Ordering::Relaxed) {
            return;
        }
        let Some(service) = &self.service else { return };
        let tx = service.packet_tx();
        let flag = Arc::clone(&self.pasting);
        let shared = Arc::clone(&self.shared);
        let hold = self.key_hold_ms.clamp(5, 300) as u64;
        std::thread::spawn(move || {
            let mut sent = 0usize;
            let mut skipped = 0usize;
            for ch in text.chars() {
                match char_usage(ch) {
                    Some((hid, shift)) => {
                        let mods = if shift { MOD_LSHIFT } else { 0 };
                        if !tx.send_timeout(keyboard_packet(mods, &[hid]), Duration::from_millis(200))
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(hold));
                        if !tx.send_timeout(keyboard_packet(0, &[]), Duration::from_millis(200)) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(12));
                        sent += 1;
                    }
                    None => skipped += 1,
                }
            }
            if skipped > 0 {
                shared.log(format!(
                    "剪贴板：已发送 {sent} 个字符，跳过 {skipped} 个（中文等字符无法用 HID 直发）"
                ));
            } else {
                shared.log(format!("剪贴板：已发送 {sent} 个字符"));
            }
            flag.store(false, Ordering::Relaxed);
        });
    }

    // ================= 界面 =================

    pub fn paint(&mut self, ui: &mut egui::Ui, window: &Window) {
        // 主题：auto 时跟着系统深浅色走，改配置也立刻生效
        sync_theme(ui.ctx(), &self.config.theme);
        // 每帧校正一次全屏状态：系统侧的全屏空间切换不一定都送到我们手里
        // （比如从系统菜单栏操作、多显示器切换被打断），一旦内部标志和窗口真实
        // 状态脱节，就会出现"既没全屏、又把顶栏和状态条全收掉"的死局。
        let real_fs = window.fullscreen().is_some();
        if real_fs != self.fullscreen {
            self.sync_fullscreen(real_fs);
        }
        self.text_focus = false;
        // KOU_FIT=1：等画面出帧后自动适配一次窗口尺寸（无鼠标环境回归用）
        if let Some(t) = self.fit_at {
            if Instant::now() >= t {
                if self.texture.is_some() {
                    self.fit_at = None;
                    self.fit_window_to_video(window);
                } else {
                    self.fit_at = Some(Instant::now() + Duration::from_millis(500));
                }
            }
            ui.ctx().request_repaint();
        }
        // 切换过 U 盘口的话，半秒后回读一次状态
        self.poll_switch_check();
        // Esc：退出相对模式。
        // 以前写在 side_panel() 末尾，侧栏一关就永远执行不到，表现为"指针锁死退不出来"。
        // 放到主流程，跟侧栏是否显示无关。
        if self.ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.rel_mode {
                self.exit_relative();
                let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                let _ = window.set_cursor_visible(true);
            }
            // 沉浸模式不拦 Esc：Esc 是很常用的"关掉被控机上的对话框"，抢过来退沉浸
            // 会让用户在远程那头按 Esc 时莫名其妙掉出沉浸。退出只留 ⌘⇧I 和菜单栏「视图」。
        }
        // 记下指针位置：滚轮要先判断"指针在画面里还是在侧栏上"
        self.pointer_pos = ui.ctx().input(|i| i.pointer.hover_pos());
        // 全屏时顶栏默认让位给画面：鼠标移到屏幕顶部边缘才以浮层浮出来，
        // 不推挤画面（带外管理大多时间是在"看画面"，顶栏常驻只会挡内容）。
        // 勾了「全屏时常显顶栏」就照常占一行。
        if self.immersive {
            // 沉浸：顶栏彻底不画，鼠标贴顶也不浮出；⌘⇧I 退出
        } else if !self.fullscreen || self.config.fs_pin_bar {
            self.rs_bar(ui, window, false);
        } else if self.fs_bar_wanted(ui.ctx()) {
            self.floating_rs_bar(ui.ctx(), window);
        }
        // 全屏时把状态条让给画面；沉浸模式连状态条一起收掉
        if !self.fullscreen && !self.immersive {
            self.status_bar(ui);
        }
        if self.show_log && !self.immersive {
            self.log_panel(ui);
        }
        if self.config.show_side && !self.immersive {
            self.side_panel(ui, window);
        }
        self.video_panel(ui);
        self.tip_overlay(ui.ctx());
        self.paste_board(ui.ctx());
        self.agent_windows(ui.ctx());

        // 破坏性动作的二次确认
        if let Some(c) = self.pending_confirm {
            let (title, body) = match c {
                Confirm::Restart => ("重启被控机？", "会发送 Win+X → U → R，被控机会立刻重启。"),
                Confirm::Shutdown => ("关闭被控机？", "会发送 Win+X → U → U，被控机会立刻关机。"),
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label(RichText::new(body).color(pal().text));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let go = egui::Button::new(RichText::new(t("确认")).strong().color(Color32::WHITE))
                            .fill(Color32::from_rgb(0x8c, 0x1f, 0x1f));
                        if ui.add(go).clicked() {
                            self.apply_confirm();
                        }
                        if ui.button(t("取消")).clicked() {
                            self.pending_confirm = None;
                        }
                    });
                });
        }

        // 录制中给整个窗口描一圈红边，切到别的窗口回来也能一眼看出还在录
        if self.is_recording() {
            let ctx = ui.ctx();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("rec-frame"),
            ));
            let rect = ctx.content_rect().shrink(1.5);
            painter.rect_filled(rect, 0.0, Color32::TRANSPARENT);
            painter.rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(3.0, pal().bad),
                egui::StrokeKind::Inside,
            );
            ctx.request_repaint();
        }
        // 注意：这里刻意不用 egui_wants_keyboard_input()——它只要「任何控件」有焦点
        // 就为真，点过一次按钮之后会一直为真，键盘就再也透传不了。
        // 只有真正吃文本的控件（多行输入框、可键入的数字框）才应该拦键盘。
    }

    /// 状态胶囊：亮色描边小圆角块。
    fn status_badge(ui: &mut egui::Ui, text: &str, on: bool) {
        let color = if on { pal().accent } else { pal().dim };
        let bg = if on {
            pal().accent.gamma_multiply(0.15)
        } else {
            pal().card
        };
        egui::Frame::NONE
            .fill(bg)
            .stroke(egui::Stroke::new(1.0, color.gamma_multiply(0.5)))
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(7, 2))
            .show(ui, |ui| {
                ui.label(RichText::new(text).size(11.0).color(color).strong());
            });
    }

    /// 三行式滑块：标签 + 右对齐数值 + 一条占满宽度的滑杆。侧栏窄时比默认 Slider 好读。
    fn slider_line(
        ui: &mut egui::Ui,
        label: &str,
        value: &mut f32,
        range: std::ops::RangeInclusive<f32>,
        unit: &str,
        decimals: usize,
    ) -> bool {
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).size(11.0).color(pal().dim));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{:.*}{}", decimals, value, unit))
                        .size(11.0)
                        .color(pal().text)
                        .monospace(),
                );
            });
        });
        ui.spacing_mut().slider_width = (ui.available_width() - 2.0).max(60.0);
        ui.add(egui::Slider::new(value, range).show_value(false))
            .changed()
    }

    /// 侧栏分区标题：小号强调色 + 一条细线，靠留白分组。
    fn section(ui: &mut egui::Ui, title: &str) {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(3.0, 12.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 1.5, pal().accent);
            ui.add_space(1.0);
            ui.label(
                RichText::new(title)
                    .size(12.0)
                    .strong()
                    .color(pal().text),
            );
            let rest = ui.available_width();
            if rest > 12.0 {
                let y = ui.cursor().top() + 6.0;
                let x0 = ui.cursor().left();
                ui.painter().hline(
                    x0..=(x0 + rest),
                    y,
                    egui::Stroke::new(1.0, pal().line),
                );
            }
        });
        ui.add_space(3.0);
    }

    /// 全屏隐藏顶栏时：鼠标贴到屏幕顶部（含一点缓冲）才浮出来。
    ///
    /// 缓冲给到 56px：顶栏本身约 44px 高，指针按在按钮上时不会因为
    /// 刚好越过 44px 边界而闪烁。
    fn fs_bar_wanted(&mut self, ctx: &egui::Context) -> bool {
        let rect = ctx.content_rect();
        let top = rect.top() + MENU_BAR_INSET;
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        // 判定范围要按"顶栏实际占的地方"算，不能只算屏幕最上面一条：
        // 浮层顶栏的按钮行排在 MENU_BAR_INSET 之下（给 macOS 菜单栏让位），
        // 早先只判 y <= top+56，鼠标挪到按钮下半部分就判成"离开顶部"，
        // 于是按钮还没点到整条就收起来了。
        let over_bar = pointer
            .map(|p| {
                let in_strip = p.y <= top + 80.0;
                let in_rect = self.fs_bar_rect.is_some_and(|r| {
                    let r = r.expand2(egui::vec2(0.0, 12.0));
                    r.contains(p)
                });
                in_strip || in_rect
            })
            .unwrap_or(false);
        // 下拉菜单打开时必须把顶栏钉住：否则鼠标往下一移到菜单上，
        // 顶栏先判定"鼠标离开顶部"收起，连带把菜单一起带走——三角菜单永远点不中。
        let menu_open = ctx.any_popup_open() || menu_alive_recent();
        let now = std::time::Instant::now();
        let want = if over_bar || menu_open {
            self.fs_bar_hide_at = None;
            true
        } else if let Some(at) = self.fs_bar_hide_at {
            if now < at {
                // 还在缓冲里：给个重绘唤醒，到点自动收
                ctx.request_repaint_after(at - now);
                true
            } else {
                self.fs_bar_hide_at = None;
                false
            }
        } else if self.fs_bar_shown {
            // 刚离开顶栏：默认立刻收（0ms），要留余量可在设置里调大
            let hold = Duration::from_millis(self.config.fs_bar_hide_ms.min(5000));
            if hold.is_zero() {
                false
            } else {
                let at = now + hold;
                self.fs_bar_hide_at = Some(at);
                ctx.request_repaint_after(hold);
                true
            }
        } else {
            false
        };
        if !want {
            self.fs_bar_rect = None;
        }
        // 只在状态翻转时记一行：现场排查"顶栏怎么不出来"时最有用
        if want != self.fs_bar_shown {
            self.fs_bar_shown = want;
            log::info!("全屏顶栏浮层：{}", if want { "浮出" } else { "收起" });
        }
        want
    }
    fn floating_rs_bar(&mut self, ctx: &egui::Context, window: &Window) {
        let rect = ctx.content_rect();
        let area = egui::Area::new(egui::Id::new("fs-rsbar"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.left_top())
            .show(ctx, |ui| {
                ui.set_width(rect.width());
                self.rs_bar(ui, window, true);
            });
        self.fs_bar_rect = Some(area.response.rect);
    }

    /// 全屏时顶栏常显 / 自动隐藏的开关（快捷键 Cmd/Ctrl+Shift+T）。
    pub fn toggle_fs_pin_bar(&mut self) {
        self.config.fs_pin_bar = !self.config.fs_pin_bar;
        self.save_config();
        log::info!("全屏顶栏：{}", if self.config.fs_pin_bar { "常显" } else { "自动隐藏" });
        let msg = if self.config.fs_pin_bar {
            "全屏：顶栏常显"
        } else {
            "全屏：顶栏自动隐藏（鼠标移到顶部边缘唤出）"
        };
        self.toast(msg, pal().accent);
    }

    // ================= RustDesk 风顶栏（ui_mode = "toolbar"） =================

    /// 一排图标 + 下拉菜单，和右侧栏二选一。
    ///
    /// 结构照 RustDesk：左边是「对远端做什么 / 怎么看 / 怎么打字 / 怎么传文本 / 硬件开关」，
    /// 右边是危险与高频（录制、关闭）。
    fn rs_bar(&mut self, ui: &mut egui::Ui, window: &Window, floating: bool) {
        let connected = self.connected() && self.shared.is_connected();
        let mut frame = egui::Frame::NONE
            .fill(pal().panel)
            .inner_margin(egui::Margin::symmetric(10, 6));
        if floating {
            frame = frame
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 10,
                    top: 6 + MENU_BAR_INSET as i8,
                    bottom: 6,
                })
                .corner_radius(egui::CornerRadius {
                    nw: 0,
                    ne: 0,
                    sw: 10,
                    se: 10,
                })
                .shadow(egui::epaint::Shadow {
                    offset: [0, 6],
                    blur: 18,
                    spread: 0,
                    color: Color32::from_black_alpha(150),
                });
        }
        frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let dot = if connected { pal().accent } else { pal().bad };
                ui.label(RichText::new(t("●")).color(dot).size(11.0))
                    .on_hover_text(if connected { "已连接被控机" } else { "未连接" });
                if connected {
                    if ui.button(t("断开")).clicked() {
                        self.disconnect();
                    }
                } else {
                    if ui.button(t("连接")).clicked() {
                        self.connect();
                    }
                    if ui.button(t("扫描")).clicked() {
                        self.refresh_devices();
                    }
                }
                ui.separator();

                ui.menu_button(t("设备 ▾"), |ui| {
                    self.menu_device(ui);
                    close_menu_on_leave(ui);
                });
                ui.menu_button(t("视图 ▾"), |ui| {
                    self.menu_view(ui, window);
                    close_menu_on_leave(ui);
                });
                ui.menu_button(t("输入 ▾"), |ui| {
                    self.menu_input(ui, window);
                    close_menu_on_leave(ui);
                });
                ui.menu_button(t("剪贴板 ▾"), |ui| {
                    self.menu_clip(ui);
                    close_menu_on_leave(ui);
                });
                ui.menu_button(t("会话 ▾"), |ui| {
                    self.menu_session(ui);
                    close_menu_on_leave(ui);
                });
                let rec_label = if self.is_recording() {
                    t("● 录制 ▾").to_string()
                } else {
                    t("录制 ▾").to_string()
                };
                ui.menu_button(rec_label, |ui| {
                    self.menu_record(ui);
                    close_menu_on_leave(ui);
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // ✕ 关闭会话：断开 + 停画面（释放采集卡）
                    let close = egui::Button::new(
                        RichText::new(t("✕")).color(Color32::WHITE).strong(),
                    )
                    .fill(Color32::from_rgb(0x8c, 0x1f, 0x1f));
                    if ui
                        .add(close)
                        .on_hover_text(t("关闭会话：断开连接并释放采集卡"))
                        .clicked()
                    {
                        self.disconnect();
                        self.stop_video();
                    }
                    // ⚙ 设置侧栏开关
                    let side_on = self.config.show_side;
                    let gear = egui::Button::new(
                        RichText::new(t("⚙"))
                            .size(14.0)
                            .color(if side_on { pal().accent } else { pal().text }),
                    );
                    if ui
                        .add(gear)
                        .on_hover_text(if side_on { "收起设置侧栏" } else { "打开设置侧栏" })
                        .clicked()
                    {
                        self.config.show_side = !side_on;
                        self.save_config();
                    }
                    // ▤ 帧率 / 画质 HUD
                    let hud_on = self.config.hud;
                    let hud = egui::Button::new(
                        RichText::new(t("▤"))
                            .size(14.0)
                            .color(if hud_on { pal().accent } else { pal().text }),
                    );
                    if ui
                        .add(hud)
                        .on_hover_text(if hud_on { "关闭帧率 / 画质 HUD" } else { "显示帧率 / 画质 HUD" })
                        .clicked()
                    {
                        self.config.hud = !hud_on;
                        self.save_config();
                    }
                });
            });
        });
    }

    /// 视图：显示形态（窗口 / 沉浸 / 全屏）+ 缩放 + 画质 + 两个开关 + 暂停
    fn menu_view(&mut self, ui: &mut egui::Ui, window: &Window) {
        let mut dirty = false;
        let imm = self.immersive;
        let fs = self.fullscreen;
        ui.label(RichText::new(t("显示")).size(10.5).color(pal().dim));
        ui.horizontal(|ui| {
            if ui
                .selectable_label(!fs && !imm, "窗口")
                .on_hover_text(t("普通窗口，顶栏常驻"))
                .clicked()
            {
                if imm {
                    self.toggle_immersive(window);
                }
                if self.fullscreen {
                    self.toggle_fullscreen(window);
                }
            }
            if ui
                .selectable_label(imm, "沉浸")
                .on_hover_text(t("只剩画面，顶栏和状态条都不出现（⌘⇧I）"))
                .clicked()
                && !imm
            {
                self.toggle_immersive(window);
            }
            if ui
                .selectable_label(fs && !imm, "全屏")
                .on_hover_text(t("全屏，鼠标贴屏幕顶部可唤出顶栏（⌘⇧F）"))
                .clicked()
                && (!fs || imm)
            {
                if imm {
                    self.toggle_immersive(window);
                } else {
                    self.toggle_fullscreen(window);
                }
            }
        });
        if (self.fullscreen && !self.immersive) && ui.checkbox(&mut self.config.fs_pin_bar, t("全屏时常显顶栏")).changed() {
            dirty = true;
        }
        // 置顶：带外管理常要一边看文档一边盯被控机，窗口被盖住很烦
        if ui
            .checkbox(&mut self.config.always_on_top, "窗口置顶")
            .on_hover_text(t("切到别的应用时窗口仍压在最上层"))
            .changed()
        {
            self.apply_window_prefs(window);
            dirty = true;
        }
        ui.separator();
        ui.label(RichText::new(t("缩放")).size(10.5).color(pal().dim));
        ui.horizontal(|ui| {
            for (k, name) in [("fit", "适应"), ("one", "1:1"), ("custom", "自定义")] {
                if ui.selectable_label(self.config.zoom == k, name).clicked() {
                    self.config.zoom = k.into();
                    dirty = true;
                }
            }
        });
        if self.config.zoom == "custom" {
            let mut pct = self.config.zoom_pct;
            if ui
                .add(egui::Slider::new(&mut pct, 25.0..=400.0).suffix(" %"))
                .changed()
            {
                self.config.zoom_pct = pct;
                dirty = true;
            }
        }
        if ui
            .add_enabled(self.video.is_some(), egui::Button::new(t("窗口适配画面")))
            .on_hover_text(t("把窗口收成刚好装下画面的尺寸（含顶栏、状态条、侧栏）"))
            .clicked()
        {
            self.fit_window_to_video(window);
        }
        ui.separator();
        ui.menu_button(t("画质 ▸"), |ui| {
            for (k, name) in [
                ("clear", "清晰 · 自动最高"),
                ("standard", "标准 · 1080p"),
                ("smooth", "流畅 · 720p"),
            ] {
                if ui.selectable_label(self.quality_tier() == k, name).clicked() {
                    self.set_quality(k);
                }
            }
            ui.separator();
            if ui
                .button(t("重开采集"))
                .on_hover_text(t("画面卡住 / 花屏时用：把采集卡关掉重开"))
                .clicked()
            {
                self.refresh_video();
            }
        });
        let r = ui
            .checkbox(&mut self.config.show_local_cursor, "显示本机指针")
            .on_hover_text(t("在本机画面上画一个准星，方便找被控机的指针"));
        if r.changed() {
            dirty = true;
        }
        let r = ui
            .checkbox(&mut self.config.click_fx, "点击效果")
            .on_hover_text(t("每次点击在画面上扩散一圈涟漪，确认这一下发到了被控机"));
        if r.changed() {
            dirty = true;
        }
        let r = ui
            .checkbox(&mut self.stretch, "画面拉伸铺满")
            .on_hover_text(t("不保持比例铺满窗口（画面会变形，只在比例对不上时用）"));
        if r.changed() {
            dirty = true;
        }
        ui.separator();
        let pause_label = if self.paused {
            "继续画面"
        } else {
            "暂停画面"
        };
        if ui
            .add_enabled(self.video.is_some(), egui::Button::new(pause_label))
            .on_hover_text(t("把当前这帧冻住，画面不再刷新（截图 / 讲解时用）"))
            .clicked()
        {
            self.toggle_pause();
        }
        if dirty {
            self.save_config();
        }
    }

    /// 输入：鼠标模式 + 键鼠两个开关 + 快捷热键 + 输入手感 + 本机输入不转发
    fn menu_input(&mut self, ui: &mut egui::Ui, window: &Window) {
        let mut dirty = false;
        ui.label(RichText::new(t("鼠标模式")).size(10.5).color(pal().dim));
        ui.horizontal(|ui| {
            if ui
                .selectable_label(!self.rel_mode, "绝对")
                .on_hover_text(t("指针位置直接映射到被控机（默认，日常用这个）"))
                .clicked()
                && self.rel_mode
            {
                self.exit_relative();
                let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                let _ = window.set_cursor_visible(true);
            }
            if ui
                .selectable_label(self.rel_mode, "相对")
                .on_hover_text(t("锁定本机指针只发位移（远程游戏 / 建模用），Esc 退出"))
                .clicked()
                && !self.rel_mode
            {
                self.enter_relative(window);
            }
        });
        ui.separator();
        ui.checkbox(&mut self.kbd_enabled, t("键盘透传"));
        ui.checkbox(&mut self.mouse_enabled, t("鼠标控制"));
        // 全局热键：窗口不在前台也能用 ⌘⇧V / ⌘⇧P / ⌘⇧F
        let mut gh = self.config.global_hotkeys;
        let trusted = self.hotkey_allowed();
        let r = ui
            .checkbox(&mut gh, "全局热键")
            .on_hover_text(if trusted {
                "KOU 不在前台时 ⌘⇧V 粘贴 / ⌘⇧P 暂停 / ⌘⇧F 全屏 也生效（只监听，不吞键）"
            } else {
                "需要「辅助功能」权限：勾上后会跳到系统设置，给 KOU 打勾再回来开一次"
            });
        if r.changed() {
            self.set_global_hotkeys(gh);
        }
        self.hotkey_trusted = trusted;
        ui.separator();
        ui.menu_button(t("快捷热键 ▸"), |ui| {
            for (label, expr) in [
                ("Ctrl + Alt + Del", "ctrl+alt+del"),
                ("Ctrl + Shift + Esc", "ctrl+shift+esc"),
                ("Alt + F4（关窗口）", "alt+f4"),
                ("Win + D（桌面）", "win+d"),
                ("Win + R（运行）", "win+r"),
                ("Win + L（锁屏）", "win+l"),
                ("F10（独占）", "f10"),
                ("F11（独占）", "f11"),
                ("F12（独占）", "f12"),
            ] {
                if ui.button(label).clicked() {
                    self.tap_combo(expr);
                }
            }
            ui.separator();
            ui.label(
                RichText::new(t("点一下直送被控机，本机不吃这个键"))
                    .size(10.0)
                    .color(pal().dim),
            );
        });
        ui.menu_button(t("输入手感 ▸"), |ui| {
            // 回报率：跟手程度和 USB 带宽的取舍（参考软件叫 report_frequency）
            ui.horizontal(|ui| {
                ui.label(t("回报率"));
                for hz in [60u32, 125, 250, 500, 1000] {
                    let on = self.config.mouse_hz == hz;
                    if ui
                        .selectable_label(on, format!("{hz}"))
                        .on_hover_text(match hz {
                            60 => "最省带宽，指针会有点拖",
                            125 => "默认，日常够跟手",
                            250 => "更顺，USB 负载略高",
                            500 => "接近本地手感",
                            _ => "最跟手，采集卡/被控机 HID 可能吃不下",
                        })
                        .clicked()
                        && !on
                    {
                        self.set_mouse_hz(hz);
                    }
                }
            });
            let mut g = self.config.pointer_gain;
            ui.horizontal(|ui| {
                ui.label(t("相对灵敏度"));
                if ui
                    .add(egui::Slider::new(&mut g, 0.3..=3.0).fixed_decimals(2))
                    .changed()
                {
                    self.config.pointer_gain = g;
                    dirty = true;
                }
            });
            if ui.checkbox(&mut self.config.swap_lr, t("交换左右键")).changed() {
                dirty = true;
            }
            if ui.checkbox(&mut self.config.invert_wheel, t("反转滚轮")).changed() {
                dirty = true;
            }
            let mut hold = self.key_hold_ms as i32;
            if ui
                .add(
                    egui::Slider::new(&mut hold, 5..=300)
                        .suffix(" ms")
                        .text(t("按键保持")),
                )
                .changed()
            {
                self.key_hold_ms = hold.clamp(5, 300) as u32;
                self.config.key_hold_ms = self.key_hold_ms;
                dirty = true;
            }
            ui.separator();
            if ui
                .button(t("松开所有修饰键"))
                .on_hover_text(t("按键卡住 / 大写锁死时点一次"))
                .clicked()
            {
                self.held_mods = 0;
                self.kbd.set_modifier(0xff, false);
                if let Some(service) = &self.service {
                    let p = self.kbd.packet();
                    service.send_urgent(p);
                }
            }
            ui.label(
                RichText::new(t("指针校准 X / Y 在 ⚙ 设置侧栏"))
                    .size(10.0)
                    .color(pal().dim),
            );
        });
        ui.separator();
        let off = self.input_paused();
        let label = if off {
            "恢复本机输入转发"
        } else {
            "本机输入不转发"
        };
        if ui
            .add(egui::Button::new(RichText::new(label).color(pal().bad)))
            .on_hover_text(t("本机键鼠不再发给被控机（只想看不想动的时候用，⌘⇧P）"))
            .clicked()
        {
            self.toggle_input_passthrough();
        }
        if dirty {
            self.save_config();
        }
    }

    fn menu_clip(&mut self, ui: &mut egui::Ui) {
        if ui
            .button(t("粘贴板…"))
            .on_hover_text(t("多行编辑 + 进度条 + 随时停止（长文本 / 代码片段用这个）"))
            .clicked()
        {
            self.open_paste_board();
        }
        if ui
            .button(t("发送剪贴板"))
            .on_hover_text(t("直接发此刻本机剪贴板；有 agent 就 Unicode 直输（中文/emoji 都行），没有就 HID 逐字打字（仅 ASCII）"))
            .clicked()
        {
            self.paste();
        }
        if ui
            .button(t("取回剪贴板"))
            .on_hover_text(t("读中转页里被控机粘贴上来的内容"))
            .clicked()
        {
            self.fetch_remote_clip();
        }
        ui.separator();
        if ui.button(t("中转页")).on_hover_text(t("被控机浏览器打开这个页面，可以双向传文本")).clicked() {
            let _ = std::process::Command::new("open")
                .arg(self.clip_page_url())
                .spawn();
        }
        ui.horizontal(|ui| {
            if ui
                .button(t("放进中转"))
                .on_hover_text(t("把本机剪贴板放进中转槽，被控机在 /clip 页面取走"))
                .clicked()
            {
                self.push_clip_to_bridge();
            }
            if ui
                .button(t("复制链接"))
                .on_hover_text(t("复制中转页链接，发给被控机用浏览器打开"))
                .clicked()
            {
                ui.ctx().copy_text(self.clip_page_url());
                self.toast("中转页链接已复制", pal().accent);
            }
        });
        ui.separator();
        ui.label(
            RichText::new(format!("本机剪贴板 {} 字", self.clipboard.chars().count()))
                .size(11.0)
                .color(pal().dim),
        );
        let slot = match &self.last_pull {
            Some(t) if !t.is_empty() => {
                let n = t.chars().count();
                let head: String = t.chars().take(14).collect();
                let tail = if n > 14 { "…" } else { "" };
                format!("上次取回 {n} 字：「{head}{tail}」")
            }
            Some(_) => "中转槽：空".to_string(),
            None => "还没取过".to_string(),
        };
        ui.label(RichText::new(slot).size(11.0).color(pal().dim));
        if !self.agent_online() {
            ui.label(
                RichText::new(t("中文 / emoji 直发需要 kou-agent"))
                    .size(11.0)
                    .color(pal().dim),
            );
        }
    }

    /// 设备：U 盘口（第三口）+ 被控机锁定键 + 读被控机信息
    fn menu_device(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new(t("U 盘口")).size(10.5).color(pal().dim));
        let sw = self.shared.switch();
        let (txt, col) = match sw {
            Some(s) if !s.power => ("断开（悬空，不给电）".to_string(), pal().warn),
            Some(s) if s.direction_target => (
                if s.enabled { "接在被控机".to_string() } else { "接在被控机（未使能）".to_string() },
                pal().accent,
            ),
            Some(s) => (
                if s.enabled { "接在本机".to_string() } else { "接在本机（未使能）".to_string() },
                pal().accent,
            ),
            None => ("还没读到状态".to_string(), pal().dim),
        };
        let resp = ui
            .add(
                egui::Label::new(RichText::new(format!("● {txt}")).size(11.5).color(col))
                    .sense(egui::Sense::click()),
            )
            .on_hover_text(t("点一下向卡回读一次状态"));
        if resp.clicked() {
            if let Some(svc) = &self.service {
                svc.query_switch();
            }
            self.toast("已回读 U 盘口状态", pal().accent);
        }
        if ui
            .button(t("切到本机"))
            .on_hover_text(t("把卡上的 U 盘 / 设备接到这台电脑；拷完再切给被控机"))
            .clicked()
        {
            self.set_usb_switch(SWITCH_MASTER);
        }
        if ui
            .button(t("切到被控机"))
            .on_hover_text(t("把卡上的 U 盘 / 设备接到被控机，它那边会弹出盘符"))
            .clicked()
        {
            self.set_usb_switch(SWITCH_TARGET);
        }
        if ui
            .button(t("断开（悬空）"))
            .on_hover_text(t("两边都不接，也不供电"))
            .clicked()
        {
            self.set_usb_switch(SWITCH_FLOAT);
        }
        ui.separator();
        let leds = self.shared.status();
        ui.horizontal(|ui| {
            ui.label(RichText::new(t("锁定键")).size(10.5).color(pal().dim));
            match &leds {
                Some(st) => {
                    Self::status_badge(ui, "NUM", st.num_lock());
                    Self::status_badge(ui, "CAPS", st.caps_lock());
                    Self::status_badge(ui, "SCRL", st.scroll_lock());
                }
                None => {
                    ui.label(RichText::new(t("— 未读到")).size(11.0).color(pal().dim));
                }
            }
        });
        ui.separator();
        ui.menu_button(t("指示灯 ▸"), |ui| self.menu_led(ui));
        if ui
            .button(t("复位 HID 卡"))
            .on_hover_text(t("键鼠彻底失灵（怎么按都没反应）时用：MCU 重启后自动重连"))
            .clicked()
        {
            self.reset_mcu();
        }
        let peers = self.shared.agent_info().map(|a| a.peers.len()).unwrap_or(0);
        if ui
            .add_enabled(peers > 0, egui::Button::new(t("读取被控机信息")))
            .on_hover_text(if peers > 0 {
                "OS / 版本 / 已装语言 / MAC"
            } else {
                "需要被控机先装 kou-agent（会话 ▾ 里有入口）"
            })
            .clicked()
        {
            if let Some(service) = &self.service {
                service.agent_more(serde_json::json!({"cmd": "agent", "action": "info"}));
            }
        }
        ui.label(
            RichText::new(t("验收：看 U 盘出现在哪台机器上"))
                .size(10.0)
                .color(pal().dim),
        );
    }

    /// 粘贴板面板：多行编辑 → 逐字发送，带进度与停止。
    ///
    /// 和参考软件的区别：它只能发 ASCII、固定 ~10 字/秒、停止要等下一轮；
    /// 这里跟着「按键保持」走速度，有 agent 时整段 Unicode 直输（秒发），
    /// 停止是原子开关，点完立刻生效。
    fn paste_board(&mut self, ctx: &egui::Context) {
        if !self.show_paste {
            return;
        }
        let mut do_send = false;
        let mut do_stop = false;
        let mut do_read = false;
        let mut do_close = false;
        // 不用 .open()：那个由 egui 托管的关闭按钮会在点面板里的按钮时把窗口收掉，
        // 导致进度条和「停止」一发送就看不见。这里改成面板内自己的「关闭」。
        egui::Window::new(t("粘贴板"))
            .id(egui::Id::new("kou-paste-board"))
            .order(egui::Order::Foreground)
            .resizable(true)
            .default_width(430.0)
            .default_pos(egui::pos2(
                ctx.content_rect().center().x - 215.0,
                ctx.content_rect().top() + 120.0,
            ))
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(t("敲进被控机的当前焦点窗口；先点一下那边的输入框"))
                        .size(10.5)
                        .color(pal().dim),
                );
                egui::ScrollArea::vertical()
                    .max_height(200.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.paste_text)
                                .desired_rows(8)
                                .desired_width(f32::INFINITY)
                                .hint_text("粘贴或输入要发送的文本…"),
                        );
                    });
                let total = self.paste_text.chars().count();
                let non_ascii = self.paste_text.chars().any(|c| !c.is_ascii());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{total} 字"))
                            .size(10.5)
                            .color(pal().dim),
                    );
                    if non_ascii {
                        let agent = self.agent_online();
                        ui.label(
                            RichText::new(if agent {
                                "含非 ASCII：走 agent Unicode 直输"
                            } else {
                                "含非 ASCII：没 agent 只能发 ASCII 部分"
                            })
                            .size(10.5)
                            .color(if agent { pal().accent } else { pal().warn }),
                        );
                    }
                });

                // 进度
                let job = self.paste_job.clone();
                if let Some(job) = &job {
                    let running = job.running.load(Ordering::Relaxed);
                    let done = job.done.load(Ordering::Relaxed);
                    let skipped = job.skipped.load(Ordering::Relaxed);
                    let total = job.total.load(Ordering::Relaxed);
                    ui.add(
                        egui::ProgressBar::new(job.frac())
                            .text(format!("{done}/{total} 字"))
                            .desired_width(f32::INFINITY),
                    );
                    let tail = if skipped > 0 {
                        format!("已跳过 {skipped} 个（HID 打不出来的字符）")
                    } else if running {
                        "发送中…".to_string()
                    } else if done >= total {
                        "已发送完".to_string()
                    } else {
                        "已停止".to_string()
                    };
                    ui.label(
                        RichText::new(tail)
                            .size(10.5)
                            .color(if running { pal().accent } else { pal().dim }),
                    );
                }

                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let busy = job
                        .as_ref()
                        .map(|j| j.running.load(Ordering::Relaxed))
                        .unwrap_or(false);
                    if ui
                        .add_enabled(
                            !busy && total > 0,
                            egui::Button::new(t("发送到被控机")),
                        )
                        .clicked()
                    {
                        do_send = true;
                    }
                    if ui
                        .add_enabled(busy, egui::Button::new(t("停止")))
                        .clicked()
                    {
                        do_stop = true;
                    }
                    if ui
                        .small_button(t("读剪贴板"))
                        .on_hover_text(t("用当前系统剪贴板覆盖编辑区"))
                        .clicked()
                    {
                        do_read = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("×")
                            .on_hover_text(t("关闭面板（不影响已开始的发送）"))
                            .clicked()
                        {
                            do_close = true;
                        }
                        ui.label(
                            RichText::new(format!("{} ms/字", self.key_hold_ms))
                                .size(10.0)
                                .color(pal().dim),
                        );
                    });
                });
                ui.label(
                    RichText::new(t("速度跟随「输入 ▾ → 输入手感 → 按键保持」；被控机卡就调大"))
                        .size(9.5)
                        .color(pal().dim),
                );
            });
        if do_close {
            self.show_paste = false;
        }
        if do_read {
            if let Some(t) = Self::system_clipboard_read() {
                self.paste_text = t;
            } else {
                self.toast("读不到系统剪贴板", pal().warn);
            }
        }
        if do_stop {
            if let Some(job) = &self.paste_job {
                job.stop.store(true, Ordering::Relaxed);
            }
            // 不动 self.pasting：让发送线程自己收尾（最多再等一个字），
            // 否则用户能在旧线程还在发的时候又点一次发送，两条线程同时往被控机敲字。
        }
        if do_send {
            self.show_paste = true; // 发送期间面板必须留着，否则进度和「停止」都没了
            self.begin_paste_board();
        }
        if self
            .paste_job
            .as_ref()
            .map(|j| j.running.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn open_paste_board(&mut self) {
        if self.paste_text.trim().is_empty() {
            if let Some(t) = Self::system_clipboard_read() {
                self.paste_text = t;
            }
        }
        self.show_paste = true;
    }

    /// 把编辑区内容发过去：有 agent 且含非 ASCII → 整段 Unicode 直输；
    /// 其余走 HID 逐字（进度可停）。
    fn begin_paste_board(&mut self) {
        if !self.connected() {
            self.toast("还没连上被控机", pal().warn);
            return;
        }
        let text = self.paste_text.clone();
        let n = text.chars().count();
        if n == 0 {
            return;
        }
        if Self::needs_unicode(&text) && self.agent_online() {
            if let Some(service) = &self.service {
                service.agent_more(serde_json::json!({
                    "cmd": "agent", "action": "type", "text": text
                }));
            }
            self.toast(format!("已走 Unicode 直输（{n} 字）"), pal().accent);
            return;
        }
        if self.pasting.swap(true, Ordering::Relaxed) {
            self.toast("上一次还在发，先点停止", pal().warn);
            return;
        }
        let Some(service) = &self.service else {
            self.pasting.store(false, Ordering::Relaxed);
            return;
        };
        let job = Arc::new(PasteJob::default());
        job.total.store(n, Ordering::Relaxed);
        job.running.store(true, Ordering::Relaxed);
        let tx = service.packet_tx();
        let flag = Arc::clone(&self.pasting);
        let shared = Arc::clone(&self.shared);
        let hold = self.key_hold_ms.clamp(5, 300) as u64;
        let j = Arc::clone(&job);
        std::thread::spawn(move || {
            for ch in text.chars() {
                if j.stop.load(Ordering::Relaxed) {
                    break;
                }
                match char_usage(ch) {
                    Some((hid, shift)) => {
                        let mods = if shift { MOD_LSHIFT } else { 0 };
                        let ok = tx
                            .send_timeout(keyboard_packet(mods, &[hid]), Duration::from_millis(200))
                            && {
                                std::thread::sleep(Duration::from_millis(hold));
                                tx.send_timeout(keyboard_packet(0, &[]), Duration::from_millis(200))
                            };
                        if !ok {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(12));
                    }
                    None => {
                        j.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                j.done.fetch_add(1, Ordering::Relaxed);
            }
            j.running.store(false, Ordering::Relaxed);
            flag.store(false, Ordering::Relaxed);
            let done = j.done.load(Ordering::Relaxed);
            let skipped = j.skipped.load(Ordering::Relaxed);
            let total = j.total.load(Ordering::Relaxed);
            if done < total {
                shared.log(format!(
                    "粘贴板：已停止，发出 {done}/{total} 个字符，跳过 {skipped} 个"
                ));
            } else {
                shared.log(format!("粘贴板：已发送 {done} 个字符，跳过 {skipped} 个"));
            }
        });
        self.paste_job = Some(job);
    }

    /// 画面上浮一张上手提示（可关；关了写进 config，随时能从 ⚙ 打开）
    fn tip_overlay(&mut self, ctx: &egui::Context) {
        if !self.tip_open || self.immersive || self.fullscreen {
            return;
        }
        let mut close = false;
        let mut never = false;
        egui::Area::new(egui::Id::new("kou-tips"))
            .anchor(egui::Align2::LEFT_BOTTOM, [16.0, -34.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(330.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(t("上手三步"))
                                    .size(12.0)
                                    .strong()
                                    .color(pal().text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .small_button(t("×"))
                                        .on_hover_text(t("收起（下次启动还会出来）"))
                                        .clicked()
                                    {
                                        close = true;
                                    }
                                },
                            );
                        });
                        for (i, line) in [
                            t("1  顶栏「连接」——插上卡就能看到画面"),
                            t("2  鼠标进画面即可控；⌘⇧P 暂停转发，本机键鼠就正常用了"),
                            t("3  ⌘⇧F 全屏、⌘⇧S 截图、⌘⇧R 录制；设备 ▾ 里切 U 盘口"),
                        ]
                        .iter()
                        .enumerate()
                        {
                            ui.label(
                                RichText::new(*line)
                                    .size(11.0)
                                    .color(if i == 0 { pal().text } else { pal().dim }),
                            );
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.small_button(t("知道了")).clicked() {
                                close = true;
                            }
                            if ui
                                .small_button(t("不再提示"))
                                .on_hover_text(t("以后启动不再弹，可从 ⚙ 侧栏「启动时显示上手提示」打开"))
                                .clicked()
                            {
                                never = true;
                            }
                        });
                    });
            });
        if never {
            self.config.show_tips = false;
            self.save_config();
            self.tip_open = false;
        } else if close {
            self.tip_open = false;
        }
    }

    /// 指示灯：写 WS2812B 颜色（老固件手写可见，web 版固件自动状态色会覆盖）
    fn menu_led(&mut self, ui: &mut egui::Ui) {
        let auto = self.shared.status().map(|s| s.led_auto).unwrap_or(true);
        ui.label(
            RichText::new(if auto {
                "固件当前：自动（状态色）"
            } else {
                "固件当前：手动"
            })
            .size(10.0)
            .color(pal().dim),
        );
        const PRESETS: [(&str, [u8; 3]); 8] = [
            ("关", [0, 0, 0]),
            ("白", [255, 255, 255]),
            ("暖", [255, 168, 72]),
            ("红", [255, 0, 0]),
            ("绿", [0, 255, 64]),
            ("青", [0, 200, 255]),
            ("蓝", [24, 96, 255]),
            ("紫", [180, 0, 255]),
        ];
        ui.horizontal(|ui| {
            for (name, rgb) in PRESETS {
                let mut text = RichText::new(name).size(10.5);
                if rgb == [0, 0, 0] {
                    text = text.color(pal().dim);
                }
                if ui
                    .add(egui::Button::new(text).min_size(egui::vec2(26.0, 20.0)))
                    .on_hover_text(format!("写 RGB({},{},{})", rgb[0], rgb[1], rgb[2]))
                    .clicked()
                {
                    self.write_led(rgb);
                }
            }
        });
        ui.separator();
        let mut rgb = self.led_rgb;
        let mut changed = false;
        for (label, i) in [("R", 0usize), ("G", 1), ("B", 2)] {
            let mut v = rgb[i] as i32;
            if ui
                .add(egui::Slider::new(&mut v, 0..=255).text(label))
                .changed()
            {
                rgb[i] = v.clamp(0, 255) as u8;
                changed = true;
            }
        }
        self.led_rgb = rgb;
        if changed {
            // 拖动时实时下发，松手即停；报文很轻，不会挤占键鼠
            self.write_led_silent(rgb);
        }
        ui.horizontal(|ui| {
            if ui.button(t("写入")).clicked() {
                self.write_led(rgb);
            }
            if ui
                .button(t("预览色块"))
                .on_hover_text(t("把当前 RGB 画成一个小色块，确认三个通道没搞反"))
                .clicked()
            {
                self.toast(
                    format!("RGB({},{},{})", rgb[0], rgb[1], rgb[2]),
                    Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                );
            }
        });
        ui.label(
            RichText::new(t("本机 web 版固件自动模式会覆盖手写色，仅老固件可见"))
                .size(9.5)
                .color(pal().dim),
        );
    }

    fn write_led(&mut self, rgb: [u8; 3]) {
        self.led_rgb = rgb;
        self.write_led_silent(rgb);
        self.toast(
            format!("指示灯 RGB({},{},{})", rgb[0], rgb[1], rgb[2]),
            pal().accent,
        );
    }

    fn write_led_silent(&self, rgb: [u8; 3]) {
        if let Some(svc) = &self.service {
            svc.send(rgb_packet(rgb[0], rgb[1], rgb[2]));
        }
    }

    fn set_usb_switch(&mut self, sub: u8) {
        let Some(svc) = &self.service else {
            self.toast("还没连上卡", pal().warn);
            return;
        };
        svc.send_urgent(switch_packet(sub));
        self.switch_after = Some(Instant::now());
        let what = match sub {
            SWITCH_MASTER => "切到本机（键鼠不再到被控机）",
            SWITCH_TARGET => "切到被控机（那边可能弹 U 盘提示，忽略即可）",
            SWITCH_FLOAT => "断开（悬空）",
            _ => "切换",
        };
        self.toast(format!("U 盘口：{what}"), pal().accent);
    }

    /// 切换后延迟回读状态（固件要几十毫秒才动作完）。
    fn poll_switch_check(&mut self) {
        let Some(t) = self.switch_after else { return };
        if t.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.switch_after = None;
        if let Some(svc) = &self.service {
            svc.query_switch();
        }
    }

    /// 会话：聊天 / 终端 / 文件（都要 agent）+ 最近一条 + 安装入口
    fn menu_session(&mut self, ui: &mut egui::Ui) {
        let ag = self.shared.agent_info();
        let peers = ag.as_ref().map(|a| a.peers.len()).unwrap_or(0);
        let ready = peers > 0;
        if ui
            .add_enabled(ready, egui::Button::new(t("聊天…")))
            .clicked()
        {
            self.show_chat = true;
        }
        if ui
            .add_enabled(ready, egui::Button::new(t("终端…")))
            .clicked()
        {
            self.show_term = true;
        }
        if ui
            .add_enabled(ready, egui::Button::new(t("文件传输…")))
            .clicked()
        {
            self.show_files = true;
            let p = self.fs_path.clone();
            self.fs_request_dir(&p);
        }
        if let Some(a) = ag.as_ref() {
            if let Some(c) = a.chat.last() {
                ui.separator();
                ui.label(RichText::new(t("最近")).size(10.0).color(pal().dim));
                let who = if c.from_target { "被控机" } else { "我" };
                ui.label(
                    RichText::new(format!("{who}：{}", c.text))
                        .size(10.5)
                        .color(pal().text),
                );
            }
        }
        if !ready {
            ui.separator();
            ui.label(
                RichText::new(t("被控机 agent 未连接"))
                    .size(10.5)
                    .color(pal().warn),
            );
            let cmd = self.agent_bootstrap_cmd();
            ui.horizontal(|ui| {
                if ui
                    .button(t("复制安装命令"))
                    .on_hover_text(t("复制一行 PowerShell 命令，在被控机里粘贴回车即可"))
                    .clicked()
                {
                    ui.ctx().copy_text(cmd.clone());
                    self.toast("安装命令已复制，到被控机里粘贴回车", pal().accent);
                }
                if ui
                    .button(t("直接敲过去"))
                    .on_hover_text(t("把这条命令逐字打进被控机（需要先点一下被控机的 PowerShell 窗口）"))
                    .clicked()
                {
                    self.type_text_hid(cmd.clone(), true);
                }
            });
            ui.label(
                RichText::new(format!("或浏览器打开 {}", self.agent_download_url()))
                    .size(10.0)
                    .color(pal().dim),
            );
        }
    }

    /// 录制：录 / 停 + 截图 + 录制参数 + 打开目录
    fn menu_record(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        let rec = self.is_recording();
        let label = if rec {
            format!("停止录制  {}", self.record_elapsed_text())
        } else {
            "开始录制  ⌘⇧R".to_string()
        };
        let btn = if rec {
            egui::Button::new(RichText::new(label).color(pal().bad).strong())
        } else {
            egui::Button::new(label)
        };
        if ui
            .add_enabled(self.video.is_some(), btn)
            .on_hover_text(t("录制成 MP4（⌘⇧R）"))
            .clicked()
        {
            self.toggle_recording();
        }
        if ui
            .add_enabled(self.video.is_some(), egui::Button::new(t("截图  ⌘⇧S")))
            .on_hover_text(t("截当前画面存 PNG（⌘⇧S）"))
            .clicked()
        {
            self.take_shot();
        }
        ui.separator();
        ui.menu_button(t("录制质量 ▸"), |ui| {
            const PRESETS: [(&str, &str, u32, u32); 3] = [
                ("高质量", "high", 60, 30),
                ("标准", "standard", 30, 12),
                ("省空间", "small", 30, 6),
            ];
            for (name, key, fps, mbps) in PRESETS {
                let on = self.config.record_quality == key;
                let text = format!("{}{}", if on { "● " } else { "   " }, name);
                if ui
                    .add(egui::Button::new(text).selected(on))
                    .on_hover_text(format!("{fps} fps · {mbps} Mbps"))
                    .clicked()
                {
                    self.config.record_quality = key.into();
                    self.config.record_fps = fps;
                    self.config.record_mbps = mbps;
                    dirty = true;
                    self.toast(format!("录制质量 {name}：{fps} fps · {mbps} Mbps"), pal().accent);
                    ui.close();
                }
            }
            let custom = self.config.record_quality == "custom";
            ui.label(
                RichText::new(if custom {
                    "当前：自定义（滑块调过）"
                } else {
                    "选档会同时改帧率和码率"
                })
                .size(9.5)
                .color(pal().dim),
            );
        });
        ui.menu_button(t("录制参数 ▸"), |ui| {
            let mut fps = self.config.record_fps as i32;
            if ui
                .add(egui::Slider::new(&mut fps, 10..=60).suffix(" fps").text(t("帧率")))
                .changed()
            {
                self.config.record_fps = fps.clamp(10, 60) as u32;
                self.config.record_quality = "custom".into();
                dirty = true;
            }
            let mut mbps = self.config.record_mbps as i32;
            if ui
                .add(
                    egui::Slider::new(&mut mbps, 2..=50)
                        .suffix(" Mbps")
                        .text(t("码率")),
                )
                .changed()
            {
                self.config.record_mbps = mbps.clamp(2, 50) as u32;
                self.config.record_quality = "custom".into();
                dirty = true;
            }
            if ui
                .checkbox(&mut self.config.record_audio, "同时录声音")
                .changed()
            {
                dirty = true;
            }
        });
        ui.separator();
        if ui
            .button(t("打开保存目录"))
            .on_hover_text(t("在访达里打开录制 / 截图所在目录"))
            .clicked()
        {
            let dir = self.config.record_dir.clone();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::process::Command::new("open").arg(&dir).spawn();
        }
        ui.label(
            RichText::new(if rec { "正在录制" } else { "未在录制" })
                .size(10.0)
                .color(if rec { pal().bad } else { pal().dim }),
        );
        if dirty {
            self.save_config();
        }
    }

    /// 聊天 / 终端 / 文件三个面板（都挂在窗口上，不挤占画面）
    fn agent_windows(&mut self, ctx: &egui::Context) {
        if !(self.show_chat || self.show_term || self.show_files) {
            return;
        }
        let ag = self.shared.agent_info();
        let ready = ag.as_ref().map(|a| a.peers.len()).unwrap_or(0) > 0;

        if self.show_chat {
            let mut open = true;
            egui::Window::new("聊天")
                .open(&mut open)
                .resizable(true)
                .default_pos([60.0, 110.0])
                .default_size([420.0, 380.0])
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .min_scrolled_height(150.0)
                        .max_height(280.0)
                        .show(ui, |ui| {
                            if let Some(a) = ag.as_ref() {
                                for c in a.chat.iter() {
                                    let (who, color) = if c.from_target {
                                        ("被控机", pal().accent)
                                    } else {
                                        ("我", pal().text)
                                    };
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new(format!("{who}：")).size(11.0).color(color).strong());
                                        ui.label(RichText::new(&c.text).size(11.0).color(pal().text));
                                    });
                                }
                            }
                        });
                    ui.separator();
                    ui.horizontal(|ui| {
                        let hint = "输入消息，回车发送（被控机终端窗口会打印出来）";
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.chat_input)
                                .hint_text(hint)
                                .desired_width(300.0),
                        );
                        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (ui.button(t("发送")).clicked() || enter) && !self.chat_input.trim().is_empty() {
                            let text = self.chat_input.trim().to_string();
                            if let Some(service) = &self.service {
                                service.agent_more(serde_json::json!({"cmd": "agent", "action": "chat", "text": text}));
                            }
                            self.chat_input.clear();
                            if enter {
                                edit.request_focus();
                            }
                        }
                    });
                });
            self.show_chat = open;
        }

        if self.show_term {
            let mut open = true;
            egui::Window::new("终端（被控机）")
                .open(&mut open)
                .resizable(true)
                .default_pos([430.0, 90.0])
                .default_size([620.0, 420.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t("在被控机上执行命令")).size(11.0).color(pal().dim));
                        if ui.small_button(t("清空")).clicked() {
                            if let Some(service) = &self.service {
                                service.agent_more(serde_json::json!({"cmd": "agent", "action": "shell_clear"}));
                            }
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .min_scrolled_height(200.0)
                        .max_height(280.0)
                        .show(ui, |ui| {
                            let lines = ag.as_ref().map(|a| a.shell.clone()).unwrap_or_default();
                            if lines.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "（空）被控机 agent 需要加 --allow-shell 启动才允许执行命令",
                                    )
                                    .size(10.5)
                                    .color(pal().dim),
                                );
                            }
                            for l in lines.iter() {
                                let color = if l.starts_with('>') {
                                    pal().accent
                                } else if l.starts_with('！') || l.starts_with("— ") {
                                    pal().warn
                                } else {
                                    pal().text
                                };
                                ui.label(
                                    RichText::new(l).size(11.0).color(color).monospace(),
                                );
                            }
                        });
                    ui.separator();
                    ui.horizontal(|ui| {
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.shell_input)
                                .hint_text("例如 ipconfig / dir / systeminfo（回车执行）")
                                .desired_width(460.0)
                                .font(egui::TextStyle::Monospace),
                        );
                        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (ui.add_enabled(ready, egui::Button::new(t("执行"))).clicked() || enter)
                            && !self.shell_input.trim().is_empty()
                        {
                            let cmd = self.shell_input.trim().to_string();
                            if let Some(service) = &self.service {
                                service.agent_more(serde_json::json!({"cmd": "agent", "action": "shell", "cmdline": cmd}));
                            }
                            self.shell_input.clear();
                            if enter {
                                edit.request_focus();
                            }
                        }
                    });
                });
            self.show_term = open;
        }

        if self.show_files {
            let mut open = true;
            egui::Window::new("文件传输")
                .open(&mut open)
                .resizable(true)
                .default_pos([40.0, 300.0])
                .default_size([780.0, 600.0])
                .show(ctx, |ui| {
                    self.file_panel(ui, ready, ag.as_ref());
                });
            self.show_files = open;
        }
    }

    // ================= 文件传输（照 RustDesk 的双栏 + 任务队列） =================

    fn file_panel(&mut self, ui: &mut egui::Ui, ready: bool, ag: Option<&crate::usb::AgentState>) {
        // 任务进度：后台线程发完一块就往这里塞一条
        while let Ok(m) = self.fs_job_rx.try_recv() {
            if let Some(j) = self.fs_jobs.iter_mut().find(|j| j.id == m.id) {
                j.done = m.done;
                j.total = m.total.max(1);
                j.state = m.state;
                if m.state == JobState::Verifying {
                    j.verify_at = Some(std::time::Instant::now());
                }
                if !m.err.is_empty() {
                    j.err = m.err;
                }
            }
            if m.state == JobState::Verifying {
                // 校验探针在飞：占住闸门，别让下一个文件插进来
                self.fs_verifying = Some(m.id);
            }
        }

        // 同名覆盖确认
        if let Some((names, files)) = self.fs_confirm.clone() {
            let mut go = false;
            let mut never = false;
            let mut no = false;
            egui::Window::new("同名文件已存在")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    let mut text = String::from("被控机当前目录已有同名文件：\n");
                    for n in names.iter().take(6) {
                        text.push_str(&format!("  {n}\n"));
                    }
                    if names.len() > 6 {
                        text.push_str(&format!("  …… 等 {} 个\n", names.len()));
                    }
                    text.push_str("\n继续发送会覆盖它们。");
                    ui.label(RichText::new(text).size(11.0).color(pal().text));
                    ui.horizontal(|ui| {
                        if ui.button(t("覆盖发送")).clicked() {
                            go = true;
                        }
                        if ui.button(t("以后不再提醒")).clicked() {
                            never = true;
                        }
                        if ui.button(t("取消")).clicked() {
                            no = true;
                        }
                    });
                });
            if go || never {
                if never {
                    self.config.fs_overwrite = true;
                    self.config.save();
                }
                self.fs_confirm = None;
                let dest = self.fs_path.clone();
                self.fs_start_jobs(files, &dest);
            } else if no {
                self.fs_confirm = None;
                self.toast("已取消发送".to_string(), pal().dim);
            }
        }

        // 每帧推进发送队列（探针回来就接着发下一段）
        self.fs_pump(ag);

        // 第一次打开：先把本机目录和远端目录都拉一遍
        if !self.fs_asked && ready {
            self.fs_asked = true;
            if self.fs_local_path.is_empty() {
                self.fs_local_path = std::env::var("HOME").unwrap_or_else(|_| "/".into());
            }
            self.fs_refresh_local();
            let p = self.fs_path.clone();
            self.fs_request_dir(&p);
        }

        if !self.fs_autosend.is_empty() {
            if self.fs_asked && ready && !self.fs_path.is_empty() {
                let files = std::mem::take(&mut self.fs_autosend);
                log::info!("命令行直发 {} 个文件到 {}", files.len(), self.fs_path);
                self.fs_enqueue(files);
            } else {
                log::info!(
                    "命令行直发排队中：asked={} ready={} path={}",
                    self.fs_asked, ready, self.fs_path
                );
            }
        }

        // 远端目录回包同步（按 id 判新旧）
        if let Some(ls) = ag.and_then(|a| a.ls.clone()) {
            if ls.id != self.fs_loaded_id {
                self.fs_loaded_id = ls.id;
                self.fs_path = ls.path.clone();
                self.fs_path_edit = ls.path.clone();
                self.fs_err = ls.err.clone();
                self.fs_list = Some(ls);
            }
        }

        // 拖进来的文件直接进待发清单
        let dropped = ui.ctx().input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            let p = f.path().to_path_buf();
            if !p.as_os_str().is_empty() {
                if p.is_dir() {
                    let mut got = Vec::new();
                    collect_files(&p, &mut got, 0);
                    for g in got {
                        if !self.fs_pending.contains(&g) {
                            self.fs_pending.push(g);
                        }
                    }
                } else if !self.fs_pending.contains(&p) {
                    self.fs_pending.push(p);
                }
            }
        }

        egui::ScrollArea::vertical()
            .id_salt("kou-fs-body")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.file_panel_body(ui, ready, ag);
            });
    }

    /// 文件传输面板主体（双栏 + 待发 + 任务队列），放在滚动区里，窗口再小也不溢出。
    fn file_panel_body(&mut self, ui: &mut egui::Ui, ready: bool, ag: Option<&crate::usb::AgentState>) {
        let mut lpath = self.fs_local_path.clone();
        let lentries = self.fs_local_entries.clone();
        let mut lsel = self.fs_local_sel.clone();
        let rpath = self.fs_path.clone();
        let rentries = self.fs_list.as_ref().map(|l| l.entries.clone()).unwrap_or_default();
        let mut rsel = self.fs_sel.clone();
        let mut newdir = self.fs_newdir.clone();
        let mut lfilter = self.fs_local_filter.clone();
        let mut rfilter = self.fs_remote_filter.clone();
        let mut rename_buf = self.fs_rename.as_ref().map(|r| r.1.clone()).unwrap_or_default();
        let renaming = self.fs_rename.as_ref().map(|r| r.0.clone());
        let rerr = self.fs_err.clone();

        // 动作收集（闭包里只写这些局部变量，出来再动手，避免借用打架）
        let mut go_local: Option<String> = None;
        let mut refresh_local = false;
        let mut go_remote: Option<String> = None;
        let mut send_one: Option<String> = None;
        let mut take_one: Option<String> = None;
        let mut del_one: Option<String> = None;
        let mut rename_start: Option<String> = None;
        let mut rename_ok = false;
        let mut rename_cancel = false;
        let mut mkdir: Option<String> = None;
        let mut pick_files = false;
        let mut pick_dir = false;
        let mut send_pending = false;
        let mut clear_pending = false;
        let mut drop_pending: Option<usize> = None;
        let mut cancel_job: Option<u64> = None;
        let mut clear_jobs = false;
        let mut save_file: Option<String> = None;

        // —— 这一栏到底是谁家的目录：agent 不在画面那台机器上时必须说清楚 ——
        match ag.and_then(|a| a.peers.first()) {
            Some(p) => {
                let loopback = p.addr.starts_with("127.0.0.1")
                    || p.addr.starts_with("localhost")
                    || p.addr == "::1";
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("文件通道：{} · {} · {}", p.name, p.os, p.addr))
                            .size(9.5)
                            .color(if loopback { pal().warn } else { pal().dim }),
                    );
                    if loopback {
                        ui.label(
                            RichText::new(t("回环地址＝主控本机，不是画面里的那台机器"))
                                .size(9.5)
                                .color(pal().warn),
                        );
                    }
                });
            }
            None => {
                ui.label(
                    RichText::new(t("文件通道：未连上 agent（被控机上要先跑 kou-agent）"))
                        .size(9.5)
                        .color(pal().warn),
                );
            }
        }

        ui.columns(2, |cols| {
            // —— 左：本机 ——
            let ui = &mut cols[0];
            ui.horizontal(|ui| {
                ui.label(RichText::new(t("本机")).size(11.0).color(pal().text).strong());
                let parent = parent_of(&lpath);
                if ui.add_enabled(parent.is_some(), egui::Button::new(t("上级"))).clicked() {
                    if let Some(p) = parent {
                        go_local = Some(p);
                    }
                }
                if ui.button(t("刷新")).clicked() {
                    refresh_local = true;
                }
            });
            ui.label(RichText::new(&lpath).size(9.5).color(pal().dim));
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut lfilter)
                        .hint_text("搜索文件名…")
                        .desired_width(140.0),
                );
                if !lfilter.is_empty() && ui.small_button(t("×")).clicked() {
                    lfilter.clear();
                }
            });
            let lq = lfilter.trim().to_lowercase();
            egui::ScrollArea::vertical()
                .id_salt("kou-fs-local-list")
                .max_height(160.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, dir, size) in &lentries {
                        if !lq.is_empty() && !name.to_lowercase().contains(&lq) {
                            continue;
                        }
                        let text = if *dir {
                            format!("{name}/")
                        } else {
                            format!("{name}   {}", human_size(*size))
                        };
                        let sel = lsel.as_deref() == Some(name.as_str());
                        let r = ui.selectable_label(
                            sel,
                            RichText::new(text).size(11.0).color(if *dir { pal().accent } else { pal().text }),
                        );
                        if r.clicked() {
                            lsel = Some(name.clone());
                        }
                        if r.double_clicked() {
                            if *dir {
                                go_local = Some(join_local(&lpath, name));
                            } else {
                                lsel = Some(name.clone());
                            }
                        }
                    }
                    if !lq.is_empty() && !lentries.iter().any(|(n, _, _)| n.to_lowercase().contains(&lq)) {
                        ui.label(RichText::new(t("没有匹配项")).size(10.0).color(pal().dim));
                    }
                });
            ui.horizontal(|ui| {
                let sel_is_file = lsel
                    .as_ref()
                    .map(|n| lentries.iter().any(|(e, d, _)| e == n && !d))
                    .unwrap_or(false);
                if ui
                    .add_enabled(ready && sel_is_file, egui::Button::new(t("发送 →")))
                    .clicked()
                {
                    if let Some(n) = &lsel {
                        send_one = Some(n.clone());
                    }
                }
                if ui.button(t("选择文件…")).clicked() {
                    pick_files = true;
                }
                if ui.button(t("选文件夹…")).clicked() {
                    pick_dir = true;
                }
            });

            // —— 右：被控机 ——
            let ui = &mut cols[1];
            ui.horizontal(|ui| {
                ui.label(RichText::new(t("被控机")).size(11.0).color(pal().text).strong());
                let parent = self_parent(&rpath);
                if ui.add_enabled(parent.is_some(), egui::Button::new(t("上级"))).clicked() {
                    if let Some(p) = parent {
                        go_remote = Some(p);
                    }
                }
                if ui.button(t("刷新")).clicked() {
                    go_remote = Some(rpath.clone());
                }
            });
            ui.label(RichText::new(&rpath).size(9.5).color(pal().dim));
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut rfilter)
                        .hint_text("搜索文件名…")
                        .desired_width(140.0),
                );
                if !rfilter.is_empty() && ui.small_button(t("×")).clicked() {
                    rfilter.clear();
                }
            });
            let rq = rfilter.trim().to_lowercase();
            if let Some(e) = &rerr {
                ui.label(RichText::new(e).size(9.5).color(pal().warn));
            }
            egui::ScrollArea::vertical()
                .id_salt("kou-fs-remote-list")
                .max_height(160.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if rentries.is_empty() && rerr.is_none() {
                        ui.label(RichText::new(t("空目录（或还没连上被控机）")).size(10.0).color(pal().dim));
                    }
                    for ent in &rentries {
                        if !rq.is_empty() && !ent.name.to_lowercase().contains(&rq) {
                            continue;
                        }
                        let text = if ent.dir {
                            format!("{}/", ent.name)
                        } else {
                            format!("{}   {}", ent.name, human_size(ent.size))
                        };
                        let sel = rsel.as_deref() == Some(ent.name.as_str());
                        let r = ui.selectable_label(
                            sel,
                            RichText::new(text).size(11.0).color(if ent.dir { pal().accent } else { pal().text }),
                        );
                        if r.clicked() {
                            rsel = Some(ent.name.clone());
                        }
                        if r.double_clicked() {
                            if ent.dir {
                                go_remote = Some(remote_join(&rpath, &ent.name));
                            } else {
                                take_one = Some(ent.name.clone());
                            }
                        }
                    }
                    if !rq.is_empty() && !rentries.iter().any(|e| e.name.to_lowercase().contains(&rq)) {
                        ui.label(RichText::new(t("没有匹配项")).size(10.0).color(pal().dim));
                    }
                });
            ui.horizontal(|ui| {
                let sel = rsel.clone();
                let is_dir = sel
                    .as_ref()
                    .map(|n| rentries.iter().any(|e| &e.name == n && e.dir))
                    .unwrap_or(false);
                if ui
                    .add_enabled(ready && sel.is_some() && !is_dir, egui::Button::new(t("← 取回")))
                    .clicked()
                {
                    take_one = sel.clone();
                }
                if ui
                    .add_enabled(ready && sel.is_some(), egui::Button::new(t("删除")))
                    .on_hover_text(t("文件直接删；目录只能删空的"))
                    .clicked()
                {
                    del_one = sel.clone();
                }
                if ui
                    .add_enabled(ready && sel.is_some(), egui::Button::new(t("改名")))
                    .clicked()
                {
                    rename_start = sel.clone();
                }
            });
        });

        // 改名输入（单独一行，避免挤在双栏里）
        if let Some(old) = &renaming {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("改名 {old} →")).size(10.5).color(pal().text));
                ui.add(
                    egui::TextEdit::singleline(&mut rename_buf)
                        .desired_width(180.0)
                        .hint_text("新名字"),
                );
                if ui.button(t("确定")).clicked() {
                    rename_ok = true;
                }
                if ui.button(t("取消")).clicked() {
                    rename_cancel = true;
                }
            });
        }

        // 新建文件夹
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut newdir)
                    .hint_text("在被控机当前目录新建文件夹")
                    .desired_width(180.0),
            );
            let name = newdir.trim().to_string();
            if ui
                .add_enabled(ready && !name.is_empty(), egui::Button::new(t("新建")))
                .clicked()
            {
                mkdir = Some(name);
            }
        });

        // —— 待发清单 ——
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new(t("待发")).size(11.0).color(pal().text).strong());
            if self.fs_pending.is_empty() {
                ui.label(
                    RichText::new(t("把文件拖进窗口，或点左边「选择文件…」"))
                        .size(10.0)
                        .color(pal().dim),
                );
            } else {
                let total: u64 = self
                    .fs_pending
                    .iter()
                    .filter_map(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len())
                    .sum();
                ui.label(
                    RichText::new(format!("{} 个（{}）", self.fs_pending.len(), human_size(total)))
                        .size(10.5)
                        .color(pal().text),
                );
                if ui.add_enabled(ready, egui::Button::new(t("发送全部 →"))).clicked() {
                    send_pending = true;
                }
                if ui.button(t("清空")).clicked() {
                    clear_pending = true;
                }
            }
        });
        if !self.fs_pending.is_empty() {
            egui::ScrollArea::horizontal()
                .id_salt("kou-fs-pending")
                .max_height(24.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (i, p) in self.fs_pending.iter().enumerate() {
                            let name = p
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_default();
                            if ui.small_button(format!("{name} ×")).clicked() {
                                drop_pending = Some(i);
                            }
                        }
                    });
                });
        }

        // —— 任务队列 ——
        if !self.fs_jobs.is_empty() {
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new(t("传输")).size(11.0).color(pal().text).strong());
                if !self.fs_queue.is_empty() {
                    ui.label(
                        RichText::new(format!("排队 {}", self.fs_queue.len()))
                            .size(10.0)
                            .color(pal().dim),
                    );
                }
                if ui.small_button(t("清除已完成")).clicked() {
                    clear_jobs = true;
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("kou-fs-jobs")
                .max_height(90.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for j in self.fs_jobs.iter() {
                        ui.horizontal(|ui| {
                            let frac = if j.total == 0 { 0.0 } else { j.done as f32 / j.total as f32 };
                            let secs = j.started.elapsed().as_secs_f64().max(0.05);
                            let speed = j.done as f64 / secs;
                            let label = match j.state {
                                JobState::Probing => format!("{}  检测续传点…", j.name),
                                JobState::Running => format!(
                                    "{}  {} / {}  {}/s",
                                    j.name,
                                    human_size(j.done),
                                    human_size(j.total),
                                    human_size(speed as u64)
                                ),
                                JobState::Verifying => format!("{}  等待被控机确认…", j.name),
                                JobState::Done => format!("{}  完成（已确认 {}）", j.name, human_size(j.total)),
                                JobState::Cancelled => format!("{}  已取消", j.name),
                                JobState::Failed => format!("{}  失败：{}", j.name, j.err),
                            };
                            let color = match j.state {
                                JobState::Probing => pal().dim,
                                JobState::Running => pal().text,
                                JobState::Verifying => pal().accent,
                                JobState::Done => pal().accent,
                                _ => pal().warn,
                            };
                            ui.add(
                                egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                                    .desired_width(150.0)
                                    .text(RichText::new(label).size(9.5).color(color)),
                            );
                            if matches!(j.state, JobState::Running | JobState::Probing)
                                && ui.small_button(t("取消")).clicked()
                            {
                                cancel_job = Some(j.id);
                            }
                        });
                    }
                });
        }

        // —— 接收进度 / 另存为 ——
        if let Some((name, got, total)) = ag.and_then(|a| a.rx.clone()) {
            let frac = if total == 0 { 0.0 } else { got as f32 / total as f32 };
            ui.horizontal(|ui| {
                ui.add(
                    egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                        .desired_width(200.0)
                        .text(RichText::new(format!("接收 {name}")).size(9.5)),
                );
                ui.label(RichText::new(format!("{got}/{total} 片")).size(9.5).color(pal().dim));
            });
        }
        if let Some((name, bytes)) = ag.and_then(|a| a.file.clone()) {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("已收齐：{name}（{}）", human_size(bytes)))
                        .size(10.5)
                        .color(pal().accent),
                );
                if ui.button(t("另存为…")).clicked() {
                    save_file = Some(name.clone());
                }
            });
        }

        ui.label(
            RichText::new(t("被控机 agent 需要 --allow-fs 才能浏览目录和收发文件；拖动本机文件到窗口可直接入队"))
                .size(9.5)
                .color(pal().dim),
        );

        // ================= 执行动作 =================
        // 把 self 的局部快照写回（先在闭包里改的）
        self.fs_local_sel = lsel;
        self.fs_sel = rsel;
        self.fs_newdir = newdir;
        self.fs_local_filter = lfilter;
        self.fs_remote_filter = rfilter;

        if let Some(p) = go_local {
            self.fs_local_path = p;
            self.fs_refresh_local();
        } else if refresh_local {
            self.fs_refresh_local();
        }
        if let Some(n) = send_one {
            let p = std::path::PathBuf::from(join_local(&lpath, &n));
            self.fs_enqueue(vec![p]);
        }
        if pick_files {
            if let Some(paths) = rfd::FileDialog::new().pick_files() {
                for p in paths {
                    if !self.fs_pending.contains(&p) {
                        self.fs_pending.push(p);
                    }
                }
            }
        }
        if pick_dir {
            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                let mut got = Vec::new();
                collect_files(&dir, &mut got, 0);
                let n = got.len();
                for p in got {
                    if !self.fs_pending.contains(&p) {
                        self.fs_pending.push(p);
                    }
                }
                self.toast(format!("从文件夹收了 {n} 个文件"), pal().accent);
            }
        }
        if send_pending {
            let files = self.fs_pending.clone();
            self.fs_pending.clear();
            self.fs_enqueue(files);
        }
        if clear_pending {
            self.fs_pending.clear();
        }
        if let Some(i) = drop_pending {
            if i < self.fs_pending.len() {
                self.fs_pending.remove(i);
            }
        }
        if let Some(p) = go_remote {
            self.fs_request_dir(&p);
        }
        if let Some(n) = take_one {
            let full = remote_join(&self.fs_path, &n);
            if let Some(service) = &self.service {
                service.agent_more(serde_json::json!({
                    "cmd": "agent", "action": "file_get", "name": full
                }));
            }
            self.toast(format!("正在取回 {n}"), pal().accent);
        }
        if let Some(n) = del_one {
            let full = remote_join(&self.fs_path, &n);
            if let Some(service) = &self.service {
                service.agent_more(serde_json::json!({
                    "cmd": "agent", "action": "rm", "path": full
                }));
            }
            self.toast(format!("已请求删除 {n}"), pal().warn);
            let p = self.fs_path.clone();
            self.fs_request_dir(&p);
        }
        if let Some(old) = rename_start {
            self.fs_rename = Some((old.clone(), old));
        }
        if rename_ok {
            if let Some((old, _)) = self.fs_rename.clone() {
                let full = remote_join(&self.fs_path, &old);
                if let Some(service) = &self.service {
                    service.agent_more(serde_json::json!({
                        "cmd": "agent", "action": "rename",
                        "path": full, "new_name": rename_buf.trim()
                    }));
                }
                let p = self.fs_path.clone();
                self.fs_request_dir(&p);
            }
            self.fs_rename = None;
        } else if rename_cancel {
            self.fs_rename = None;
        }
        if let Some(n) = mkdir {
            let parent = self.fs_path.clone();
            if let Some(service) = &self.service {
                service.agent_more(serde_json::json!({
                    "cmd": "agent", "action": "mkdir", "path": parent, "name": n
                }));
            }
            let p = self.fs_path.clone();
            self.fs_request_dir(&p);
        }
        if let Some(id) = cancel_job {
            if let Some(j) = self.fs_jobs.iter_mut().find(|j| j.id == id) {
                j.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                if j.state == JobState::Probing {
                    j.state = JobState::Cancelled;
                }
            }
            if self.fs_probing == Some(id) {
                self.fs_probing = None;
            }
        }
        if clear_jobs {
            self.fs_jobs
                .retain(|j| matches!(j.state, JobState::Running | JobState::Verifying));
        }
        if let Some(name) = save_file {
            if let Some(path) = rfd::FileDialog::new().set_file_name(&name).save_file() {
                if let Some(service) = &self.service {
                    service.agent_more(serde_json::json!({
                        "cmd": "agent", "action": "file_take",
                        "path": path.to_string_lossy()
                    }));
                }
                self.toast(format!("已保存到 {}", path.to_string_lossy()), pal().accent);
            }
        }
    }

    /// 重新读一遍本机当前目录。
    fn fs_refresh_local(&mut self) {
        self.fs_local_entries = read_local_dir(&self.fs_local_path);
        self.fs_local_sel = None;
    }

    /// 把一批本机文件排进发送队列，后台分片发送（每块回报进度）。
    fn fs_enqueue(&mut self, files: Vec<std::path::PathBuf>) {
        if files.is_empty() {
            return;
        }
        let dest = self.fs_path.clone();
        // 远端同名覆盖提醒：拿当前目录列表比一比
        let existing: Vec<String> = self
            .fs_list
            .as_ref()
            .map(|l| l.entries.iter().filter(|e| !e.dir).map(|e| e.name.clone()).collect())
            .unwrap_or_default();
        let conflicts: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .filter(|n| existing.contains(n))
            .collect();
        if !conflicts.is_empty() && !self.config.fs_overwrite {
            self.fs_confirm = Some((conflicts, files));
            return;
        }
        self.fs_start_jobs(files, &dest);
    }

    /// 把一个批次排进发送队列（真正的传输由 fs_pump 逐个推进，方便续传）。
    fn fs_start_jobs(&mut self, files: Vec<std::path::PathBuf>, dest: &str) {
        for p in files {
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".into());
            self.fs_queue.push((p.to_string_lossy().to_string(), remote_join(dest, &name)));
        }
        self.fs_pump(None);
    }

    /// 推进队列：一次只处理一个文件——先问被控机续传点，再按偏移发剩余分片。
    fn fs_pump(&mut self, ag: Option<&crate::usb::AgentState>) {
        // 发送后校验的回包（id 在独立空间，不会和发送前的探针混淆）
        if let Some(jid) = self.fs_verifying {
            let vid = jid ^ (1u64 << 62);
            let hit = ag
                .and_then(|a| a.probe.clone())
                .filter(|pr| pr.id == vid && pr.id != self.fs_probe_seen);
            if let Some(pr) = hit {
                self.fs_probe_seen = pr.id;
                self.fs_verifying = None;
                let got = pr.got;
                let complete = pr.complete;
                let err = pr.err.clone();
                let mut confirmed: Option<(String, u64)> = None;
                if let Some(j) = self.fs_jobs.iter_mut().find(|j| j.id == jid) {
                    if let Some(e) = err {
                        j.state = JobState::Failed;
                        j.err = e;
                    } else if complete || got >= j.total {
                        j.state = JobState::Done;
                        j.done = j.total;
                        confirmed = Some((j.name.clone(), j.total));
                    } else {
                        j.state = JobState::Failed;
                        j.err = format!(
                            "被控机只确认 {} / {}（可能没落盘）",
                            human_size(got),
                            human_size(j.total)
                        );
                    }
                }
                if let Some((n, sz)) = confirmed {
                    self.toast(
                        format!("{n} 已被控机确认落盘（{}）", human_size(sz)),
                        pal().accent,
                    );
                    let p = self.fs_path.clone();
                    self.fs_request_dir(&p);
                }
            }
        }

        // 校验探针超时：被控机不回就当没落盘，别让界面永远绿着骗人
        let mut timed_out: Option<u64> = None;
        for j in self.fs_jobs.iter_mut() {
            if j.state == JobState::Verifying {
                if let Some(t) = j.verify_at {
                    if t.elapsed().as_secs() >= 20 {
                        j.state = JobState::Failed;
                        j.err = "被控机未确认（20 秒无回包）".into();
                        timed_out = Some(j.id);
                    }
                }
            }
        }
        if let Some(id) = timed_out {
            if self.fs_probing == Some(id) {
                self.fs_probing = None;
            }
            if self.fs_verifying == Some(id) {
                self.fs_verifying = None;
            }
        }

        // 探针回来了？
        if let Some(pr) = ag.and_then(|a| a.probe.clone()) {
            let waiting = self.fs_probing;
            if let Some(id) = waiting {
                let same_target = self
                    .fs_jobs
                    .iter()
                    .any(|j| j.id == id && j.target == pr.name);
                if pr.id != 0 && same_target && pr.id == id && pr.id != self.fs_probe_seen {
                    self.fs_probe_seen = pr.id;
                    self.fs_probing = None;
                    let err = pr.err.clone();
                    let complete = pr.complete;
                    let got = pr.got;
                    let verifying = self
                        .fs_jobs
                        .iter()
                        .find(|j| j.id == id)
                        .map(|j| j.state == JobState::Verifying)
                        .unwrap_or(false);
                    let mut skip_name: Option<String> = None;
                    let mut confirmed: Option<(String, u64)> = None;
                    if let Some(j) = self.fs_jobs.iter_mut().find(|j| j.id == id) {
                        if let Some(e) = err {
                            j.state = JobState::Failed;
                            j.err = e;
                        } else if verifying {
                            // 发送后校验：只有被控机真的收到了全部字节才算完成
                            if complete || got >= j.total {
                                j.state = JobState::Done;
                                j.done = j.total;
                                confirmed = Some((j.name.clone(), j.total));
                            } else {
                                j.state = JobState::Failed;
                                j.err = format!(
                                    "被控机只确认 {} / {}（可能没落盘）",
                                    human_size(got),
                                    human_size(j.total)
                                );
                            }
                        } else if complete {
                            // 被控机上已经是同一个完整文件，直接算完成
                            j.state = JobState::Done;
                            j.done = j.total;
                            skip_name = Some(j.name.clone());
                        } else {
                            j.start = got;
                            j.done = got;
                        }
                    }
                    if let Some(n) = skip_name {
                        self.toast(format!("{n} 已存在且大小一致，跳过（未重传）"), pal().accent);
                    }
                    if let Some((n, sz)) = confirmed {
                        self.toast(
                            format!("{n} 已被控机确认落盘（{}）", human_size(sz)),
                            pal().accent,
                        );
                        // 传完立刻刷一次被控机目录，别让人以为没传过去
                        let p = self.fs_path.clone();
                        self.fs_request_dir(&p);
                    }
                    // 需要接着发的那一档
                    if let Some(j) = self.fs_jobs.iter().find(|j| j.id == id).cloned() {
                        if j.state == JobState::Probing {
                            if j.start > 0 {
                                self.toast(
                                    format!("续传 {}：已收 {}，从断点接着发", j.name, human_size(j.start)),
                                    pal().accent,
                                );
                            }
                            self.fs_spawn(j.id, std::path::PathBuf::from(&j.path), j.target.clone(), j.start, j.total);
                        }
                    }
                }
            }
        }

        // 正在探测的任务不存在了（被取消/已失败）就放开闸门
        if let Some(id) = self.fs_probing {
            let alive = self
                .fs_jobs
                .iter()
                .any(|j| j.id == id && matches!(j.state, JobState::Probing | JobState::Verifying));
            if !alive {
                self.fs_probing = None;
            }
        }

        // 上一个发完/失败了，再取下一个
        let busy = self
            .fs_jobs
            .iter()
            .any(|j| matches!(j.state, JobState::Probing | JobState::Running | JobState::Verifying))
            || self.fs_verifying.is_some();
        if self.fs_probing.is_none() && !busy && !self.fs_queue.is_empty() {
            let (path, target) = self.fs_queue.remove(0);
            let name = std::path::Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".into());
            let total = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let id = self.fs_job_seq;
            self.fs_job_seq += 1;
            self.fs_jobs.insert(
                0,
                FsJob {
                    id,
                    name,
                    path,
                    target: target.clone(),
                    start: 0,
                    total,
                    done: 0,
                    state: JobState::Probing,
                    err: String::new(),
                    started: std::time::Instant::now(),
                    cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    verify_at: None,
                },
            );
            self.fs_probing = Some(id);
            log::info!("续传探针 #{id} → {target}（本机 {total} 字节）");
            self.send_agent_payload(serde_json::json!({
                "cmd": "file_probe", "id": id, "name": target, "size": total
            }));
        }
    }

    /// 起一个后台线程，从 start 字节开始把文件分片发给被控机。
    fn fs_spawn(&mut self, id: u64, path: std::path::PathBuf, target: String, start: u64, total: u64) {
        let bus = match &self.service {
            Some(Service::Bus(b)) => Some(std::sync::Arc::clone(b)),
            _ => None,
        };
        let Some(bus) = bus else {
            if let Some(j) = self.fs_jobs.iter_mut().find(|j| j.id == id) {
                j.state = JobState::Failed;
                j.err = "没有连上核心服务".into();
            }
            return;
        };
        if let Some(j) = self.fs_jobs.iter_mut().find(|j| j.id == id) {
            j.state = JobState::Running;
            j.done = start;
        }
        let cancel = self
            .fs_jobs
            .iter()
            .find(|j| j.id == id)
            .map(|j| std::sync::Arc::clone(&j.cancel))
            .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let tx = self.fs_job_tx.clone();
        std::thread::spawn(move || {
            let mut f = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = tx.send(JobMsg { id, done: start, total, state: JobState::Failed, err: format!("读不到文件：{e}") });
                    return;
                }
            };
            if start > 0 {
                use std::io::Seek;
                if f.seek(std::io::SeekFrom::Start(start)).is_err() {
                    let _ = tx.send(JobMsg { id, done: start, total, state: JobState::Failed, err: "定位续传点失败".into() });
                    return;
                }
            }
            use base64::Engine;
            use std::io::Read;
            let chunk = 32 * 1024usize;
            let total_chunks = total.div_ceil(chunk as u64).max(1);
            let mut sent = start;
            let mut seq = start / chunk as u64;
            let mut buf = vec![0u8; chunk];
            while sent < total {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = tx.send(JobMsg { id, done: sent, total, state: JobState::Cancelled, err: String::new() });
                    return;
                }
                let want = ((total - sent) as usize).min(chunk);
                let mut got = 0usize;
                while got < want {
                    match f.read(&mut buf[got..want]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(e) => {
                            let _ = tx.send(JobMsg { id, done: sent, total, state: JobState::Failed, err: format!("读文件失败：{e}") });
                            return;
                        }
                    }
                }
                if got == 0 {
                    let _ = tx.send(JobMsg { id, done: sent, total, state: JobState::Failed, err: "文件比预期短".into() });
                    return;
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..got]);
                let last = sent + got as u64 >= total;
                bus.agent_more(serde_json::json!({
                    "cmd": "agent", "action": "raw",
                    "sub": {
                        "cmd": "file_put", "id": id, "name": target,
                        "seq": seq, "total": total_chunks, "offset": sent,
                        "data": b64, "last": last
                    }
                }));
                sent += got as u64;
                seq += 1;
                let _ = tx.send(JobMsg { id, done: sent, total, state: JobState::Running, err: String::new() });
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            // 片发完不等于落地：先请被控机报一下真实已收字节数
            let _ = tx.send(JobMsg { id, done: total, total, state: JobState::Verifying, err: String::new() });
            std::thread::sleep(std::time::Duration::from_millis(30));
            let vid = id ^ (1u64 << 62);
            bus.agent_more(serde_json::json!({
                "cmd": "agent", "action": "raw",
                "sub": { "cmd": "file_probe", "id": vid, "name": target, "size": total }
            }));
        });
    }

    /// 往被控机 agent 透传一条原始报文（不需要等回包）。
    fn send_agent_payload(&self, payload: serde_json::Value) {
        if let Some(service) = &self.service {
            service.agent_more(serde_json::json!({
                "cmd": "agent", "action": "raw", "sub": payload
            }));
        }
    }

    /// 让被控机列一个目录（文件浏览器的"进入目录"动作）。
    fn fs_request_dir(&mut self, path: &str) {
        self.fs_path_edit = path.to_string();
        if let Some(service) = &self.service {
            service.agent_more(serde_json::json!({
                "cmd": "agent", "action": "ls", "path": path
            }));
        }
        self.fs_sel = None;
    }

    #[allow(dead_code)]
    fn menu_notes(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(260.0);
        let resp = ui.add(
            egui::TextEdit::multiline(&mut self.config.notes)
                .desired_rows(8)
                .desired_width(250.0)
                .hint_text("这台被控机的账号、IP、注意事项…"),
        );
        if resp.has_focus() {
            self.text_focus = true;
        }
        if resp.changed() {
            self.save_config();
        }
        ui.label(RichText::new(t("存在本地配置里")).size(11.0).color(pal().dim));
    }
    /// 底部状态条：一眼看到画面参数、发包量、录制时长。
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status")
            .exact_size(26.0)
            .frame(
                egui::Frame::NONE
                    .fill(pal().bg)
                    .inner_margin(egui::Margin::symmetric(12, 3)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let connected = self.connected() && self.shared.is_connected();
                    let (c, link_txt) = if connected {
                        (pal().accent, t("链路正常"))
                    } else {
                        (pal().bad, t("未连接"))
                    };
                    ui.label(RichText::new("●").size(9.0).color(c));
                    ui.label(RichText::new(link_txt).size(11.0).color(c));

                    let (w, h, fps, frames) = match &self.video {
                        Some(link) => {
                            let (w, h) = link
                                .shared()
                                .latest
                                .lock()
                                .ok()
                                .and_then(|l| l.as_ref().map(|f| (f.width, f.height)))
                                .unwrap_or((0, 0));
                            (
                                w,
                                h,
                                link.shared().fps.load(Ordering::Relaxed),
                                link.shared().frames.load(Ordering::Relaxed),
                            )
                        }
                        None => (0, 0, 0, 0),
                    };
                    if w > 0 {
                        ui.label(
                            RichText::new(format!("{w}×{h} · {fps} fps · 收 {frames} 帧"))
                                .size(11.0)
                                .color(pal().dim),
                        );
                    } else {
                        ui.label(RichText::new(t("画面未开播")).size(11.0).color(pal().dim));
                    }
                    if self.is_recording() {
                        ui.label(
                            RichText::new(format!("● REC {}", self.record_elapsed_text()))
                                .size(11.0)
                                .color(pal().bad)
                                .strong(),
                        );
                    }
                    let sent = self.shared.packets_sent();
                    if sent > 0 {
                        ui.label(
                            RichText::new(format!("已发 {sent} 包")).size(11.0).color(pal().dim),
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("v0.1.0").size(10.0).color(pal().dim));
                        let label = if self.show_log { "隐藏日志" } else { "调试日志" };
                        if ui
                            .add(egui::Button::new(RichText::new(label).size(11.0)).frame(false))
                            .clicked()
                        {
                            self.show_log = !self.show_log;
                        }
                    });
                });
            });
    }

    fn log_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("debug-log")
            .resizable(true)
            .exact_size(150.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t("调试日志")).size(12.0).color(pal().dim));
                    if ui.small_button(t("清空")).clicked() {
                        if let Ok(mut log) = self.shared.log.lock() {
                            log.clear();
                        }
                    }
                });
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in self.shared.log_lines() {
                            ui.label(
                                RichText::new(line)
                                    .size(11.0)
                                    .monospace()
                                    .color(pal().dim),
                            );
                        }
                    });
            });
    }

    fn side_panel(&mut self, ui: &mut egui::Ui, window: &Window) {
        egui::Panel::right("side")
            .resizable(true)
            .default_size(288.0)
            .frame(
                egui::Frame::NONE
                    .fill(pal().panel)
                    .inner_margin(egui::Margin::symmetric(12, 2)),
            )
            .show(ui, |ui| {
                // 必须给内容一个宽度上限：ScrollArea 的 auto_shrink(false) 会让长行
                // （比如「1920x1080 YUYV · 60 fps · 已收 N 帧」）把内容撑到全窗口宽，
                // 面板随之变宽、文字还会被挤到可视区外，看起来就是"设置面板打不开/关不掉"。
                ui.set_max_width(330.0);
                ui.horizontal(|ui| {
                    if ui
                        .small_button(t("×"))
                        .on_hover_text(t("收起侧栏（⌘B 也可以）"))
                        .clicked()
                    {
                        self.config.show_side = false;
                        self.save_config();
                    }
                    ui.label(RichText::new(t("设置")).size(12.0).color(pal().text).strong());
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.side_contents(ui, window);
                    });
            });
    }

    fn side_contents(&mut self, ui: &mut egui::Ui, _window: &Window) {
        Self::section(ui, "外观");
        ui.horizontal(|ui| {
            ui.label(RichText::new(t("主题")).size(11.0).color(pal().dim));
            for (key, label) in [("auto", "跟随系统"), ("dark", "深色"), ("light", "浅色")] {
                let on = self.config.theme == key;
                if ui.selectable_label(on, label).clicked() && !on {
                    self.config.theme = key.to_string();
                    self.save_config();
                }
            }
        });
        ui.label(
            RichText::new(if self.config.theme == "auto" {
                "当前跟着 macOS 外观走，系统切浅色/深色会实时跟上。"
            } else {
                "已锁定，不受系统外观影响。"
            })
            .size(10.5)
            .color(pal().dim),
        );
        ui.horizontal(|ui| {
            ui.label(RichText::new("语言").size(11.0).color(pal().dim));
            for (key, label) in [("zh", "中文"), ("en", "English")] {
                let on = self.config.lang == key;
                if ui.selectable_label(on, label).clicked() && !on {
                    self.config.lang = key.to_string();
                    crate::i18n::set_lang(key);
                    self.save_config();
                }
            }
        });
        ui.label(
            RichText::new("菜单与主框架已双语；弹窗、侧栏细节仍先保持中文")
                .size(10.0)
                .color(pal().dim),
        );

        Self::section(ui, "启动与画面");
        ui.checkbox(&mut self.show_log, t("显示调试日志"));
        if ui
            .checkbox(&mut self.config.show_tips, "启动时显示上手提示")
            .on_hover_text(t("画面上那三行提示卡片；关掉后想再看得来这里重新勾"))
            .changed()
        {
            self.tip_open = self.config.show_tips;
            self.save_config();
        }
        ui.checkbox(&mut self.auto_connect, t("自动连接 / 断线重连"));
        if ui
            .checkbox(&mut self.config.auto_video, "启动后自动开播")
            .changed()
        {
            self.save_config();
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(t("浮层顶栏停留")).size(11.0).color(pal().dim));
            let mut ms = self.config.fs_bar_hide_ms;
            if ui
                .add(
                    egui::DragValue::new(&mut ms)
                        .speed(50.0)
                        .range(0..=5000)
                        .suffix(" ms"),
                )
                .on_hover_text(t("全屏时鼠标离开顶部后，顶栏还停留多久（嫌收太快就调大）"))
                .changed()
            {
                self.config.fs_bar_hide_ms = ms.min(5000);
                self.save_config();
            }
        });

        // 采集分辨率：采集卡最高 1920x1080（没有 4K）。被控机分辨率低时选 720p
        // 能省一半带宽与解码开销；改完由持卡的一方重开采集。
        ui.horizontal(|ui| {
            ui.label(RichText::new(t("采集分辨率")).size(11.0).color(pal().dim));
            let cur = self.config.cam_res.clone();
            let text = cur.clone().unwrap_or_else(|| "自动（最高档）".into());
            let mut pick: Option<Option<String>> = None;
            egui::ComboBox::from_id_salt("cam-res")
                .selected_text(RichText::new(text).size(11.5))
                .width(150.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(cur.is_none(), "自动（最高档）")
                        .clicked()
                    {
                        pick = Some(None);
                    }
                    for opt in ["1920x1080", "1280x720", "1024x768", "800x600", "640x480"] {
                        if ui
                            .selectable_label(cur.as_deref() == Some(opt), opt)
                            .clicked()
                        {
                            pick = Some(Some(opt.to_string()));
                        }
                    }
                });
            if let Some(p) = pick {
                if self.config.cam_res != p {
                    self.apply_cam_res(p);
                }
            }
        });
        ui.label(
            RichText::new(t("实际生效格式见下方统计；采集卡上限 1080p，选高于被控机分辨率没有收益"))
                .size(10.0)
                .color(pal().dim),
        );
        ui.add_space(2.0);
        let stats = self
            .video
            .as_ref()
            .map(|v| {
                format!(
                    "{} · {} fps · 已收 {} 帧",
                    v.shared().format().unwrap_or_else(|| "—".into()),
                    v.shared().fps.load(Ordering::Relaxed),
                    v.shared().frames.load(Ordering::Relaxed)
                )
            })
            .unwrap_or_else(|| "视频未启动".into());
        ui.label(RichText::new(stats).size(11.0).color(pal().dim));
        if let Some(err) = self.video.as_ref().and_then(|v| v.shared().error()) {
            ui.label(RichText::new(short(&err, 120)).size(11.0).color(pal().bad));
        }

        // 采集设备：换采集源属于"设置"，不是高频操作。
        // ★ = 疑似采集卡（MS2131/HDMI 采集），选完点「应用」才会真的切过去。
        ui.horizontal(|ui| {
            ui.label(RichText::new(t("采集设备")).size(11.0).color(pal().dim));
            let cam_text = self
                .cameras
                .get(self.cam_sel)
                .map(|c| c.display())
                .unwrap_or_else(|| "未找到设备".into());
            let cam_short =
                short(cam_text.split('（').next().unwrap_or(&cam_text).trim(), 20);
            let mut changed = false;
            egui::ComboBox::from_id_salt("camera-side")
                .selected_text(RichText::new(cam_short).size(11.5))
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (i, cam) in self.cameras.iter().enumerate() {
                        if ui
                            .selectable_value(&mut self.cam_sel, i, cam.display())
                            .clicked()
                        {
                            changed = true;
                        }
                    }
                });
            let picked = changed
                .then(|| self.cameras.get(self.cam_sel).map(|c| c.display()))
                .flatten();
            if ui
                .small_button(t("应用"))
                .on_hover_text(t("切到这台设备（会先放掉旧相机再重开，画面短暂闪断）"))
                .clicked()
            {
                self.apply_camera(picked.clone());
            }
            if ui
                .small_button(t("自动"))
                .on_hover_text(t("不记设备，每次启动自动挑采集卡（优先 MS2131/HDMI 采集）"))
                .clicked()
            {
                self.apply_camera(None);
            }
            if ui.small_button(t("刷新")).clicked() {
                self.refresh_cameras();
            }
            if self.video.is_some() {
                if ui.small_button(t("停止")).clicked() {
                    self.stop_video();
                }
            } else if ui.small_button(t("开播")).clicked() {
                self.start_video();
            }
        });
        let cur = match self.config.camera.as_deref().filter(|s| !s.is_empty()) {
            Some(n) => format!("当前：{n}"),
            None => "当前：自动（优先采集卡）".to_string(),
        };
        ui.label(RichText::new(cur).size(10.5).color(pal().dim));

        Self::section(ui, "保存位置");
        ui.label(
            RichText::new(t("截图与录制的参数在顶部「录制 ▾」里调"))
                .size(10.0)
                .color(pal().dim),
        );
        for (label, dir, which) in [
            ("截图目录", self.config.shot_dir.clone(), WhichDir::Shot),
            ("录像目录", self.config.record_dir.clone(), WhichDir::Record),
        ] {
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).size(11.0).color(pal().dim));
                ui.label(
                    RichText::new(short(&dir.display().to_string(), 26))
                        .size(11.0)
                        .monospace(),
                );
                if ui.small_button(t("更改")).clicked() {
                    self.pick_and_set(which);
                }
            });
        }

        Self::section(ui, "声音（被控机 → 本机）");
        let mut audio_on = self.config.audio_enabled;
        if ui.checkbox(&mut audio_on, t("播放被控机声音")).changed() {
            self.config.audio_enabled = audio_on;
            self.save_config();
        }
        match (self.audio.is_some(), self.audio_level()) {
            (false, _) => {
                ui.label(RichText::new(t("音频未启动")).size(11.0).color(pal().dim));
            }
            (true, Some(level)) => {
                let db = if level <= 0.0001 {
                    "-∞".to_string()
                } else {
                    format!("{:.0}", 20.0 * level.log10())
                };
                let bar = egui::ProgressBar::new((level * 3.0).clamp(0.0, 1.0))
                    .desired_height(8.0)
                    .text(RichText::new(format!("{db} dB")).size(10.0));
                ui.add(bar);
            }
            _ => {}
        }
        let mut vol = self.config.audio_volume;
        if Self::slider_line(ui, "音量", &mut vol, 0.0..=2.0, "×", 2) {
            self.config.audio_volume = vol;
        }
        let mut off = self.config.audio_offset_ms as f32;
        if Self::slider_line(ui, "音画偏移（正=声音更晚）", &mut off, -300.0..=300.0, " ms", 0) {
            self.config.audio_offset_ms = off.round() as i32;
        }

        Self::section(ui, "被控机能力");
        {
            let ag = self.shared.agent_info();
            let peers = ag.as_ref().map(|a| a.peers.len()).unwrap_or(0);
            let ready = peers > 0;
            let info = ag.as_ref().map(|a| a.target.clone()).unwrap_or_default();
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(ready, egui::Button::new(t("读取信息")).small())
                    .on_hover_text(t("问被控机要 OS / 版本 / 输入法 / MAC，顺便诊断敲不出中文的问题"))
                    .clicked()
                {
                    if let Some(service) = &self.service {
                        service.agent_more(serde_json::json!({"cmd": "agent", "action": "info"}));
                    }
                }
            });
            if let Some(a) = ag.as_ref() {
                for l in a.ime.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
                    let color = if l.starts_with("结论") {
                        pal().accent
                    } else if l.starts_with("修复") {
                        pal().warn
                    } else {
                        pal().dim
                    };
                    ui.label(RichText::new(l).size(10.0).color(color));
                }
            }
            if !info.is_empty() {
                for (k, v) in info.iter().take(7) {
                    if v.trim().is_empty() {
                        continue;
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("{k} ")).size(10.0).color(pal().dim));
                        ui.label(RichText::new(v).size(10.5).color(pal().text));
                    });
                }
            } else if ready {
                ui.label(RichText::new(t("点「读取信息」问一下被控机")).size(10.0).color(pal().dim));
            }
        }

        Self::section(ui, "软键盘");
        ui.label(RichText::new(t("修饰键")).size(10.0).color(pal().dim));
        ui.label(
            RichText::new(t("Ctrl/Alt/Shift/Cmd 是开关式，点一下按下，再点一下松开"))
                .size(10.5)
                .color(pal().dim),
        );
        egui::Grid::new("soft_mods")
            .num_columns(4)
            .spacing([6.0, 4.0])
            .show(ui, |ui| {
                for (label, bit) in [
                    ("Ctrl", MOD_LCTRL),
                    ("Alt", MOD_LALT),
                    ("Shift", MOD_LSHIFT),
                    ("Cmd", MOD_LGUI),
                ] {
                    let on = self.held_mods & bit != 0;
                    let text = egui::RichText::new(label).size(11.5);
                    if ui
                        .add_sized([64.0, 26.0], egui::Button::new(text).selected(on))
                        .clicked()
                    {
                        self.toggle_modifier(bit);
                    }
                }
                ui.end_row();
            });

        ui.add_space(3.0);
        ui.label(RichText::new(t("功能键")).size(10.0).color(pal().dim));
        egui::Grid::new("soft_fkeys")
            .num_columns(6)
            .spacing([6.0, 4.0])
            .show(ui, |ui| {
                for i in 1..=12usize {
                    let code = match i {
                        1 => KeyCode::F1,
                        2 => KeyCode::F2,
                        3 => KeyCode::F3,
                        4 => KeyCode::F4,
                        5 => KeyCode::F5,
                        6 => KeyCode::F6,
                        7 => KeyCode::F7,
                        8 => KeyCode::F8,
                        9 => KeyCode::F9,
                        10 => KeyCode::F10,
                        11 => KeyCode::F11,
                        _ => KeyCode::F12,
                    };
                    if ui
                        .add_sized([40.0, 24.0], egui::Button::new(format!("F{i}")))
                        .clicked()
                    {
                        self.tap_key(code);
                    }
                    if i % 6 == 0 {
                        ui.end_row();
                    }
                }
            });

        ui.add_space(3.0);
        ui.label(RichText::new(t("编辑与导航")).size(10.0).color(pal().dim));
        egui::Grid::new("soft_edit")
            .num_columns(4)
            .spacing([6.0, 4.0])
            .show(ui, |ui| {
                let keys: [(&str, KeyCode); 16] = [
                    ("Esc", KeyCode::Escape),
                    ("Tab", KeyCode::Tab),
                    ("Enter", KeyCode::Enter),
                    ("Del", KeyCode::Delete),
                    ("Home", KeyCode::Home),
                    ("End", KeyCode::End),
                    ("PgUp", KeyCode::PageUp),
                    ("PgDn", KeyCode::PageDown),
                    ("Ins", KeyCode::Insert),
                    ("PrtSc", KeyCode::PrintScreen),
                    ("Caps", KeyCode::CapsLock),
                    ("Win", KeyCode::SuperLeft),
                    ("←", KeyCode::ArrowLeft),
                    ("↑", KeyCode::ArrowUp),
                    ("↓", KeyCode::ArrowDown),
                    ("→", KeyCode::ArrowRight),
                ];
                for (i, (label, code)) in keys.into_iter().enumerate() {
                    if ui
                        .add_sized([62.0, 24.0], egui::Button::new(label))
                        .clicked()
                    {
                        if matches!(code, KeyCode::SuperLeft | KeyCode::CapsLock) {
                            self.tap_hid(crate::keymap::hid_usage(code).unwrap_or(0), 0);
                        } else {
                            self.tap_key(code);
                        }
                    }
                    if i % 4 == 3 {
                        ui.end_row();
                    }
                }
            });

        ui.add_space(3.0);
        if ui
            .add_sized([ui.available_width(), 26.0], egui::Button::new(t("Ctrl+Alt+Del（安全选项）")))
            .clicked()
        {
            if let Some(service) = &self.service {
                service.send_urgent(keyboard_packet(MOD_LCTRL | MOD_LALT, &[0x4C]));
                service.send_urgent(keyboard_packet(0, &[]));
            }
        }

        Self::section(ui, "快捷键库");
        ui.label(
            RichText::new(t("点名字直接发给被控机；× 删除。组合键写法：ctrl+alt+del、win+r"))
                .size(10.0)
                .color(pal().dim),
        );
        let sc_items = self.config.shortcuts.clone();
        let (mut sc_fire, mut sc_remove) = (None, None);
        for (i, sc) in sc_items.iter().enumerate() {
            ui.horizontal(|ui| {
                let btn = egui::Button::new(RichText::new(&sc.name).size(11.5));
                let w = (ui.available_width() - 26.0).max(40.0);
                if ui
                    .add_sized([w, 24.0], btn)
                    .on_hover_text(format!("发送 {}", sc.combo()))
                    .clicked()
                {
                    sc_fire = Some(i);
                }
                if ui.small_button(t("×")).on_hover_text(t("删除这条")).clicked() {
                    sc_remove = Some(i);
                }
            });
        }
        if let Some(i) = sc_fire {
            let sc = sc_items[i].clone();
            self.send_shortcut(&sc);
        }
        if let Some(i) = sc_remove {
            self.config.shortcuts.remove(i);
            self.save_config();
        }
        ui.add_space(2.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.sc_name)
                .hint_text("名称（可空，空则用组合键名）")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 58.0).max(80.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.sc_combo)
                    .hint_text("ctrl+shift+esc")
                    .desired_width(w),
            );
            if ui.button(t("添加")).clicked() {
                let expr = self.sc_combo.trim().to_string();
                if expr.is_empty() {
                    self.toast("先写一个组合键，比如 ctrl+shift+esc", pal().warn);
                } else if let Some((mods, key)) = crate::keymap::parse_combo(&expr) {
                    if self.config.shortcuts.len() >= 40 {
                        self.toast("快捷库最多 40 条", pal().warn);
                    } else {
                        let mut name = self.sc_name.trim().to_string();
                        if name.is_empty() {
                            name = crate::keymap::combo_label(mods, key);
                        }
                        self.config.shortcuts.push(crate::config::Shortcut {
                            name: name.clone(),
                            mods,
                            keys: vec![key],
                        });
                        self.sc_name.clear();
                        self.sc_combo.clear();
                        self.save_config();
                        self.toast(format!("已加入快捷库：{name}"), pal().accent);
                    }
                } else {
                    self.toast(format!("看不懂这个组合键：{expr}"), pal().warn);
                }
            }
        });

        Self::section(ui, "远程访问（浏览器）");
        let bus = self.service.as_ref().map(|s| s.is_bus()).unwrap_or(false);
        let info = self.shared.web_info();
        let mut enabled = self.config.web_enabled;
        let resp = ui.add_enabled(
            bus,
            egui::Checkbox::new(&mut enabled, "开启浏览器访问"),
        );
        if !bus {
            resp.clone().on_hover_text(
                "浏览器访问由核心服务托管；当前是单机模式（KOU_NO_CORE）",
            );
        }
        if resp.changed() {
            self.config.web_enabled = enabled;
            if enabled {
                self.config.ensure_web_token();
            }
            self.save_config();
            self.apply_web();
        }
        if self.config.web_enabled {
            ui.horizontal(|ui| {
                ui.label(RichText::new(t("端口")).size(11.0).color(pal().dim));
                let mut port = self.config.web_port as i32;
                let r = ui.add(egui::DragValue::new(&mut port).range(1024..=65535).speed(1.0));
                if r.has_focus() {
                    self.text_focus = true;
                }
                if r.changed() {
                    self.config.web_port = port.clamp(1024, 65535) as u16;
                    self.save_config();
                }
                // 拖动中不重启监听，松手/失焦才真正换端口
                if r.drag_stopped() || (r.lost_focus() && !r.changed()) {
                    self.apply_web();
                }
            });
            let mut lan = self.config.web_allow_lan;
            if ui
                .checkbox(&mut lan, "允许局域网 / 远程访问")
                .on_hover_text(t("关闭时只绑 127.0.0.1；开启后局域网内任何拿到链接的人都能操作这台机器"))
                .changed()
            {
                self.config.web_allow_lan = lan;
                if lan {
                    self.config.ensure_web_token();
                    self.toast("已允许局域网访问：请确认 token 没外泄", pal().warn);
                }
                self.save_config();
                self.apply_web();
            }
            match &info {
                Some(w) if w.on => {
                    ui.horizontal(|ui| {
                        Self::status_badge(ui, if w.on { "监听中" } else { "未开启" }, true);
                        if ui.small_button(t("复制链接")).clicked() {
                            ui.ctx().copy_text(w.url.clone());
                            self.toast("链接已复制", pal().accent);
                        }
                        if ui.small_button(t("打开")).clicked() {
                            let _ = std::process::Command::new("open").arg(&w.url).spawn();
                        }
                    });
                    ui.label(
                        RichText::new(short(&w.url, 42))
                            .size(10.5)
                            .monospace()
                            .color(pal().text),
                    );
                    ui.label(
                        RichText::new(if w.url.is_empty() || !w.url.contains("0.0.0.0") {
                            "仅本机可访问".to_string()
                        } else {
                            "局域网可访问".to_string()
                        })
                        .size(10.5)
                        .color(pal().dim),
                    );
                }
                Some(w) => {
                    ui.label(RichText::new(t("未监听")).size(11.0).color(pal().warn));
                    if let Some(e) = &w.error {
                        ui.label(RichText::new(short(e, 120)).size(10.5).color(pal().bad));
                        ui.label(
                            RichText::new(t("端口被占用？换个端口再试"))
                                .size(10.5)
                                .color(pal().dim),
                        );
                    }
                }
                None => {
                    ui.label(
                        RichText::new(t("核心服务未回报（单机模式或刚启动）"))
                            .size(10.5)
                            .color(pal().dim),
                    );
                }
            }
            ui.horizontal(|ui| {
                if ui.small_button(t("重新生成 token")).clicked() {
                    self.config.web_token = crate::config::gen_token();
                    self.save_config();
                    self.apply_web();
                    self.toast("token 已重新生成，旧链接立即失效", pal().accent);
                }
            });
            ui.label(
                RichText::new(t("关掉桌面窗口后浏览器仍可用；token 就是唯一凭证"))
                    .size(10.0)
                    .color(pal().dim),
            );

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t("各网卡地址")).size(11.0).color(pal().dim));
                let busy = self.net_probing.load(Ordering::Relaxed);
                if ui
                    .add_enabled(!busy, egui::Button::new(RichText::new(t("自检")).size(11.0)))
                    .on_hover_text(
                        "逐个地址真连一次网页服务。VPN 隧道地址（utun/tun）在本机自己连自己\
                         常常握手成功却拿不到响应——那就换物理网卡地址，或从对端机器访问",
                    )
                    .clicked()
                {
                    self.run_net_probe();
                }
            });
            let port = self.config.web_port;
            let token = self.config.web_token.clone();
            let probes = self.net_probe.lock().map(|g| g.clone()).unwrap_or_default();
            for a in crate::netinfo::ipv4_addrs() {
                let url = format!("http://{}:{}/?t={}", a.ip, port, token);
                let mut copy = false;
                let mut open = false;
                ui.horizontal(|ui| {
                    if ui.small_button(t("复制")).clicked() {
                        copy = true;
                    }
                    if ui.small_button(t("打开")).clicked() {
                        open = true;
                    }
                    ui.label(
                        RichText::new(format!("{} {}", a.ip, a.label()))
                            .size(10.5)
                            .monospace()
                            .color(if a.is_tunnel() { pal().dim } else { pal().text }),
                    );
                });
                if copy {
                    ui.ctx().copy_text(url.clone());
                    self.toast("链接已复制", pal().accent);
                }
                if open {
                    let _ = std::process::Command::new("open").arg(&url).spawn();
                }
                if let Some((_, _, p)) = probes.iter().find(|(ip, _, _)| *ip == a.ip.to_string())
                {
                    ui.label(
                        RichText::new(format!("   {}", p.text()))
                            .size(10.0)
                            .color(if p.ok() { pal().accent } else { pal().warn }),
                    );
                }
            }
        }

        Self::section(ui, "AI 助手（MCP）");
        ui.label(
            RichText::new(t("支持 MCP 的 AI 客户端粘上这段配置，就能直接看画面、按键、点鼠标、切 USB、截图。"))
                .size(10.5)
                .color(pal().dim),
        );
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "/Applications/KOU.app/Contents/MacOS/kou".into());
        let cfg_json = format!(
            "{{\n  \"mcpServers\": {{\n    \"kou\": {{\n      \"command\": \"{exe}\",\n      \"args\": [\"--mcp\"]\n    }}\n  }}\n}}"
        );
        let mut shown = cfg_json.clone();
        ui.add(
            egui::TextEdit::multiline(&mut shown)
                .desired_width(f32::INFINITY)
                .desired_rows(7)
                .font(egui::TextStyle::Monospace)
                .interactive(false),
        );
        let mut copy_cfg = false;
        let mut export_cfg = false;
        ui.horizontal(|ui| {
            if ui.small_button(t("复制配置")).clicked() {
                copy_cfg = true;
            }
            if ui.small_button(t("导出到文件")).clicked() {
                export_cfg = true;
            }
        });
        if copy_cfg {
            ui.ctx().copy_text(cfg_json.clone());
            self.toast("MCP 配置已复制", pal().accent);
        }
        if export_cfg {
            let path = crate::config::Config::path()
                .parent()
                .map(|d| d.join("mcp.json"))
                .unwrap_or_else(|| std::path::PathBuf::from("mcp.json"));
            match std::fs::write(&path, cfg_json.as_bytes()) {
                Ok(_) => self.toast(format!("已导出：{}", path.display()), pal().accent),
                Err(e) => self.toast(format!("导出失败：{e}"), pal().bad),
            }
        }
        ui.label(
            RichText::new(t("GUI / 网页 / MCP 三个入口可以同时开，键鼠由核心服务统一发，不会互相抢设备"))
                .size(10.0)
                .color(pal().dim),
        );

        Self::section(ui, "指针校准");
        ui.label(
            RichText::new(t("点不准时用：整体平移绝对坐标（占画面宽高的百分比）"))
                .size(10.0)
                .color(pal().dim),
        );
        for (label, key) in [("左右", 0), ("上下", 1)] {
            let mut v = if key == 0 {
                self.config.cursor_offset_x
            } else {
                self.config.cursor_offset_y
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).size(11.0).color(pal().dim));
                let r = ui.add(
                    egui::Slider::new(&mut v, -10.0..=10.0)
                        .suffix(" %")
                        .fixed_decimals(1),
                );
                if r.drag_stopped() || r.lost_focus() {
                    if key == 0 {
                        self.config.cursor_offset_x = v;
                    } else {
                        self.config.cursor_offset_y = v;
                    }
                    self.save_config();
                }
            });
        }
        if ui
            .small_button(t("归零"))
            .on_hover_text(t("两个方向都回到 0（不校正）"))
            .clicked()
        {
            self.config.cursor_offset_x = 0.0;
            self.config.cursor_offset_y = 0.0;
            self.save_config();
        }

        ui.add_space(6.0);
        Self::section(ui, "锁定与电源");
        ui.checkbox(&mut self.config.auto_lock, t("断开时锁定被控机（Win+L）"));
        if ui.button(t("立即锁定（Win+L）")).clicked() {
            self.send_lock();
        }
        ui.horizontal(|ui| {
            ui.label(t("被控机密码"));
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.config.host_password)
                    .password(true)
                    .desired_width(140.0),
            );
            if r.has_focus() {
                self.text_focus = true;
            }
            if r.changed() {
                self.save_config();
            }
            if ui.button(t("输入")).on_hover_text(t("逐字敲进被控机并回车")).clicked() {
                self.send_host_password();
            }
        });
        ui.small("密码存在本地配置里（明文），只用于 HID 逐字输入，不进剪贴板");
        ui.horizontal(|ui| {
            if ui.button(t("重启被控机…")).clicked() {
                self.request_confirm(Confirm::Restart);
            }
            if ui
                .add(egui::Button::new(RichText::new(t("关闭被控机…")).color(pal().bad)))
                .clicked()
            {
                self.request_confirm(Confirm::Shutdown);
            }
        });

        ui.add_space(6.0);
        Self::section(ui, "笔记");
        let r = ui.add(
            egui::TextEdit::multiline(&mut self.config.notes)
                .desired_rows(4)
                .desired_width(ui.available_width())
                .hint_text("这台被控机的账号 / IP / 注意事项…"),
        );
        if r.has_focus() {
            self.text_focus = true;
        }
        if r.changed() {
            self.save_config();
        }

        Self::section(ui, "快捷键速查");
        for (key, what) in [
            ("Cmd+Shift+S", "截图"),
            ("Cmd+Shift+R", "开始 / 停止录制"),
            ("Cmd+Shift+F", "全屏切换"),
            ("Cmd+Shift+I", "进入 / 退出沉浸模式（也可以走菜单栏「视图」）"),
            ("Cmd+Shift+L", "显示 / 隐藏日志"),
            ("Cmd+Shift+B", "显示 / 隐藏侧栏"),
            ("Cmd+Shift+D", "帧率 / 画质 HUD"),
            ("Cmd+Shift+T", "全屏时顶栏常显 / 自动隐藏"),
            ("Cmd+Shift+V", "发送本机剪贴板到被控机"),
            ("Esc", "退出相对模式"),
        ] {
            ui.horizontal(|ui| {
                ui.label(RichText::new(key).size(10.5).monospace().color(pal().text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(what).size(10.5).color(pal().dim));
                });
            });
        }
    }

    fn video_panel(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::NONE.fill(pal().video);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let avail = ui.available_rect_before_wrap();
            let (rect, resp) = ui.allocate_exact_size(
                avail.size(),
                egui::Sense::click_and_drag(),
            );

            if resp.clicked() {
                resp.request_focus();
            }

            let (vw, vh) = self
                .video
                .as_ref()
                .and_then(|v| v.shared().latest.lock().ok().and_then(|l| l.as_ref().map(|f| (f.width, f.height))))
                .or_else(|| self.texture.as_ref().map(|t| (t.resolution()[0], t.resolution()[1])))
                .unwrap_or((16, 9));

            // 缩放：fit = 适应窗口；one = 1:1 像素；custom = 百分比（可能超出画面，靠 clip 裁掉）
            let ppp = ui.ctx().pixels_per_point().max(0.5);
            let (x, y, w, h) = match self.config.zoom.as_str() {
                "one" => {
                    let w = (vw as f32 / ppp).max(1.0);
                    let h = (vh as f32 / ppp).max(1.0);
                    ((rect.width() - w) / 2.0, (rect.height() - h) / 2.0, w, h)
                }
                "custom" => {
                    let sc = (self.config.zoom_pct / 100.0).clamp(0.25, 4.0);
                    let w = (vw as f32 / ppp * sc).max(1.0);
                    let h = (vh as f32 / ppp * sc).max(1.0);
                    ((rect.width() - w) / 2.0, (rect.height() - h) / 2.0, w, h)
                }
                _ => video::fit_rect(rect.width(), rect.height(), vw, vh, self.stretch),
            };
            let img_rect = egui::Rect::from_min_size(
                egui::pos2(rect.min.x + x, rect.min.y + y),
                egui::vec2(w, h),
            );
            self.video_rect = Some(img_rect);

            let prev_clip = ui.clip_rect();
            ui.set_clip_rect(rect.intersect(prev_clip));
            if let Some(tex) = &self.texture {
                egui::Image::from_texture(egui::load::SizedTexture::new(tex.id(), egui::vec2(w, h)))
                    .paint_at(ui, img_rect);
            } else {
                let (title, hint) = if self.video.is_some() {
                    ("正在等待第一帧…", "采集卡已开播，稍等 1～2 秒")
                } else {
                    ("画面未开播", "在顶部选择摄像头后点「开播」")
                };
                ui.painter().text(
                    rect.center() - egui::vec2(0.0, 13.0),
                    egui::Align2::CENTER_CENTER,
                    title,
                    egui::FontId::proportional(18.0),
                    pal().dim,
                );
                ui.painter().text(
                    rect.center() + egui::vec2(0.0, 14.0),
                    egui::Align2::CENTER_CENTER,
                    hint,
                    egui::FontId::proportional(12.0),
                    pal().dim,
                );
            }

            // 本机指针：绝对模式画一个环跟着鼠标；相对模式在画面中心画准星
            // （相对模式系统指针被锁在中心，不给个准星用户不知道自己在"握"哪里）
            if self.config.show_local_cursor {
                let stroke = egui::Stroke::new(1.3, Color32::from_white_alpha(200));
                let painter = ui.painter();
                if self.rel_mode {
                    let c = rect.center();
                    let mut arm = |a: egui::Vec2, b: egui::Vec2| {
                        painter.line_segment([c + a, c + b], stroke);
                    };
                    arm(egui::vec2(-11.0, 0.0), egui::vec2(-3.0, 0.0));
                    arm(egui::vec2(3.0, 0.0), egui::vec2(11.0, 0.0));
                    arm(egui::vec2(0.0, -11.0), egui::vec2(0.0, -3.0));
                    arm(egui::vec2(0.0, 3.0), egui::vec2(0.0, 11.0));
                    painter.circle_stroke(c, 2.0, stroke);
                } else if let Some(p) = self.pointer_pos {
                    if rect.contains(p) {
                        painter.circle_stroke(p, 7.0, stroke);
                        painter.circle_filled(p, 2.0, Color32::from_white_alpha(235));
                    }
                }
            }

            // 点击涟漪：按下后 420ms 内向外扩散淡出（左键青、右键琥珀、其它灰）
            if !self.clicks.is_empty() {
                const LIFE: f32 = 0.42;
                let now = Instant::now();
                // 补位置：上一个 winit 事件只记了"按下了"，位置用这一帧的指针定
                let rel = self.rel_mode;
                let cursor = self.pointer_pos;
                let vrect = self.video_rect;
                for c in self.clicks.iter_mut() {
                    if c.pos.is_none() {
                        c.pos = if rel {
                            vrect.map(|r| r.center())
                        } else {
                            cursor.filter(|p| vrect.map(|r| r.contains(*p)).unwrap_or(false))
                        };
                    }
                }
                self.clicks
                    .retain(|c| c.pos.is_some() && now.duration_since(c.at).as_secs_f32() < LIFE);
                let painter = ui.painter();
                for c in &self.clicks {
                    let Some(pos) = c.pos else { continue };
                    let t = (now.duration_since(c.at).as_secs_f32() / LIFE).clamp(0.0, 1.0);
                    let col = match c.button {
                        0 => Color32::from_rgb(110, 200, 255),
                        1 => Color32::from_rgb(255, 186, 84),
                        _ => Color32::from_rgb(190, 190, 200),
                    };
                    let r = 6.0 + 24.0 * t;
                    let a = (1.0 - t).powf(0.9);
                    // 外环 + 一圈更慢的细环，看起来像水波
                    painter.circle_stroke(pos, r, egui::Stroke::new(2.6, col.gamma_multiply(a)));
                    painter.circle_stroke(
                        pos,
                        r * 0.62,
                        egui::Stroke::new(1.2, col.gamma_multiply(a * 0.75)),
                    );
                    if t < 0.42 {
                        let ia = 1.0 - t / 0.42;
                        painter.circle_filled(pos, 5.0 * ia.max(0.4), col.gamma_multiply(ia));
                    }
                }
                ui.ctx().request_repaint_after(Duration::from_millis(16));
            }

            // 画质 HUD：帧率 / 分辨率 / 丢帧（排障时开着，平时关）
            if self.config.hud {
                if let Some(v) = &self.video {
                    let sh = v.shared();
                    let fps = sh.fps.load(Ordering::Relaxed);
                    let dropped = sh.dropped.load(Ordering::Relaxed);
                    let text = format!("{fps} fps · {vw}×{vh} · 丢帧 {dropped}");
                    let galley = ui.painter().layout_no_wrap(
                        text,
                        egui::FontId::monospace(11.5),
                        pal().text,
                    );
                    let pad = egui::vec2(8.0, 4.0);
                    let bg = egui::Rect::from_min_size(
                        rect.min + egui::vec2(10.0, 10.0),
                        galley.size() + pad * 2.0,
                    );
                    ui.painter().rect_filled(bg, 4.0, Color32::from_black_alpha(150));
                    ui.painter()
                        .galley(bg.min + pad, galley, pal().text);
                }
            }

            ui.set_clip_rect(prev_clip);

            // 未连接时的遮罩提示
            if !self.connected() && self.texture.is_none() {
                let msg = if self.devices.is_empty() {
                    "未找到 KVM 卡：请插好 USB 并点击「重新扫描」"
                } else {
                    "点击顶部「连接」开始控制被控机"
                };
                ui.painter().text(
                    rect.center() + egui::vec2(0.0, 40.0),
                    egui::Align2::CENTER_CENTER,
                    msg,
                    egui::FontId::proportional(13.0),
                    pal().warn,
                );
            }

            // 鼠标相对模式：提示条
            if self.rel_mode {
                let bar = egui::Rect::from_min_size(
                    rect.min + egui::vec2(0.0, rect.height() - 26.0),
                    egui::vec2(rect.width(), 26.0),
                );
                ui.painter()
                    .rect_filled(bar, 0.0, Color32::from_black_alpha(160));
                ui.painter().text(
                    bar.center(),
                    egui::Align2::CENTER_CENTER,
                    "相对模式已开启 · 按 Esc 释放指针",
                    egui::FontId::proportional(12.0),
                    pal().warn,
                );
            }

            // toast
            if let Some((msg, at)) = &self.toast {
                if at.elapsed() < Duration::from_secs(3) {
                    // 全屏时顶栏浮层占着顶部让位区，toast 要落在浮层下面，否则刚提示就被盖住
                    let toast_y = if self.fullscreen {
                        rect.min.y + MENU_BAR_INSET + 76.0
                    } else {
                        rect.min.y + 34.0
                    };
                    let font = egui::FontId::proportional(13.0);
                    let galley = ui
                        .painter()
                        .layout_no_wrap(msg.clone(), font, Color32::WHITE);
                    let w = (galley.size().x + 28.0)
                        .min((rect.width() - 40.0).max(120.0))
                        .max(120.0);
                    let h = galley.size().y + 12.0;
                    let toast_rect = egui::Rect::from_center_size(
                        egui::pos2(rect.center().x, toast_y),
                        egui::vec2(w, h),
                    );
                    ui.painter()
                        .rect_filled(toast_rect, 6.0, Color32::from_black_alpha(205));
                    ui.painter().galley(
                        toast_rect.min + egui::vec2(14.0, 6.0),
                        galley,
                        Color32::WHITE,
                    );
                }
            }

            // 刚进沉浸模式：画面底部浮一条"怎么退出"，4 秒后淡出。
            // 沉浸模式下顶栏/状态条都不画，不给这条提示的话用户会不知道从哪出去。
            if let Some(at) = self.immersive_hint_at {
                let age = at.elapsed();
                if age > Duration::from_secs(4) {
                    self.immersive_hint_at = None;
                } else {
                    ui.ctx().request_repaint_after(Duration::from_millis(80));
                    let alpha = if age > Duration::from_secs(3) {
                        (1.0 - (age.as_secs_f32() - 3.0)).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let key = if cfg!(target_os = "macos") {
                        "⌘⇧I"
                    } else {
                        "Ctrl+Shift+I"
                    };
                    let text = format!("沉浸模式 · 按 {key} 退出，或菜单栏「视图 → 沉浸模式」");
                    let galley = ui.painter().layout_no_wrap(
                        text,
                        egui::FontId::proportional(14.5),
                        Color32::from_white_alpha((245.0 * alpha) as u8),
                    );
                    let pad = egui::vec2(18.0, 10.0);
                    let center = egui::pos2(rect.center().x, rect.bottom() - 54.0);
                    let bg = egui::Rect::from_center_size(center, galley.size() + pad * 2.0);
                    ui.painter().rect_filled(
                        bg,
                        egui::CornerRadius::same(10),
                        Color32::from_black_alpha((170.0 * alpha) as u8),
                    );
                    ui.painter().galley(
                        bg.min + pad,
                        galley,
                        Color32::from_white_alpha((245.0 * alpha) as u8),
                    );
                }
            }
        });
    }
}

/// 目录所在卷的可用空间（GB）。拿不到就返回 None，不阻止录制。

fn short(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        format!("{}…", chars[..max].iter().collect::<String>())
    }
}

// ————————————————— 文件传输小工具 —————————————————

/// 人看的大小：1.2 MB / 340 KB。
fn human_size(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / K / K)
    } else {
        format!("{:.2} GB", f / K / K / K)
    }
}

/// 拼被控机路径：Windows 用反斜杠，其它用斜杠；目录已带分隔符就不再补。
fn remote_join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        // 空 = 被控机默认落盘位置（agent 侧会落到 Downloads）
        return name.to_string();
    }
    let sep = if dir.contains('\\') || dir.contains(':') {
        "\\"
    } else {
        "/"
    };
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// 选了一个文件夹之后，把里面所有文件摊平（限深 8 层、最多 2000 个，防手抖选到根目录）。
fn collect_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>, depth: usize) {
    if depth > 8 || out.len() >= 2000 {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                collect_files(&p, out, depth + 1);
            } else if out.len() < 2000 {
                out.push(p);
            }
        }
    }
}

/// 一个文件传输任务的状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobState {
    /// 正在问被控机"这个文件已经收到多少"（决定从哪续传）
    Probing,
    Running,
    /// 分片已发完，正在问被控机确认到底落盘多少字节
    Verifying,
    Done,
    Cancelled,
    Failed,
}

/// 一个文件传输任务（主控 → 被控机）。
#[derive(Clone)]
pub struct FsJob {
    pub id: u64,
    pub name: String,
    /// 本机源文件路径
    pub path: String,
    /// 被控机上的目标完整路径
    pub target: String,
    /// 从第几个字节开始发（断点续传点）
    pub start: u64,
    pub total: u64,
    pub done: u64,
    pub state: JobState,
    pub err: String,
    pub started: std::time::Instant,
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 进入 Verifying 的时刻（用于超时判定）
    pub verify_at: Option<std::time::Instant>,
}

/// 后台发送线程每发一块就回一条这个。
pub struct JobMsg {
    pub id: u64,
    pub done: u64,
    pub total: u64,
    pub state: JobState,
    pub err: String,
}

/// 读本机目录（不排序太乱：目录优先 + 名称不区分大小写）。
fn read_local_dir(path: &str) -> Vec<(String, bool, u64)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name == ".DS_Store" {
                continue;
            }
            let meta = ent.metadata().ok();
            let dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            out.push((name, dir, size));
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    out
}

/// 本机路径拼接。
fn join_local(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// 本机上级目录（到根就返回 None）。
fn parent_of(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    p.parent().map(|x| x.to_string_lossy().to_string())
}

/// 被控机上级目录：Windows 的 `C:\` 也能正确回到根。
fn self_parent(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    p.parent().map(|x| x.to_string_lossy().to_string()).filter(|s| !s.is_empty())
}
