//! 键盘 / 鼠标状态机：把本机输入折算成固件认的 10 字节报文。
//!
//! 键盘是标准 6KRO：修饰键并进修饰字节，普通键最多 6 个同时按下（与固件
//! 上传给被控端的 HID 报文一致）。鼠标两种模式：绝对（坐标 0..=0x7FFF）
//! 与相对（int8 位移，超过 ±127 自动分片）。

use winit::event::MouseButton;
use winit::keyboard::KeyCode;

use crate::keymap::hid_usage;
use crate::protocol::*;

/// 6KRO 上限。
pub const MAX_KEYS: usize = 6;

#[derive(Debug, Default)]
pub struct KeyboardState {
    modifiers: u8,
    keys: Vec<KeyCode>,
}

#[allow(dead_code)]
impl KeyboardState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn modifiers(&self) -> u8 {
        self.modifiers
    }

    pub fn keys(&self) -> &[KeyCode] {
        &self.keys
    }

    pub fn set_modifier(&mut self, bit: u8, down: bool) {
        if down {
            self.modifiers |= bit;
        } else {
            self.modifiers &= !bit;
        }
    }

    /// 按下一个普通键；返回状态是否发生变化（需要重发报文）。
    pub fn press(&mut self, code: KeyCode) -> bool {
        if self.keys.contains(&code) || self.keys.len() >= MAX_KEYS {
            return false;
        }
        if hid_usage(code).is_none() {
            return false;
        }
        self.keys.push(code);
        true
    }

    /// 松开一个普通键。
    pub fn release(&mut self, code: KeyCode) -> bool {
        if let Some(pos) = self.keys.iter().position(|k| *k == code) {
            self.keys.remove(pos);
            return true;
        }
        false
    }

    /// 释放所有键（切窗口、断连时用，避免被控端卡键）。
    pub fn release_all(&mut self) {
        self.keys.clear();
        self.modifiers = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.modifiers == 0
    }

    /// 生成当前状态的键盘报文。
    pub fn packet(&self) -> [u8; PACKET_LEN] {
        let codes: Vec<u8> = self.keys.iter().filter_map(|k| hid_usage(*k)).collect();
        keyboard_packet(self.modifiers, &codes)
    }
}

/// 鼠标按键位。
pub fn button_bit(button: MouseButton) -> Option<u8> {
    Some(match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
        MouseButton::Back => BTN_BACK,
        MouseButton::Forward => BTN_FORWARD,
        MouseButton::Other(_) => return None,
    })
}

#[derive(Debug)]
pub struct MouseState {
    pub buttons: u8,
    /// 绝对坐标（0..=0x7FFF）。初始值是哨兵：保证第一次定位一定会下发。
    pub x: u16,
    pub y: u16,
}

impl Default for MouseState {
    fn default() -> Self {
        Self::new()
    }
}

impl MouseState {
    pub fn new() -> Self {
        Self {
            buttons: 0,
            // 0xFFFF 超出协议上限，只有「第一次真的收到鼠标位置」才会被覆盖，
            // 这样点到屏幕左上角 (0,0) 也能发出去。
            x: u16::MAX,
            y: u16::MAX,
        }
    }

    pub fn set_button(&mut self, bit: u8, down: bool) {
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
    }

    pub fn release_all(&mut self) {
        self.buttons = 0;
    }

    /// 把归一化坐标（0..1）写入绝对坐标；返回是否真的动了。
    /// 屏幕外或非法值会被夹到边界上，和 Web 版 `Math.max/min` 行为一致。
    pub fn set_abs_normalized(&mut self, nx: f32, ny: f32) -> bool {
        let nx = nx.clamp(0.0, 1.0);
        let ny = ny.clamp(0.0, 1.0);
        let x = (nx * ABS_MAX as f32).round() as u16;
        let y = (ny * ABS_MAX as f32).round() as u16;
        if x == self.x && y == self.y {
            return false;
        }
        self.x = x;
        self.y = y;
        true
    }

    pub fn abs_packet(&self, wheel: i8) -> [u8; PACKET_LEN] {
        abs_mouse_packet(self.buttons, self.x, self.y, wheel)
    }

    pub fn rel_packet(&self, dx: i8, dy: i8, wheel: i8) -> [u8; PACKET_LEN] {
        rel_mouse_packet(self.buttons, dx, dy, wheel)
    }
}

/// 把一次相对位移切成若干 int8 分片（与 Web 版 `_sendRel` 相同策略）。
///
/// 返回值里前面的分片滚轮一律为 0，滚轮只挂在最后一片上。
pub fn split_rel(dx: f32, dy: f32) -> Vec<(i8, i8)> {
    let mut x = dx;
    let mut y = dy;
    let mut out = Vec::new();
    // 防止异常大的位移导致死循环
    let mut guard = 0;
    while x.abs() > 127.0 || y.abs() > 127.0 {
        let sx = x.clamp(-127.0, 127.0).round() as i8;
        let sy = y.clamp(-127.0, 127.0).round() as i8;
        out.push((sx, sy));
        x -= sx as f32;
        y -= sy as f32;
        guard += 1;
        if guard > 64 {
            break;
        }
    }
    out.push((
        x.round().clamp(-127.0, 127.0) as i8,
        y.round().clamp(-127.0, 127.0) as i8,
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 六个键封顶且保持按下顺序() {
        let mut kb = KeyboardState::new();
        assert!(kb.press(KeyCode::KeyA));
        assert!(kb.press(KeyCode::KeyB));
        assert!(kb.press(KeyCode::KeyC));
        assert!(kb.press(KeyCode::KeyD));
        assert!(kb.press(KeyCode::KeyE));
        assert!(kb.press(KeyCode::KeyF));
        assert!(!kb.press(KeyCode::KeyG), "第 7 个键应被丢弃");
        assert_eq!(kb.packet()[4..10], [0x04, 0x05, 0x06, 0x07, 0x08, 0x09]);
    }

    #[test]
    fn 重复按下不重复占槽() {
        let mut kb = KeyboardState::new();
        assert!(kb.press(KeyCode::KeyA));
        assert!(!kb.press(KeyCode::KeyA));
        assert_eq!(kb.keys().len(), 1);
    }

    #[test]
    fn 修饰键与普通键可以并存() {
        let mut kb = KeyboardState::new();
        kb.set_modifier(MOD_LCTRL, true);
        kb.press(KeyCode::KeyC);
        let p = kb.packet();
        assert_eq!(p[2], MOD_LCTRL);
        assert_eq!(p[4], 0x06);
        kb.set_modifier(MOD_LCTRL, false);
        assert_eq!(kb.packet()[2], 0);
    }

    #[test]
    fn 未映射的键不进报文() {
        let mut kb = KeyboardState::new();
        assert!(!kb.press(KeyCode::Fn));
        assert_eq!(kb.packet()[4..10], [0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn 归一化坐标映射到十五位() {
        let mut m = MouseState::new();
        assert!(m.set_abs_normalized(0.0, 0.0));
        assert_eq!((m.x, m.y), (0, 0));
        assert!(m.set_abs_normalized(1.0, 1.0));
        assert_eq!((m.x, m.y), (ABS_MAX, ABS_MAX));
        assert!(m.set_abs_normalized(0.5, 0.5));
        assert_eq!(m.x, 16384);
        // 越界夹紧
        m.set_abs_normalized(-1.0, 2.0);
        assert_eq!((m.x, m.y), (0, ABS_MAX));
        // 没动就不重发
        assert!(!m.set_abs_normalized(0.0, 1.0));
    }

    #[test]
    fn 相对位移超过一百二十七要分片() {
        let chunks = split_rel(300.0, 0.0);
        assert_eq!(chunks, vec![(127, 0), (127, 0), (46, 0)]);
        let chunks = split_rel(-300.0, 10.0);
        assert_eq!(chunks, vec![(-127, 10), (-127, 0), (-46, 0)]);
        let chunks = split_rel(0.4, -0.4);
        assert_eq!(chunks, vec![(0, 0)]);
    }

    #[test]
    fn 鼠标按键位与固件一致() {
        assert_eq!(button_bit(MouseButton::Left), Some(BTN_LEFT));
        assert_eq!(button_bit(MouseButton::Right), Some(BTN_RIGHT));
        assert_eq!(button_bit(MouseButton::Back), Some(BTN_BACK));
    }
}
