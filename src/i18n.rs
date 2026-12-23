//! 极简双语：中文原文当 key，查表换英文，查不到就原样返回。
//!
//! 为什么不做成完整的 i18n 框架：KOU 的文案就写死在各个 `ui.label()` / `Button::new()`
//! 里，套一层 `fl!` 宏要改几百处调用点，收益不抵成本。这里只做「同一句话换个说法」：
//! 调用点写成 `t("设备")`，中文轮回中文，英文轮查表；表里没有的条目自动退回中文，
//! 所以漏译不会出现空白或占位符。
//!
//! 语言存在 `config.lang`（zh / en），运行时切换立即生效（每次绘制都查一次表）。

use std::sync::atomic::{AtomicU8, Ordering};

static LANG: AtomicU8 = AtomicU8::new(0);

/// zh = 0，en = 1。
pub fn set_lang(code: &str) {
    LANG.store(if code.starts_with("en") { 1 } else { 0 }, Ordering::Relaxed);
}

pub fn lang() -> &'static str {
    if LANG.load(Ordering::Relaxed) == 1 {
        "en"
    } else {
        "zh"
    }
}

pub fn is_en() -> bool {
    LANG.load(Ordering::Relaxed) == 1
}

/// 翻译：英文轮命中就返回英文，否则原样返回中文。
pub fn t<'a>(zh: &'a str) -> &'a str {
    if LANG.load(Ordering::Relaxed) == 0 {
        return zh;
    }
    english(zh).unwrap_or(zh)
}

/// 需要 `String` 的地方（比如 toast）用这个。
pub fn ts(zh: &str) -> String {
    t(zh).to_string()
}

fn english(zh: &str) -> Option<&'static str> {
    Some(match zh {
        // —— 顶栏 ——
        "设备 ▾" => "Device ▾",
        "视图 ▾" => "View ▾",
        "输入 ▾" => "Input ▾",
        "剪贴板 ▾" => "Clipboard ▾",
        "会话 ▾" => "Session ▾",
        "录制 ▾" => "Record ▾",
        "● 录制 ▾" => "● Record ▾",
        "连接" => "Connect",
        "断开" => "Disconnect",
        "扫描" => "Rescan",
        "已连接被控机" => "Connected",
        "未连接" => "Not connected",
        "关闭会话：断开连接并释放采集卡" => "Close session: disconnect and release the capture card",
        "收起设置侧栏" => "Hide the settings panel",
        "打开设置侧栏" => "Show the settings panel",
        "关闭帧率 / 画质 HUD" => "Hide the fps / quality HUD",
        "显示帧率 / 画质 HUD" => "Show the fps / quality HUD",
        // —— 设备 ——
        "U 盘口" => "USB port",
        "还没读到状态" => "No status yet",
        "点一下向卡回读一次状态" => "Click to re-read the card status",
        "接在被控机" => "Attached to target",
        "接在被控机（未使能）" => "Attached to target (disabled)",
        "接在本机" => "Attached to this Mac",
        "接在本机（未使能）" => "Attached to this Mac (disabled)",
        "断开（悬空，不给电）" => "Floating (no power)",
        "切到本机" => "Switch to this Mac",
        "切到被控机" => "Switch to target",
        "断开（悬空）" => "Detach (floating)",
        "把卡上的 U 盘 / 设备接到这台电脑；拷完再切给被控机" => {
            "Attach the card's USB devices to this Mac; switch back when done"
        }
        "把卡上的 U 盘 / 设备接到被控机，它那边会弹出盘符" => {
            "Attach the card's USB devices to the target; a drive letter shows up there"
        }
        "两边都不接，也不供电" => "Attached to neither side, no power",
        "已回读 U 盘口状态" => "USB port status re-read",
        "锁定键" => "Lock keys",
        "— 未读到" => "— none",
        "指示灯 ▸" => "Indicator LED ▸",
        "指示灯 RGB({},{},{})" => "LED RGB({},{},{})",
        "复位 HID 卡" => "Reset HID card",
        "键鼠彻底失灵（怎么按都没反应）时用：MCU 重启后自动重连" => {
            "Use when keyboard/mouse are dead: the MCU reboots and reconnects"
        }
        "读取被控机信息" => "Read target info",
        "OS / 版本 / 已装语言 / MAC" => "OS / build / languages / MAC",
        "需要被控机先装 kou-agent（会话 ▾ 里有入口）" => "Needs kou-agent on the target (see Session ▾)",
        "验收：看 U 盘出现在哪台机器上" => "Check: whichever machine shows the drive owns the port",
        "固件当前：自动（状态色）" => "Firmware: auto (status colour)",
        "固件当前：手动" => "Firmware: manual",
        "写 RGB({},{},{})" => "Write RGB({},{},{})",
        "写入" => "Write",
        "预览色块" => "Preview swatch",
        "把当前 RGB 画成一个小色块，确认三个通道没搞反" => {
            "Draw the current RGB as a swatch to confirm the channels"
        }
        "本机 web 版固件自动模式会覆盖手写色，仅老固件可见" => {
            "The web firmware overrides manual colours; only visible on older firmware"
        }
        "关" => "Off",
        "白" => "White",
        "暖" => "Warm",
        "红" => "Red",
        "绿" => "Green",
        "青" => "Cyan",
        "蓝" => "Blue",
        "紫" => "Purple",
        // —— 视图 ——
        "显示" => "Display",
        "窗口" => "Window",
        "沉浸" => "Immersive",
        "全屏" => "Fullscreen",
        "普通窗口，顶栏常驻" => "Normal window with the top bar pinned",
        "只剩画面，顶栏和状态条都不出现（⌘⇧I）" => "Picture only: no top bar, no status bar (⌘⇧I)",
        "全屏，鼠标贴屏幕顶部可唤出顶栏（⌘⇧F）" => "Fullscreen; the top bar appears at the screen edge (⌘⇧F)",
        "窗口置顶" => "Always on top",
        "切到别的应用时窗口仍压在最上层" => "Stay above other apps",
        "缩放" => "Zoom",
        "适应" => "Fit",
        "自定义" => "Custom",
        "适应窗口，画面完整可见" => "Fit the window, whole picture visible",
        "画面拉伸铺满" => "Stretch to fill",
        "不保持比例铺满窗口（画面会变形，只在比例对不上时用）" => {
            "Fill the window ignoring aspect ratio (use only when it doesn't match)"
        }
        "窗口适配画面" => "Fit window to picture",
        "把窗口收成刚好装下画面的尺寸（含顶栏、状态条、侧栏）" => {
            "Shrink the window to exactly fit the picture, chrome included"
        }
        "画质 ▸" => "Quality ▸",
        "流畅 · 720p" => "Smooth · 720p",
        "标准 · 1080p" => "Standard · 1080p",
        "清晰 · 自动最高" => "Sharp · auto max",
        "全屏时常显顶栏" => "Keep the top bar in fullscreen",
        "指针校准 X / Y 在 ⚙ 设置侧栏" => "Pointer calibration X / Y lives in the ⚙ panel",
        "显示本机指针" => "Show local cursor",
        "在本机画面上画一个准星，方便找被控机的指针" => {
            "Draw a local crosshair so you can find the target's pointer"
        }
        "暂停画面" => "Freeze picture",
        "把当前这帧冻住，画面不再刷新（截图 / 讲解时用）" => {
            "Freeze the current frame (for screenshots or explanations)"
        }
        "继续画面" => "Resume picture",
        "重开采集" => "Reopen capture",
        "画面卡住 / 花屏时用：把采集卡关掉重开" => "Use when the picture freezes or glitches: restart capture",
        // —— 输入 ——
        "鼠标模式" => "Mouse mode",
        "绝对" => "Absolute",
        "相对" => "Relative",
        "指针位置直接映射到被控机（默认，日常用这个）" => "Map the pointer straight onto the target (default)",
        "锁定本机指针只发位移（远程游戏 / 建模用），Esc 退出" => {
            "Lock the local pointer and send deltas only (games / CAD). Esc exits"
        }
        "键盘透传" => "Keyboard passthrough",
        "本机键盘只在窗口有焦点时才会送过去" => "Keys are forwarded only while the window has focus",
        "鼠标控制" => "Mouse control",
        "鼠标进画面才算在控制被控机" => "The mouse controls the target only inside the picture",
        "全局热键" => "Global hotkeys",
        "KOU 不在前台时 ⌘⇧V 粘贴 / ⌘⇧P 暂停 / ⌘⇧F 全屏 也生效（只监听，不吞键）" => {
            "⌘⇧V / ⌘⇧P / ⌘⇧F work even when KOU is in the background (listen-only, never swallows keys)"
        }
        "需要「辅助功能」权限：勾上后会跳到系统设置，给 KOU 打勾再回来开一次" => {
            "Needs Accessibility permission: we jump to System Settings, tick KOU, then try again"
        }
        "快捷热键 ▸" => "Shortcut keys ▸",
        "输入手感 ▸" => "Feel ▸",
        "回报率" => "Report rate",
        "默认，日常够跟手" => "Default, fine for daily use",
        "更顺，USB 负载略高" => "Smoother, a bit more USB traffic",
        "接近本地手感" => "Close to local feel",
        "最跟手，采集卡/被控机 HID 可能吃不下" => "Smoothest; the card or target HID may not keep up",
        "最省带宽，指针会有点拖" => "Lowest bandwidth, pointer lags a little",
        "按键保持" => "Key hold",
        "太短会被被控机的 HID 轮询漏掉" => "Too short and the target's HID polling misses it",
        "相对灵敏度" => "Relative sensitivity",
        "交换左右键" => "Swap buttons",
        "反转滚轮" => "Invert wheel",
        "点击效果" => "Click effect",
        "每次点击在画面上扩散一圈涟漪，确认这一下发到了被控机" => {
            "Draw a ripple per click so you can see it reached the target"
        }
        "本机输入不转发" => "Stop forwarding input",
        "恢复本机输入转发" => "Resume forwarding input",
        "本机键鼠不再发给被控机（只想看不想动的时候用，⌘⇧P）" => {
            "Keep keyboard/mouse local (watch-only). ⌘⇧P"
        }
        "松开所有修饰键" => "Release all modifiers",
        "按键卡住 / 大写锁死时点一次" => "Click once when a key or Caps Lock sticks",
        "清除卡住的键" => "Clear stuck keys",
        // —— 粘贴板 ——
        "粘贴板…" => "Paste board…",
        "粘贴板" => "Paste board",
        "多行编辑 + 进度条 + 随时停止（长文本 / 代码片段用这个）" => {
            "Multi-line editor, progress bar, stop anytime (for long text / snippets)"
        }
        "敲进被控机的当前焦点窗口；先点一下那边的输入框" => {
            "Typed into whatever is focused on the target — click its input box first"
        }
        "发送到被控机" => "Send to target",
        "停止" => "Stop",
        "读剪贴板" => "Read clipboard",
        "用当前系统剪贴板覆盖编辑区" => "Replace the editor with the system clipboard",
        "速度跟随「输入 ▾ → 输入手感 → 按键保持」；被控机卡就调大" => {
            "Speed follows Input ▾ → Feel → Key hold; raise it if the target lags"
        }
        // —— 剪贴板 ——
        "中转槽：空" => "Relay slot: empty",
        "本机剪贴板 {} 字" => "Local clipboard: {} chars",
        "放进中转" => "Put in relay",
        "把本机剪贴板放进中转槽，被控机在 /clip 页面取走" => {
            "Put the local clipboard into the relay slot; the target picks it up at /clip"
        },
        "直接发送" => "Send direct",
        "直接发此刻本机剪贴板；有 agent 就 Unicode 直输（中文/emoji 都行），没有就 HID 逐字打字（仅 ASCII）" => {
            "Send the clipboard now: Unicode via agent (Chinese/emoji fine), otherwise HID typing (ASCII only)"
        }
        "取回剪贴板" => "Pull clipboard",
        "读中转页里被控机粘贴上来的内容" => "Read what the target pasted into the relay page",
        "复制链接" => "Copy link",
        "复制中转页链接，发给被控机用浏览器打开" => "Copy the relay page URL for the target's browser",
        "中转页" => "Relay page",
        "被控机浏览器打开这个页面，可以双向传文本" => "Open this in the target's browser to move text both ways",
        "中转页链接已复制" => "Relay link copied",
        "还没取过" => "Never pulled",
        "上次取回 {n} 字：「{head}{tail}」" => "Last pull: {n} chars “{head}{tail}”",
        // —— 会话 ——
        "聊天…" => "Chat…",
        "聊天" => "Chat",
        "输入消息，回车发送（被控机终端窗口会打印出来）" => "Type and press Enter (it prints in the target's console)",
        "发送" => "Send",
        "我" => "Me",
        "被控机" => "Target",
        "被控机 agent 未连接" => "Target agent not connected",
        "终端…" => "Terminal…",
        "终端（被控机）" => "Terminal (target)",
        "在被控机上执行命令" => "Run a command on the target",
        "（空）被控机 agent 需要加 --allow-shell 启动才允许执行命令" => {
            "(empty) the target agent must start with --allow-shell"
        }
        "文件传输…" => "File transfer…",
        "复制安装命令" => "Copy install command",
        "复制一行 PowerShell 命令，在被控机里粘贴回车即可" => {
            "Copy a one-line PowerShell command; paste it on the target"
        }
        "安装命令已复制，到被控机里粘贴回车" => "Install command copied — paste it on the target",
        // —— 录制 ——
        "开始录制  ⌘⇧R" => "Start recording  ⌘⇧R",
        "停止录制  {}" => "Stop recording  {}",
        "录制成 MP4（⌘⇧R）" => "Record to MP4 (⌘⇧R)",
        "截图  ⌘⇧S" => "Screenshot  ⌘⇧S",
        "截当前画面存 PNG（⌘⇧S）" => "Save the current frame as PNG (⌘⇧S)",
        "录制质量 ▸" => "Recording quality ▸",
        "高质量" => "High",
        "标准" => "Standard",
        "省空间" => "Small",
        "当前：自定义（滑块调过）" => "Custom (set with the sliders)",
        "选档会同时改帧率和码率" => "Picking a preset also sets fps and bitrate",
        "录制质量 {name}：{fps} fps · {mbps} Mbps" => "Recording quality {name}: {fps} fps · {mbps} Mbps",
        "录制参数 ▸" => "Recording params ▸",
        "帧率" => "Frame rate",
        "码率" => "Bitrate",
        "同时录声音" => "Record audio too",
        "打开保存目录" => "Open folder",
        "在访达里打开录制 / 截图所在目录" => "Reveal the recordings / screenshots folder in Finder",
        "正在录制" => "Recording",
        "未在录制" => "Not recording",
        // —— 状态条 ——
        "清空" => "Clear",
        "调试日志" => "Debug log",
        // —— 上手提示 ——
        "上手三步" => "Three steps",
        "1  顶栏「连接」——插上卡就能看到画面" => "1  Hit Connect in the top bar — the picture shows up",
        "2  鼠标进画面即可控；⌘⇧P 暂停转发，本机键鼠就正常用了" => {
            "2  Move into the picture to control it; ⌘⇧P keeps input local"
        }
        "3  ⌘⇧F 全屏、⌘⇧S 截图、⌘⇧R 录制；设备 ▾ 里切 U 盘口" => {
            "3  ⌘⇧F fullscreen, ⌘⇧S shot, ⌘⇧R record; USB port lives in Device ▾"
        }
        "知道了" => "Got it",
        "不再提示" => "Don't show again",
        "以后启动不再弹，可从 ⚙ 侧栏「启动时显示上手提示」打开" => {
            "Won't show again; re-enable it in the ⚙ panel"
        }
        "收起（下次启动还会出来）" => "Hide (shows again next launch)",
        "切换" => "Switch",
        "U 盘口：{what}" => "USB port: {what}",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 中文轮回原文() {
        set_lang("zh");
        assert_eq!(t("设备 ▾"), "设备 ▾");
        assert_eq!(t("没收录的说法"), "没收录的说法");
    }

    #[test]
    fn 英文轮查表() {
        set_lang("en");
        assert_eq!(t("设备 ▾"), "Device ▾");
        // 漏译退回中文，不出现空白
        assert_eq!(t("还没译的句子"), "还没译的句子");
        set_lang("zh");
    }
}
