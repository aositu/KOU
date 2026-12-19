//! 键盘通道实验：直接往 KVM 卡发键盘报文，用来定位「鼠标能动但键盘不动」。
//!
//! 用法：
//!   key_probe <1|6> <hold_ms> <repeat> [modifier_hex] [keycode_hex ...]
//!
//! 例：`key_probe 1 60 1 08` → 命令 1（标准键盘报文），按住 60ms，发一次 Win 键
//!     `key_probe 6 60 1 08` → 命令 6（固件里带回弹的那种），发一次 Win 键

use std::thread::sleep;
use std::time::Duration;

const VENDOR_ID: u16 = 0x413D;
const PRODUCT_ID: u16 = 0x2107;
const PACKET_LEN: usize = 10;
const OUT_BUF_LEN: usize = PACKET_LEN + 1;

fn hex(s: &str) -> u8 {
    u8::from_str_radix(s.trim_start_matches("0x"), 16).expect("不是十六进制")
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 3 {
        eprintln!("用法: key_probe <1|6> <hold_ms> <repeat> [modifier_hex] [keycodes_hex...]");
        std::process::exit(2);
    }
    let cmd: u8 = a[0].parse().unwrap();
    let hold: u64 = a[1].parse().unwrap();
    let repeat: usize = a[2].parse().unwrap();
    let mods: u8 = a.get(3).map(|s| hex(s)).unwrap_or(0);
    let keys: Vec<u8> = a.iter().skip(4).map(|s| hex(s)).collect();

    let api = hidapi::HidApi::new().expect("hidapi 初始化失败");
    let dev = api
        .open(VENDOR_ID, PRODUCT_ID)
        .expect("打不开 KVM 卡（GUI 是否还在运行？）");

    // 报文布局与固件一致：buf[1]=命令，buf[2] 保留，HID 8 字节从 buf[3] 开始
    let mut press = [0u8; OUT_BUF_LEN];
    press[1] = cmd;
    press[3] = mods;
    press[4] = 0;
    for i in 0..6 {
        press[5 + i] = *keys.get(i).unwrap_or(&0);
    }
    let mut rel = [0u8; OUT_BUF_LEN];
    rel[1] = cmd;

    for n in 0..repeat {
        dev.write(&press).expect("写入失败");
        sleep(Duration::from_millis(hold));
        dev.write(&rel).expect("写入失败");
        println!(
            "第 {} 次：cmd={} hold={}ms mods={:#04x} keys={:?}",
            n + 1,
            cmd,
            hold,
            mods,
            keys
        );
        sleep(Duration::from_millis(150));
    }
    println!("完成");
}
