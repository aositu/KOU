//! CH582F「KVM Card Mini」的 10 字节厂商协议。
//!
//! 主机 → 设备：EP1 OUT（地址 0x01）中断端点，每次 10 字节，`buf[0]` 为命令码。
//! 设备 → 主机：EP1 IN（地址 0x81）中断端点，10 字节应答；无数据时 NAK。
//!
//! 协议来源（逐行对齐）：
//!   * 固件 `Firmware/HID_CompliantDev/src/Main.c` → `DevEP1_OUT_Deal()`
//!   * Web 客户端 `WebClient/js/protocol.js`
//!
//! 注意：设备端把 `buf[2..]` 原样塞进被控端的 HID 报文，所以键鼠报文的
//! 第 1 字节（`buf[1]`）是保留字节，真正的 HID 数据从 `buf[2]` 开始。

/// 厂商 ID（固件 `MyDevDescr` 中的 0x3d 0x41）。
pub const VENDOR_ID: u16 = 0x413D;
/// 产品 ID（固件 `MyDevDescr` 中的 0x07 0x21）。
pub const PRODUCT_ID: u16 = 0x2107;
/// USB1（面向主机）接口号：Vendor-Specific，两个中断端点。
// 以下三个常量记录当初 libusb 方案的接口/端点布局，HID 通道下用不到，保留作对照。
#[allow(dead_code)]
pub const INTERFACE: u8 = 0;
/// EP1 OUT：主机 → MCU。
#[allow(dead_code)]
pub const EP_OUT: u8 = 0x01;
/// EP1 IN：MCU → 主机。
#[allow(dead_code)]
pub const EP_IN: u8 = 0x81;
/// 每个协议包固定 10 字节。
pub const PACKET_LEN: usize = 10;
/// 绝对鼠标坐标上限（0..=0x7FFF），被控端按 15 bit 解析。
pub const ABS_MAX: u16 = 0x7FFF;

// ---- 命令码 ----------------------------------------------------------------

/// 键盘：`buf[2..9]` = 8 字节标准 HID 键盘报文。
pub const CMD_KEYBOARD: u8 = 0x01;
/// 绝对鼠标：`buf[2..7]` = 6 字节绝对鼠标报文。
pub const CMD_MOUSE_ABS: u8 = 0x02;
/// 读状态：应答 `buf[2]`=键盘 LED，`buf[3]`=MCU 状态位，`buf[4]`=LED 自动模式。
pub const CMD_READ_STATUS: u8 = 0x03;
/// 软复位 MCU。
pub const CMD_RESET_MCU: u8 = 0x04;
/// 直接点亮 WS2812B：`buf[2..4]` = R,G,B。
pub const CMD_SET_RGB: u8 = 0x05;
/// 相对鼠标：`buf[2..5]` = 4 字节相对鼠标报文。
pub const CMD_MOUSE_REL: u8 = 0x07;
/// USB 切换（电源/数据线切换），子命令放 `buf[2]`。
pub const CMD_USB_SWITCH: u8 = 0x6F;

// ---- USB 切换子命令 --------------------------------------------------------

/// 信号线悬空 + 断电。
pub const SWITCH_FLOAT: u8 = 0;
/// 切到上位机（本机）一侧，供电接通。
pub const SWITCH_MASTER: u8 = 1;
/// 切到被控机一侧，供电接通。
pub const SWITCH_TARGET: u8 = 2;
/// 查询 GPIO 状态。
pub const SWITCH_QUERY: u8 = 3;

// ---- 修饰键位 --------------------------------------------------------------

pub const MOD_LCTRL: u8 = 0x01;
pub const MOD_LSHIFT: u8 = 0x02;
pub const MOD_LALT: u8 = 0x04;
pub const MOD_LGUI: u8 = 0x08;
pub const MOD_RCTRL: u8 = 0x10;
pub const MOD_RSHIFT: u8 = 0x20;
pub const MOD_RALT: u8 = 0x40;
pub const MOD_RGUI: u8 = 0x80;

// ---- 鼠标按键位 ------------------------------------------------------------

pub const BTN_LEFT: u8 = 0x01;
pub const BTN_RIGHT: u8 = 0x02;
pub const BTN_MIDDLE: u8 = 0x04;
pub const BTN_BACK: u8 = 0x08;
pub const BTN_FORWARD: u8 = 0x10;

// ---- MCU 状态位（命令 0x03 应答的 buf[3]）---------------------------------

/// MCU 初始化完成。
pub const FLAG_READY: u8 = 0x01;
/// USB1（主机侧）已枚举。
pub const FLAG_USB1: u8 = 0x02;
/// USB2（被控侧）已枚举。
pub const FLAG_USB2: u8 = 0x04;
/// 被控端正在读取键盘数据。
pub const FLAG_KBD_ACTIVE: u8 = 0x08;
/// 被控端正在读取鼠标数据。
pub const FLAG_MOUSE_ACTIVE: u8 = 0x10;

// ---- 打包 ------------------------------------------------------------------

fn base(cmd: u8) -> [u8; PACKET_LEN] {
    let mut buf = [0u8; PACKET_LEN];
    buf[0] = cmd;
    buf
}

/// 键盘报文：`modifiers` 是修饰键位，`keys` 是最多 6 个 HID 键码。
pub fn keyboard_packet(modifiers: u8, keys: &[u8]) -> [u8; PACKET_LEN] {
    let mut buf = base(CMD_KEYBOARD);
    buf[2] = modifiers;
    buf[3] = 0; // OEM 保留
    for (i, k) in keys.iter().take(6).enumerate() {
        buf[4 + i] = *k;
    }
    buf
}

/// 绝对鼠标报文：坐标 0..=0x7FFF，小端。
pub fn abs_mouse_packet(buttons: u8, x: u16, y: u16, wheel: i8) -> [u8; PACKET_LEN] {
    let x = x.min(ABS_MAX);
    let y = y.min(ABS_MAX);
    let mut buf = base(CMD_MOUSE_ABS);
    buf[2] = buttons;
    buf[3] = (x & 0xFF) as u8;
    buf[4] = (x >> 8) as u8;
    buf[5] = (y & 0xFF) as u8;
    buf[6] = (y >> 8) as u8;
    buf[7] = wheel as u8;
    buf
}

/// 相对鼠标报文：位移与滚轮都是 int8（-127..=127）。
pub fn rel_mouse_packet(buttons: u8, dx: i8, dy: i8, wheel: i8) -> [u8; PACKET_LEN] {
    let mut buf = base(CMD_MOUSE_REL);
    buf[2] = buttons;
    buf[3] = dx as u8;
    buf[4] = dy as u8;
    buf[5] = wheel as u8;
    buf
}

/// 读状态（LED + MCU 标志）。
pub fn read_status_packet() -> [u8; PACKET_LEN] {
    base(CMD_READ_STATUS)
}

/// 软复位 MCU。
pub fn reset_packet() -> [u8; PACKET_LEN] {
    base(CMD_RESET_MCU)
}

/// 直接写 WS2812B 颜色（固件里 LED 处于自动模式时会被状态色覆盖）。
pub fn rgb_packet(r: u8, g: u8, b: u8) -> [u8; PACKET_LEN] {
    let mut buf = base(CMD_SET_RGB);
    buf[2] = r;
    buf[3] = g;
    buf[4] = b;
    buf
}

/// USB 切换 / 查询。
pub fn switch_packet(sub: u8) -> [u8; PACKET_LEN] {
    let mut buf = base(CMD_USB_SWITCH);
    buf[2] = sub;
    buf
}

// ---- 解析 ------------------------------------------------------------------

/// 命令 0x03 的应答。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusReport {
    /// 键盘 LED 位：bit0=Num，bit1=Caps，bit2=Scroll。
    pub leds: u8,
    /// MCU 状态位，见 `FLAG_*`。
    pub flags: u8,
    /// LED 是否处于自动模式（固件当前恒为 1）。
    pub led_auto: bool,
}

impl StatusReport {
    pub fn num_lock(&self) -> bool {
        self.leds & 0x01 != 0
    }
    pub fn caps_lock(&self) -> bool {
        self.leds & 0x02 != 0
    }
    pub fn scroll_lock(&self) -> bool {
        self.leds & 0x04 != 0
    }
    pub fn ready(&self) -> bool {
        self.flags & FLAG_READY != 0
    }
    pub fn usb1_ok(&self) -> bool {
        self.flags & FLAG_USB1 != 0
    }
    pub fn usb2_ok(&self) -> bool {
        self.flags & FLAG_USB2 != 0
    }
    pub fn kbd_active(&self) -> bool {
        self.flags & FLAG_KBD_ACTIVE != 0
    }
    pub fn mouse_active(&self) -> bool {
        self.flags & FLAG_MOUSE_ACTIVE != 0
    }
}

/// 解析命令 0x03 应答；不是该命令的应答则返回 `None`。
pub fn parse_status(buf: &[u8]) -> Option<StatusReport> {
    if buf.len() < PACKET_LEN || buf[0] != CMD_READ_STATUS {
        return None;
    }
    Some(StatusReport {
        leds: buf[2],
        flags: buf[3],
        led_auto: buf[4] != 0,
    })
}

/// 命令 0x6F 子命令 3（查询）的应答。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchReport {
    /// PB4：电源（1=接通）。
    pub power: bool,
    /// PB7：数据线方向（1=指向被控端）。
    pub direction_target: bool,
    /// PA12：EN#，低有效（0=使能）。
    pub enabled: bool,
}

/// 解析 0x6F / 子命令 3 的应答。
pub fn parse_switch(buf: &[u8]) -> Option<SwitchReport> {
    if buf.len() < PACKET_LEN || buf[0] != CMD_USB_SWITCH || buf[2] != SWITCH_QUERY {
        return None;
    }
    Some(SwitchReport {
        power: buf[3] != 0,
        direction_target: buf[4] != 0,
        enabled: buf[5] == 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 键盘报文布局与固件一致() {
        let p = keyboard_packet(MOD_LCTRL | MOD_LSHIFT, &[0x04, 0x05]);
        assert_eq!(p[0], CMD_KEYBOARD);
        assert_eq!(p[1], 0x00);
        assert_eq!(p[2], 0x03);
        assert_eq!(p[3], 0x00);
        assert_eq!(&p[4..10], &[0x04, 0x05, 0, 0, 0, 0]);
    }

    #[test]
    fn 键盘报文最多六个键() {
        let p = keyboard_packet(0, &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&p[4..10], &[1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn 绝对鼠标坐标小端且有上限() {
        let p = abs_mouse_packet(BTN_LEFT, 0x1234, 0x7FFF, -1);
        assert_eq!(p[0], CMD_MOUSE_ABS);
        assert_eq!(p[2], BTN_LEFT);
        assert_eq!((p[3], p[4]), (0x34, 0x12));
        assert_eq!((p[5], p[6]), (0xFF, 0x7F));
        assert_eq!(p[7], 0xFF);

        let clamped = abs_mouse_packet(0, 0xFFFF, 0xFFFF, 0);
        assert_eq!((clamped[3], clamped[4]), (0xFF, 0x7F));
        assert_eq!((clamped[5], clamped[6]), (0xFF, 0x7F));
    }

    #[test]
    fn 相对鼠标负位移按补码下发() {
        let p = rel_mouse_packet(BTN_RIGHT, -5, 7, -1);
        assert_eq!(p[0], CMD_MOUSE_REL);
        assert_eq!(p[2], BTN_RIGHT);
        assert_eq!(p[3], 0xFB);
        assert_eq!(p[4], 0x07);
        assert_eq!(p[5], 0xFF);
    }

    #[test]
    fn 状态应答解析() {
        let mut resp = [0u8; PACKET_LEN];
        resp[0] = CMD_READ_STATUS;
        resp[2] = 0b011;
        resp[3] = FLAG_READY | FLAG_USB1 | FLAG_MOUSE_ACTIVE;
        resp[4] = 1;
        let st = parse_status(&resp).unwrap();
        assert!(st.caps_lock() && st.num_lock() && !st.scroll_lock());
        assert!(st.ready() && st.usb1_ok() && !st.usb2_ok());
        assert!(st.mouse_active() && !st.kbd_active());
        assert!(st.led_auto);
    }

    #[test]
    fn 忽略非状态应答() {
        let mut resp = [0u8; PACKET_LEN];
        resp[0] = CMD_KEYBOARD;
        assert!(parse_status(&resp).is_none());
        assert!(parse_status(&[]).is_none());
    }

    #[test]
    fn 切换状态应答解析() {
        let mut resp = [0u8; PACKET_LEN];
        resp[0] = CMD_USB_SWITCH;
        resp[2] = SWITCH_QUERY;
        resp[3] = 1;
        resp[4] = 0;
        resp[5] = 0;
        let sw = parse_switch(&resp).unwrap();
        assert!(sw.power);
        assert!(!sw.direction_target);
        assert!(sw.enabled);
    }

    #[test]
    fn 固件命令码对齐() {
        assert_eq!(rgb_packet(1, 2, 3)[..5], [CMD_SET_RGB, 0, 1, 2, 3]);
        assert_eq!(switch_packet(SWITCH_TARGET)[..3], [
            CMD_USB_SWITCH,
            0,
            SWITCH_TARGET
        ]);
        assert_eq!(read_status_packet()[0], 0x03);
        assert_eq!(reset_packet()[0], 0x04);
    }
}
