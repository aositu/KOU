//! 用户配置：截图/录像目录、音频、录制参数。
//!
//! 存 `~/Library/Application Support/KOU/config.json`。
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
    /// 录制质量档：high / standard / small / custom。
    ///
    /// 档位只是「帧率 + 码率」的预设，选了档就会把 record_fps / record_mbps
    /// 一起改写；之后手动拖滑块会自动变成 custom，避免预设和实际值对不上。
    pub record_quality: String,
    /// 启动后自动开播。
    pub auto_video: bool,
    /// 画面上要不要浮一张「上手提示」卡片（点过 × 就永久关掉，可再打开）。
    pub show_tips: bool,
    /// 界面语言：zh / en（只覆盖菜单与主框架，其余文案先保持中文）。
    pub lang: String,
    /// 上次用的摄像头名（恢复选择用）。
    pub camera: Option<String>,
    /// 采集分辨率，形如 "1920x1080"；None = 自动（挑能开起来的最高档）。
    ///
    /// 采集卡一共 22 个格式，最大 1920x1080（没有 4K）。被控机分辨率低的时候
    /// 用 720p 采集能省一半带宽和 CPU，所以给用户一个旋钮。
    pub cam_res: Option<String>,
    /// 上次是否是相对鼠标模式。
    pub mouse_rel: bool,
    /// 单次按键的保持时长（毫秒）。太短会被被控机的 HID 轮询漏掉。
    pub key_hold_ms: u32,
    /// 是否显示右侧控制栏（隐藏后画面铺满）。
    pub show_side: bool,
    /// 全屏时顶栏是否常显。
    ///
    /// 默认 false：全屏把顶栏让给画面，鼠标移到屏幕顶部边缘才浮出来
    /// （带外管理最常做的事就是"看画面"，顶栏一直占着反而挡内容）。
    pub fs_pin_bar: bool,
    /// 文件传输时不再询问就直接覆盖被控机同名文件
    #[serde(default)]
    pub fs_overwrite: bool,
    /// 全屏浮层顶栏在鼠标离开后还撑多久（毫秒），嫌收得太快就调大
    pub fs_bar_hide_ms: u64,
    /// 是否开启浏览器访问（由核心服务监听，关掉桌面窗口也照旧可用）。
    pub web_enabled: bool,
    /// 浏览器访问端口。
    pub web_port: u16,
    /// 访问 token；为空且允许局域网时会被自动生成。
    pub web_token: String,
    /// 是否允许局域网/远程访问（否则只绑 127.0.0.1）。
    pub web_allow_lan: bool,
    /// 窗口外框位置与大小 [x, y, w, h]。
    pub window: Option<[i32; 4]>,

    // —— 输入手感（RustDesk 同类项）——
    /// 指针灵敏度倍数（相对模式）。
    pub pointer_gain: f32,
    /// 交换鼠标左右键。
    pub swap_lr: bool,
    /// 反转滚轮方向。
    pub invert_wheel: bool,
    /// 在画面上画出本机指针（相对模式画准星）。
    pub show_local_cursor: bool,
    /// 鼠标点击时在画面上画一圈涟漪：确认"这一下确实发出去了"。
    pub click_fx: bool,
    /// 窗口置顶：带外管理时经常要一边看文档/教程一边看被控机画面。
    pub always_on_top: bool,
    /// 鼠标报文上限频率（Hz）。采集卡/被控机的 HID 轮询有上限，
    /// 60 最省、1000 最跟手；默认 125。
    pub mouse_hz: u32,
    /// 全局热键：KOU 不在前台时 ⌘⇧V / ⌘⇧P / ⌘⇧F 也生效（需要辅助功能授权）。
    pub global_hotkeys: bool,
    /// 指针校准：绝对坐标的百分比偏移（-10.0..=10.0，0 = 不校正）。
    ///
    /// 采集卡画面比被控机实际桌面晚几行/几列的时候，点哪儿都差一点。
    /// 这里按画面宽高的百分比整体平移，比改分辨率省事。
    pub cursor_offset_x: f32,
    pub cursor_offset_y: f32,
    /// 断开时锁定被控机（发 Win+L）。
    pub auto_lock: bool,
    /// 被控机登录密码：加密不做，明文存本地配置，只用于 HID 逐字输入。
    pub host_password: String,

    // —— 显示 ——
    /// 缩放方式："fit"（适应窗口）/ "one"（1:1）/ "custom"（自定义百分比）。
    pub zoom: String,
    /// 自定义缩放百分比，100 = 1:1。
    pub zoom_pct: f32,
    /// 画质 HUD：帧率 / 分辨率 / 丢帧。
    pub hud: bool,
    /// 界面形态："sidebar"（现行侧栏）/ "toolbar"（RustDesk 风顶栏菜单）。
    pub ui_mode: String,
    /// 主题："auto"（跟随系统）/ "dark" / "light"
    pub theme: String,
    /// 会话笔记。
    pub notes: String,
    /// 快捷键库：命名保存的组合键，侧栏一点就发。
    #[serde(default = "default_shortcuts")]
    pub shortcuts: Vec<Shortcut>,
}

/// 一条自定义组合键。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Shortcut {
    /// 显示名（如「任务管理器」）。
    pub name: String,
    /// 修饰位，见 `protocol::MOD_*`。
    #[serde(default)]
    pub mods: u8,
    /// 主键 HID 键码（0x04..=0xE7），当前只用一个。
    #[serde(default)]
    pub keys: Vec<u8>,
}

impl Shortcut {
    /// 列表里显示的完整组合（名字 + 组合键）。
    pub fn combo(&self) -> String {
        let key = self.keys.first().copied().unwrap_or(0);
        crate::keymap::combo_label(self.mods, key)
    }
}

/// 出厂预设：日常最常用、原来散在菜单里的那几个。
pub fn default_shortcuts() -> Vec<Shortcut> {
    let mk = |name: &str, mods: u8, key: u8| Shortcut {
        name: name.into(),
        mods,
        keys: vec![key],
    };
    use crate::protocol::{MOD_LALT, MOD_LCTRL, MOD_LGUI, MOD_LSHIFT};
    vec![
        mk("任务管理器", MOD_LCTRL | MOD_LSHIFT, 0x29), // Ctrl+Shift+Esc
        mk("运行", MOD_LGUI, 0x15),                     // Win+R
        mk("资源管理器", MOD_LGUI, 0x08),                // Win+E
        mk("切换窗口", MOD_LALT, 0x2B),                  // Alt+Tab
        mk("安全选项", MOD_LCTRL | MOD_LALT, 0x4C),      // Ctrl+Alt+Del
        mk("锁屏", MOD_LGUI, 0x0F),                      // Win+L
        mk("任务视图", MOD_LGUI, 0x2B),                  // Win+Tab
    ]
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
            shot_dir: h.join("Pictures").join("KOU"),
            record_dir: h.join("Movies").join("KOU"),
            audio_enabled: true,
            audio_device: "ast-kvm".into(),
            audio_volume: 1.0,
            audio_offset_ms: 80,
            record_fps: 30,
            record_mbps: 12,
            record_audio: true,
            record_quality: "standard".into(),
            auto_video: true,
            show_tips: true,
            lang: "zh".into(),
            camera: None,
            cam_res: None,
            mouse_rel: false,
            key_hold_ms: 40,
            show_side: true,
            fs_pin_bar: false,
            fs_overwrite: false,
            fs_bar_hide_ms: 0,
            web_enabled: false,
            web_port: 7788,
            web_token: String::new(),
            web_allow_lan: false,
            window: None,
            pointer_gain: 1.0,
            swap_lr: false,
            invert_wheel: false,
            show_local_cursor: true,
            click_fx: true,
            always_on_top: false,
            mouse_hz: 125,
            global_hotkeys: false,
            cursor_offset_x: 0.0,
            cursor_offset_y: 0.0,
            auto_lock: false,
            host_password: String::new(),
            zoom: "fit".into(),
            zoom_pct: 100.0,
            hud: false,
            ui_mode: "sidebar".into(),
            theme: "auto".into(),
            notes: String::new(),
            shortcuts: default_shortcuts(),
        }
    }
}

impl Config {
    /// 配置/套接字所在的目录（`~/Library/Application Support/KOU`）。
    pub fn dir() -> PathBuf {
        home().join("Library").join("Application Support").join("KOU")
    }

    pub fn path() -> PathBuf {
        Self::dir().join("config.json")
    }

    /// 从「KVM Card Mini」时代升上来的老用户：新目录还没有配置时，
    /// 把旧目录的 config.json 抄一份过来，token、目录、快捷键不用重设。
    /// 只读旧目录、不删，出问题还能翻回去。
    pub fn migrate_legacy() {
        let new_dir = Self::dir();
        let new_path = new_dir.join("config.json");
        if new_path.exists() {
            return;
        }
        let old = home()
            .join("Library")
            .join("Application Support")
            .join("KVM Card Mini")
            .join("config.json");
        if !old.exists() {
            return;
        }
        if std::fs::create_dir_all(&new_dir).is_err() {
            return;
        }
        match std::fs::copy(&old, &new_path) {
            Ok(_) => log::info!("已从旧目录迁入配置：{}", old.display()),
            Err(e) => log::warn!("迁移旧配置失败：{e}"),
        }
    }

    pub fn load() -> Self {
        Self::migrate_legacy();
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(cfg) => {
                    // 目录被改写过（老默认值 → KOU）就顺手存回盘，别每次启动都重算一遍
                    let raw_shot = cfg.shot_dir.clone();
                    let raw_rec = cfg.record_dir.clone();
                    let cfg = cfg.sanitized();
                    if cfg.shot_dir != raw_shot || cfg.record_dir != raw_rec {
                        if let Err(e) = cfg.save() {
                            log::warn!("回写目录配置失败：{e}");
                        }
                    }
                    cfg
                }
                Err(e) => {
                    log::warn!("配置文件解析失败，用默认值：{e}");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 旧版本默认目录叫「KVM Card Mini」，现在统一叫 KOU。
    /// 只处理正好等于旧默认值的情况（用户自己挑过的目录不动），
    /// 并把旧目录里已经存下的图/录像搬到新目录，搬不动的留在原地不删。
    fn repoint_legacy_dirs(&mut self) {
        let h = home();
        let pairs = [
            (
                h.join("Pictures").join("KVM Card Mini"),
                h.join("Pictures").join("KOU"),
            ),
            (
                h.join("Movies").join("KVM Card Mini"),
                h.join("Movies").join("KOU"),
            ),
        ];
        for (old, new) in pairs {
            let mut touched = false;
            if self.shot_dir == old {
                self.shot_dir = new.clone();
                touched = true;
            }
            if self.record_dir == old {
                self.record_dir = new.clone();
                touched = true;
            }
            if touched || old.is_dir() {
                move_dir_contents(&old, &new);
            }
        }
    }

    /// 把越界值夹回合法区间：配置是手改得动的文件，不能信。
    fn sanitized(mut self) -> Self {
        self.audio_volume = self.audio_volume.clamp(0.0, 2.0);
        self.audio_offset_ms = self.audio_offset_ms.clamp(-300, 300);
        self.record_fps = if self.record_fps >= 50 { 60 } else { 30 };
        self.record_mbps = self.record_mbps.clamp(4, 40);
        if !matches!(
            self.record_quality.as_str(),
            "high" | "standard" | "small" | "custom"
        ) {
            self.record_quality = "standard".into();
        }
        self.key_hold_ms = self.key_hold_ms.clamp(5, 300);
        self.pointer_gain = self.pointer_gain.clamp(0.3, 3.0);
        // 回报率只认这几档，手改 300 这种也归到最近的档位
        self.mouse_hz = [60u32, 125, 250, 500, 1000]
            .into_iter()
            .min_by_key(|h| h.abs_diff(self.mouse_hz.clamp(30, 1000)))
            .unwrap_or(125);
        self.zoom_pct = self.zoom_pct.clamp(25.0, 400.0);
        if !matches!(self.zoom.as_str(), "fit" | "one" | "custom") {
            self.zoom = "fit".into();
        }
        if !matches!(self.ui_mode.as_str(), "sidebar" | "toolbar") {
            self.ui_mode = "sidebar".into();
        }
        self.fs_bar_hide_ms = self.fs_bar_hide_ms.min(5000);
        if !matches!(self.theme.as_str(), "auto" | "dark" | "light") {
            self.theme = "auto".into();
        }
        if !matches!(self.lang.as_str(), "zh" | "en") {
            self.lang = "zh".into();
        }
        if self.shot_dir.as_os_str().is_empty() {
            self.shot_dir = Self::default().shot_dir;
        }
        if self.record_dir.as_os_str().is_empty() {
            self.record_dir = Self::default().record_dir;
        }
        // 改名前默认落在 `~/Pictures|Movies/KVM Card Mini`，统一改到 KOU
        self.repoint_legacy_dirs();
        // 分辨率写坏了就当自动，不要拿一个打不开的尺寸去开相机
        if let Some(res) = &self.cam_res {
            let ok = crate::video::parse_size(res).is_some();
            if !ok {
                log::warn!("cam_res 不是 WxH 形式，按自动处理：{res}");
                self.cam_res = None;
            }
        }
        // 端口 0/1-1023 是特权端口或非法值，直接回落到默认
        if self.web_port < 1024 {
            self.web_port = 7788;
        }
        self.web_token = self.web_token.trim().to_string();
        if self.web_token.len() > 64 {
            self.web_token.truncate(64);
        }
        // 允许局域网却没有 token = 把机器裸奔在网上，不允许
        if self.web_allow_lan && self.web_token.is_empty() {
            self.web_token = gen_token();
        }
        // 快捷库：手改配置可能塞进几百条或非法键码，这里收一轮
        self.shortcuts.truncate(40);
        for sc in &mut self.shortcuts {
            sc.name = sc.name.trim().to_string();
            if sc.name.chars().count() > 24 {
                sc.name = sc.name.chars().take(24).collect();
            }
            sc.keys.retain(|k| *k != 0);
            sc.keys.truncate(6);
        }
        self.shortcuts.retain(|sc| !sc.keys.is_empty());
        self
    }

    /// 浏览器服务该绑哪个地址：默认只听本机。
    pub fn web_bind(&self) -> &'static str {
        if self.web_allow_lan {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        }
    }

    /// 打开浏览器访问时保证有 token（局域网访问必须有，本机可空）。
    pub fn ensure_web_token(&mut self) -> &str {
        if self.web_token.is_empty() {
            self.web_token = gen_token();
        }
        &self.web_token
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

/// 生成 12 位访问 token。不引 rand 依赖：时间 + pid + 栈地址做种，够挡路过的扫描。
pub fn gen_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ ((std::process::id() as u64) << 17)
        ^ (&gen_token as *const _ as u64);
    let mut out = String::with_capacity(12);
    for _ in 0..12 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.push(ALPHABET[(seed % ALPHABET.len() as u64) as usize] as char);
    }
    out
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

/// 目录所在卷的剩余空间（GB）。拿不到返回 None。
pub fn free_space_gb(dir: &Path) -> Option<f64> {
    let out = std::process::Command::new("df")
        .arg("-k")
        .arg(dir)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    let avail_kb: f64 = cols.get(3)?.parse().ok()?;
    Some(avail_kb / 1_048_576.0)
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
        assert!(c.shot_dir.ends_with("KOU"));
        assert_eq!(c.theme, "auto");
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

/// 把 `old` 下的文件逐个挪进 `new`（同名就跳过），挪空后删掉 `old`。
/// 跨分区 rename 会失败，此时不删源文件，宁可留一份也不丢数据。
fn move_dir_contents(old: &std::path::Path, new: &std::path::Path) {
    if !old.is_dir() {
        return;
    }
    if std::fs::create_dir_all(new).is_err() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(old) else { return };
    let mut moved = 0usize;
    for ent in rd.flatten() {
        let src = ent.path();
        if !src.is_file() {
            continue;
        }
        let Some(name) = src.file_name() else { continue };
        let dst = new.join(name);
        if dst.exists() {
            continue;
        }
        match std::fs::rename(&src, &dst) {
            Ok(_) => moved += 1,
            Err(e) => log::warn!("搬移失败 {}：{e}", src.display()),
        }
    }
    if moved > 0 {
        log::info!("已把 {} 中的 {moved} 个文件搬到 {}", old.display(), new.display());
    }
    // 空目录才清理，里面还有东西就留着
    let _ = std::fs::remove_dir(old);
}
