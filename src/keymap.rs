//! winit 物理键（`KeyCode`，相当于浏览器的 `KeyboardEvent.code`）→ USB HID 键码。
//!
//! 与 `WebClient/js/kbd.js` 的 `HID_CODE` / `MOD_KEY_BITS` 表逐项对应，
//! 补上了浏览器语义表里没有的少量键（Numpad 等已覆盖）。
//! HID 键码见 USB HID Usage Tables 第 7 章（Keyboard/Keypad）。

use winit::keyboard::KeyCode;

use crate::protocol::*;

/// 修饰键 → 修饰位。这一类键不进 6 个键码槽，而是并进修饰字节。
pub fn modifier_bit(code: KeyCode) -> Option<u8> {
    Some(match code {
        KeyCode::ControlLeft => MOD_LCTRL,
        KeyCode::ControlRight => MOD_RCTRL,
        KeyCode::ShiftLeft => MOD_LSHIFT,
        KeyCode::ShiftRight => MOD_RSHIFT,
        KeyCode::AltLeft => MOD_LALT,
        KeyCode::AltRight => MOD_RALT,
        KeyCode::SuperLeft => MOD_LGUI,
        KeyCode::SuperRight => MOD_RGUI,
        _ => return None,
    })
}

/// 普通键 → HID 键码。
pub fn hid_usage(code: KeyCode) -> Option<u8> {
    Some(match code {
        // 字母
        KeyCode::KeyA => 0x04,
        KeyCode::KeyB => 0x05,
        KeyCode::KeyC => 0x06,
        KeyCode::KeyD => 0x07,
        KeyCode::KeyE => 0x08,
        KeyCode::KeyF => 0x09,
        KeyCode::KeyG => 0x0A,
        KeyCode::KeyH => 0x0B,
        KeyCode::KeyI => 0x0C,
        KeyCode::KeyJ => 0x0D,
        KeyCode::KeyK => 0x0E,
        KeyCode::KeyL => 0x0F,
        KeyCode::KeyM => 0x10,
        KeyCode::KeyN => 0x11,
        KeyCode::KeyO => 0x12,
        KeyCode::KeyP => 0x13,
        KeyCode::KeyQ => 0x14,
        KeyCode::KeyR => 0x15,
        KeyCode::KeyS => 0x16,
        KeyCode::KeyT => 0x17,
        KeyCode::KeyU => 0x18,
        KeyCode::KeyV => 0x19,
        KeyCode::KeyW => 0x1A,
        KeyCode::KeyX => 0x1B,
        KeyCode::KeyY => 0x1C,
        KeyCode::KeyZ => 0x1D,

        // 数字主键区
        KeyCode::Digit1 => 0x1E,
        KeyCode::Digit2 => 0x1F,
        KeyCode::Digit3 => 0x20,
        KeyCode::Digit4 => 0x21,
        KeyCode::Digit5 => 0x22,
        KeyCode::Digit6 => 0x23,
        KeyCode::Digit7 => 0x24,
        KeyCode::Digit8 => 0x25,
        KeyCode::Digit9 => 0x26,
        KeyCode::Digit0 => 0x27,

        // 控制
        KeyCode::Enter => 0x28,
        KeyCode::Escape => 0x29,
        KeyCode::Backspace => 0x2A,
        KeyCode::Tab => 0x2B,
        KeyCode::Space => 0x2C,

        // 符号
        KeyCode::Minus => 0x2D,
        KeyCode::Equal => 0x2E,
        KeyCode::BracketLeft => 0x2F,
        KeyCode::BracketRight => 0x30,
        KeyCode::Backslash => 0x31,
        KeyCode::Semicolon => 0x33,
        KeyCode::Quote => 0x34,
        KeyCode::Backquote => 0x35,
        KeyCode::Comma => 0x36,
        KeyCode::Period => 0x37,
        KeyCode::Slash => 0x38,
        KeyCode::IntlBackslash => 0x64, // 非美式 \|
        KeyCode::IntlRo => 0x87,
        KeyCode::IntlYen => 0x89,

        // 锁定 / 功能
        KeyCode::CapsLock => 0x39,
        KeyCode::F1 => 0x3A,
        KeyCode::F2 => 0x3B,
        KeyCode::F3 => 0x3C,
        KeyCode::F4 => 0x3D,
        KeyCode::F5 => 0x3E,
        KeyCode::F6 => 0x3F,
        KeyCode::F7 => 0x40,
        KeyCode::F8 => 0x41,
        KeyCode::F9 => 0x42,
        KeyCode::F10 => 0x43,
        KeyCode::F11 => 0x44,
        KeyCode::F12 => 0x45,
        KeyCode::F13 => 0x68,
        KeyCode::F14 => 0x69,
        KeyCode::F15 => 0x6A,
        KeyCode::F16 => 0x6B,
        KeyCode::F17 => 0x6C,
        KeyCode::F18 => 0x6D,
        KeyCode::F19 => 0x6E,
        KeyCode::F20 => 0x6F,
        KeyCode::F21 => 0x70,
        KeyCode::F22 => 0x71,
        KeyCode::F23 => 0x72,
        KeyCode::F24 => 0x73,

        KeyCode::PrintScreen => 0x46,
        KeyCode::ScrollLock => 0x47,
        KeyCode::Pause => 0x48,

        // 编辑键区
        KeyCode::Insert => 0x49,
        KeyCode::Home => 0x4A,
        KeyCode::PageUp => 0x4B,
        KeyCode::Delete => 0x4C,
        KeyCode::End => 0x4D,
        KeyCode::PageDown => 0x4E,

        // 方向键
        KeyCode::ArrowRight => 0x4F,
        KeyCode::ArrowLeft => 0x50,
        KeyCode::ArrowDown => 0x51,
        KeyCode::ArrowUp => 0x52,

        // 小键盘
        KeyCode::NumLock => 0x53,
        KeyCode::NumpadDivide => 0x54,
        KeyCode::NumpadMultiply => 0x55,
        KeyCode::NumpadSubtract => 0x56,
        KeyCode::NumpadAdd => 0x57,
        KeyCode::NumpadEnter => 0x58,
        KeyCode::Numpad1 => 0x59,
        KeyCode::Numpad2 => 0x5A,
        KeyCode::Numpad3 => 0x5B,
        KeyCode::Numpad4 => 0x5C,
        KeyCode::Numpad5 => 0x5D,
        KeyCode::Numpad6 => 0x5E,
        KeyCode::Numpad7 => 0x5F,
        KeyCode::Numpad8 => 0x60,
        KeyCode::Numpad9 => 0x61,
        KeyCode::Numpad0 => 0x62,
        KeyCode::NumpadDecimal => 0x63,
        KeyCode::NumpadEqual => 0x67,
        KeyCode::NumpadComma => 0x85,

        // 菜单 / 系统
        KeyCode::ContextMenu => 0x65,
        KeyCode::Power => 0x66,

        // 日文键盘
        KeyCode::KanaMode | KeyCode::Lang1 => 0x88,
        KeyCode::Lang2 => 0x90,
        KeyCode::Lang3 => 0x91,
        KeyCode::Lang4 => 0x8A,
        KeyCode::Lang5 => 0x8B,
        KeyCode::Convert => 0x8A,
        KeyCode::NonConvert => 0x8B,

        _ => return None,
    })
}

/// 单个字符 → (HID 键码, 是否需要 Shift)。用于剪贴板逐字发送。
///
/// 只支持 US 布局可打出的 ASCII；中文等字符无法用 HID 直发（被控端没有输入法
/// 上下文），调用方应跳过并提示。
pub fn char_usage(ch: char) -> Option<(u8, bool)> {
    Some(match ch {
        'a'..='z' => (0x04 + (ch as u8 - b'a'), false),
        'A'..='Z' => (0x04 + (ch as u8 - b'A'), true),
        '1'..='9' => (0x1E + (ch as u8 - b'1'), false),
        '0' => (0x27, false),
        ' ' => (0x2C, false),
        '\n' | '\r' => (0x28, false),
        '\t' => (0x2B, false),
        // 无 Shift
        '-' => (0x2D, false),
        '=' => (0x2E, false),
        '[' => (0x2F, false),
        ']' => (0x30, false),
        '\\' => (0x31, false),
        ';' => (0x33, false),
        '\'' => (0x34, false),
        '`' => (0x35, false),
        ',' => (0x36, false),
        '.' => (0x37, false),
        '/' => (0x38, false),
        // 需要 Shift
        '_' => (0x2D, true),
        '+' => (0x2E, true),
        '{' => (0x2F, true),
        '}' => (0x30, true),
        '|' => (0x31, true),
        ':' => (0x33, true),
        '"' => (0x34, true),
        '~' => (0x35, true),
        '<' => (0x36, true),
        '>' => (0x37, true),
        '?' => (0x38, true),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 修饰键走修饰位不走键码槽() {
        assert_eq!(modifier_bit(KeyCode::ControlLeft), Some(MOD_LCTRL));
        assert_eq!(modifier_bit(KeyCode::SuperRight), Some(MOD_RGUI));
        assert_eq!(hid_usage(KeyCode::ControlLeft), None);
        assert_eq!(modifier_bit(KeyCode::KeyA), None);
    }

    #[test]
    fn 常用键映射抽查() {
        assert_eq!(hid_usage(KeyCode::KeyA), Some(0x04));
        assert_eq!(hid_usage(KeyCode::Digit1), Some(0x1E));
        assert_eq!(hid_usage(KeyCode::Enter), Some(0x28));
        assert_eq!(hid_usage(KeyCode::CapsLock), Some(0x39));
        assert_eq!(hid_usage(KeyCode::F12), Some(0x45));
        assert_eq!(hid_usage(KeyCode::ArrowUp), Some(0x52));
        assert_eq!(hid_usage(KeyCode::NumpadEnter), Some(0x58));
        assert_eq!(hid_usage(KeyCode::ContextMenu), Some(0x65));
    }

    #[test]
    fn 字符映射覆盖大小写与符号() {
        assert_eq!(char_usage('a'), Some((0x04, false)));
        assert_eq!(char_usage('A'), Some((0x04, true)));
        assert_eq!(char_usage('0'), Some((0x27, false)));
        assert_eq!(char_usage('!'), Some((0x1E, true)));
        assert_eq!(char_usage('\n'), Some((0x28, false)));
        assert_eq!(char_usage('中'), None);
    }
}
