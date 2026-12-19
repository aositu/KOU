// 临时探针：用 IOHID 打开 KVM 卡，看它到底跑的是哪版固件、懂不懂 10 字节命令。
use hidapi::{HidApi, HidDevice};

fn dump(dev: &HidDevice, tag: &str) {
    println!("---- {tag} ----");
    println!("manufacturer = {:?}", dev.get_manufacturer_string().ok());
    println!("product      = {:?}", dev.get_product_string().ok());
    println!("serial       = {:?}", dev.get_serial_number_string().ok());
    let mut desc = [0u8; 1024];
    if let Ok(n) = dev.get_report_descriptor(&mut desc) {
        let desc = &desc[..n];
        println!("report descriptor ({} bytes):", desc.len());
        for chunk in desc.chunks(16) {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02X}")).collect();
            println!("  {}", hex.join(" "));
        }
    }
}

fn main() -> anyhow::Result<()> {
    let api = HidApi::new()?;
    let mut found = false;
    for info in api.device_list() {
        if info.vendor_id() == 0x413D && info.product_id() == 0x2107 {
            found = true;
            println!(
                "设备: {} {:04X}:{:04X} usage_page=0x{:04X} usage=0x{:04X} iface={}",
                info.path().to_string_lossy(),
                info.vendor_id(),
                info.product_id(),
                info.usage_page(),
                info.usage(),
                info.interface_number()
            );
        }
    }
    if !found {
        println!("HID 枚举里没有 413D:2107");
    }

    let dev = api.open(0x413D, 0x2107)?;
    dump(&dev, "默认 open");
    dev.set_blocking_mode(false).ok();

    // 先清空残留
    let mut buf = [0u8; 64];
    while let Ok(n) = dev.read_timeout(&mut buf, 20) {
        if n == 0 {
            break;
        }
        println!("残留输入 {} 字节: {:02X?}", n, &buf[..n]);
    }

    // 命令 3：读状态（10 字节报文，前面加 report id 0）
    let mut out = [0u8; 65];
    out[1] = 0x03;
    let w = dev.write(&out);
    println!("write(0x00+10B) => {w:?}");

    let mut inbuf = [0u8; 64];
    match dev.read_timeout(&mut inbuf, 300) {
        Ok(0) => println!("读超时：没有应答"),
        Ok(n) => println!("应答 {} 字节: {:02X?}", n, &inbuf[..n]),
        Err(e) => println!("读失败: {e}"),
    }
    Ok(())
}
