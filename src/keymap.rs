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

/// 主键名字（小写）→ HID 键码。快捷库的手输表达式用得上。
fn hid_by_name(name: &str) -> Option<u8> {
    let n = name.trim().to_ascii_lowercase();
    let named = match n.as_str() {
        "esc" | "escape" => 0x29,
        "tab" => 0x2B,
        "enter" | "return" => 0x28,
        "space" => 0x2C,
        "backspace" | "bksp" => 0x2A,
        "delete" | "del" => 0x4C,
        "insert" | "ins" => 0x49,
        "home" => 0x4A,
        "end" => 0x4D,
        "pageup" | "pgup" => 0x4B,
        "pagedown" | "pgdn" => 0x4E,
        "up" | "arrowup" => 0x52,
        "down" | "arrowdown" => 0x51,
        "left" | "arrowleft" => 0x50,
        "right" | "arrowright" => 0x4F,
        "printscreen" | "prtsc" | "prtscr" => 0x46,
        "capslock" | "caps" => 0x39,
        "numlock" | "num" => 0x53,
        "scrolllock" | "scroll" | "scrl" => 0x47,
        "pause" => 0x48,
        "menu" | "apps" => 0x65,
        "minus" | "-" => 0x2D,
        "equal" | "=" => 0x2E,
        "comma" | "," => 0x36,
        "period" | "." => 0x37,
        "slash" | "/" => 0x38,
        "semicolon" | ";" => 0x33,
        "quote" | "'" => 0x34,
        "backslash" | "\\" => 0x31,
        "bracketleft" | "[" => 0x2F,
        "bracketright" | "]" => 0x30,
        "backquote" | "`" => 0x35,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    if let Some(rest) = n.strip_prefix('f') {
        if let Ok(num) = rest.parse::<u8>() {
            if (1..=12).contains(&num) {
                return Some(0x3A + num - 1);
            }
        }
    }
    let mut chars = n.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match c {
        'a'..='z' => Some(0x04 + (c as u8 - b'a')),
        '1'..='9' => Some(0x1E + (c as u8 - b'1')),
        '0' => Some(0x27),
        _ => None,
    }
}

/// 解析 `"ctrl+shift+esc"` / `"win+r"` / `"ctrl+alt+del"` 这种组合键表达式。
///
/// 返回 `(修饰位, HID 键码)`。只取一个主键（HID 键码槽有 6 个，但快捷库
/// 目前只用来触发系统快捷键，一个就够）；主键缺失或写错返回 `None`。
pub fn parse_combo(expr: &str) -> Option<(u8, u8)> {
    let mut mods = 0u8;
    let mut key: Option<u8> = None;
    for part in expr.split('+') {
        let p = part.trim().to_ascii_lowercase();
        if p.is_empty() {
            continue;
        }
        let bit = match p.as_str() {
            "ctrl" | "control" | "ctl" => Some(MOD_LCTRL),
            "alt" => Some(MOD_LALT),
            "shift" => Some(MOD_LSHIFT),
            "win" | "cmd" | "super" | "meta" | "gui" => Some(MOD_LGUI),
            _ => None,
        };
        match bit {
            Some(b) => mods |= b,
            // 逗号分隔别名："ctrl,shift,esc" 也认
            None => match hid_by_name(&p) {
                Some(k) => key = Some(k),
                None => {
                    for sub in p.split(',') {
                        if let Some(b) = match sub.trim() {
                            "ctrl" | "control" | "ctl" => Some(MOD_LCTRL),
                            "alt" => Some(MOD_LALT),
                            "shift" => Some(MOD_LSHIFT),
                            "win" | "cmd" | "super" | "meta" | "gui" => Some(MOD_LGUI),
                            _ => None,
                        } {
                            mods |= b;
                        } else if let Some(k) = hid_by_name(sub) {
                            key = Some(k);
                        }
                    }
                }
            },
        }
    }
    key.map(|k| (mods, k))
}

/// 反向：`(修饰位, HID 键码)` → 给人看的组合键名（`Ctrl+Alt+Del`）。
pub fn combo_label(mods: u8, key: u8) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if mods & MOD_LCTRL != 0 {
        parts.push("Ctrl");
    }
    if mods & MOD_LALT != 0 {
        parts.push("Alt");
    }
    if mods & MOD_LSHIFT != 0 {
        parts.push("Shift");
    }
    if mods & MOD_LGUI != 0 {
        parts.push("Win");
    }
    let name = match key {
        0x28 => "Enter",
        0x29 => "Esc",
        0x2A => "Backspace",
        0x2B => "Tab",
        0x2C => "Space",
        0x39 => "CapsLock",
        0x46 => "PrtSc",
        0x47 => "ScrollLock",
        0x49 => "Insert",
        0x4A => "Home",
        0x4B => "PgUp",
        0x4C => "Del",
        0x4D => "End",
        0x4E => "PgDn",
        0x4F => "Right",
        0x50 => "Left",
        0x51 => "Down",
        0x52 => "Up",
        0x53 => "NumLock",
        0x04..=0x1D => {
            parts.push(match key {
                0x04 => "A",
                0x05 => "B",
                0x06 => "C",
                0x07 => "D",
                0x08 => "E",
                0x09 => "F",
                0x0A => "G",
                0x0B => "H",
                0x0C => "I",
                0x0D => "J",
                0x0E => "K",
                0x0F => "L",
                0x10 => "M",
                0x11 => "N",
                0x12 => "O",
                0x13 => "P",
                0x14 => "Q",
                0x15 => "R",
                0x16 => "S",
                0x17 => "T",
                0x18 => "U",
                0x19 => "V",
                0x1A => "W",
                0x1B => "X",
                0x1C => "Y",
                _ => "Z",
            });
            return parts.join("+");
        }
        0x1E..=0x27 => {
            parts.push(match key {
                0x1E => "1",
                0x1F => "2",
                0x20 => "3",
                0x21 => "4",
                0x22 => "5",
                0x23 => "6",
                0x24 => "7",
                0x25 => "8",
                0x26 => "9",
                _ => "0",
            });
            return parts.join("+");
        }
        0x3A..=0x45 => {
            parts.push(match key {
                0x3A => "F1",
                0x3B => "F2",
                0x3C => "F3",
                0x3D => "F4",
                0x3E => "F5",
                0x3F => "F6",
                0x40 => "F7",
                0x41 => "F8",
                0x42 => "F9",
                0x43 => "F10",
                0x44 => "F11",
                _ => "F12",
            });
            return parts.join("+");
        }
        _ => return format!("{}+0x{key:02X}", parts.join("+")),
    };
    parts.push(name);
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 组合键表达式解析() {
        assert_eq!(parse_combo("ctrl+shift+esc"), Some((MOD_LCTRL | MOD_LSHIFT, 0x29)));
        assert_eq!(parse_combo("Win+R"), Some((MOD_LGUI, 0x15)));
        assert_eq!(parse_combo("ctrl + alt + del"), Some((MOD_LCTRL | MOD_LALT, 0x4C)));
        assert_eq!(parse_combo("ctrl,shift,f5"), Some((MOD_LCTRL | MOD_LSHIFT, 0x3E)));
        assert_eq!(parse_combo("esc"), Some((0, 0x29)));
        assert_eq!(parse_combo("ctrl+"), None);
        assert_eq!(parse_combo("ctrl+nonsense"), None);
    }

    #[test]
    fn 组合键名字往返一致() {
        let cases = [
            (MOD_LCTRL | MOD_LSHIFT, 0x29u8),
            (MOD_LGUI, 0x15),
            (MOD_LCTRL | MOD_LALT, 0x4C),
            (0, 0x3A),
        ];
        for (mods, key) in cases {
            let label = combo_label(mods, key);
            assert_eq!(parse_combo(&label), Some((mods, key)), "label={label}");
        }
    }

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
