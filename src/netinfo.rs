//! 本机地址枚举 + 网页服务可达性自检。
//!
//! 为什么需要这层：机器上同时挂着以太网、EasyTier/Tailscale 的 tun、某些 VPN 的
//! utun，浏览器访问看似"同一个服务"，实际走哪条链路完全不同。踩过的坑：
//! 指向 VPN 隧道本机地址（如 utun 上的 10.20.0.1）时，本机自己连自己会被路由进
//! 隧道再折回来，TCP 能握手但拿不到响应（curl 报 empty reply / 浏览器直接失败）。
//! 所以不要只给用户一个"猜出来的"地址，而是把每个网卡的地址都列出来并各自探测。

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

/// 一块网卡上的一个 IPv4 地址。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addr {
    /// 网卡名：en0 / utun9 / eth0 …
    pub iface: String,
    pub ip: Ipv4Addr,
}

impl Addr {
    /// 这个地址是不是"隧道/虚拟"网卡上的（VPN、Tailscale、EasyTier）。
    pub fn is_tunnel(&self) -> bool {
        let n = self.iface.to_ascii_lowercase();
        n.starts_with("utun")
            || n.starts_with("tun")
            || n.starts_with("tap")
            || n.starts_with("wg")
            || n.starts_with("tailscale")
            || n.starts_with("ipsec")
            || n.starts_with("ppp")
    }

    pub fn label(&self) -> String {
        if self.is_tunnel() {
            format!("{}（隧道/VPN）", self.iface)
        } else {
            self.iface.clone()
        }
    }
}

/// 枚举本机 IPv4 地址，物理网卡在前、隧道在后。
///
/// 不用第三方库是为了不引依赖：`ifconfig` 在 macOS 与 Linux 上输出格式不同但
/// "网卡名: …" 与 "inet x.x.x.x" 两段是共通的，解析足够稳。
pub fn ipv4_addrs() -> Vec<Addr> {
    #[cfg(target_os = "windows")]
    {
        return Vec::new();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let Ok(out) = std::process::Command::new("ifconfig").arg("-a").output() else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut list = Vec::new();
        let mut cur = String::new();
        for line in text.lines() {
            // 网卡行：`en0: flags=8863<...> mtu 1500`（macOS）/ `eth0: flags=...`
            if !line.starts_with(char::is_whitespace) {
                if let Some((name, _)) = line.split_once(':') {
                    cur = name.trim().to_string();
                }
                continue;
            }
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("inet ") {
                let ip = rest.split_whitespace().next().unwrap_or("");
                if let Ok(ip) = ip.parse::<Ipv4Addr>() {
                    if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
                        continue;
                    }
                    list.push(Addr {
                        iface: cur.clone(),
                        ip,
                    });
                }
            }
        }
        // 物理网卡优先（en0/en1/eth0…），隧道垫后：用户要复制给别人的一般是前者
        list.sort_by_key(|a| (a.is_tunnel(), a.iface.clone()));
        list
    }
}

/// 最可能"别人能连上"的那个地址：优先物理网卡，拿不到再退回第一个。
pub fn best_lan_ip() -> Option<String> {
    ipv4_addrs()
        .into_iter()
        .find(|a| !a.is_tunnel())
        .map(|a| a.ip.to_string())
        .or_else(|| ipv4_addrs().first().map(|a| a.ip.to_string()))
}

/// 探测结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// 通了：HTTP 状态码（401 = 服务正常但需要 token，算通）
    Ok(u16),
    /// 连不上 / 超时 / 回了空包
    Fail(String),
}

impl Probe {
    pub fn ok(&self) -> bool {
        matches!(self, Probe::Ok(_))
    }

    pub fn text(&self) -> String {
        match self {
            Probe::Ok(code) => format!("✅ 通（HTTP {code}）"),
            Probe::Fail(e) => format!("❌ {e}"),
        }
    }
}

/// 真连一次自己的网页服务，别拿"端口在监听"当"能访问"。
pub fn probe(ip: &str, port: u16, token: &str) -> Probe {
    let addr: SocketAddr = match format!("{ip}:{port}").parse() {
        Ok(a) => a,
        Err(e) => return Probe::Fail(format!("地址不合法：{e}")),
    };
    let stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(900)) {
        Ok(s) => s,
        Err(e) => return Probe::Fail(format!("连接失败：{e}")),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
    let mut stream = stream;
    let path = if token.is_empty() {
        "/api/status".to_string()
    } else {
        format!("/api/status?t={token}")
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {ip}:{port}\r\nUser-Agent: kvm-card-mini-diag\r\nConnection: close\r\n\r\n"
    );
    if let Err(e) = stream.write_all(req.as_bytes()) {
        return Probe::Fail(format!("发送请求失败：{e}"));
    }
    let mut buf = [0u8; 512];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(e) => return Probe::Fail(format!("没收到响应：{e}")),
    };
    if n == 0 {
        return Probe::Fail("连接被立刻关闭（回包为空）".into());
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok());
    match code {
        Some(c) => Probe::Ok(c),
        None => Probe::Fail("响应不是 HTTP".into()),
    }
}

/// 本机所有地址跑一遍自检，返回 (地址, 网卡, 结果)。
pub fn probe_all(port: u16, token: &str) -> Vec<(String, String, Probe)> {
    let mut out = Vec::new();
    for a in ipv4_addrs() {
        let ip = a.ip.to_string();
        let r = probe(&ip, port, token);
        out.push((ip, a.label(), r));
    }
    out
}

/// 极简 HTTP 请求（够用就好：一次一连接、读完就关，不引 HTTP 客户端依赖）。
///
/// 用途：桌面端去网页服务取"被控机粘贴过来的剪贴板"、网页端轮询状态。
pub fn http_request(method: &str, url: &str, token: &str, body: Option<&str>) -> Result<String, String> {
    // 拆 http://host:port/path
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "只支持 http://".to_string())?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "端口不合法".to_string())?),
        None => (hostport, 80),
    };
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| format!("地址不合法：{e}"))?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).map_err(|e| format!("连接失败：{e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(2500)));

    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: kvm-card-mini\r\nConnection: close\r\n"
    );
    if !token.is_empty() {
        head.push_str(&format!("X-Token: {token}\r\n"));
    }
    if let Some(b) = body {
        head.push_str("Content-Type: text/plain; charset=utf-8\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).map_err(|e| format!("发送失败：{e}"))?;
    if let Some(b) = body {
        stream.write_all(b.as_bytes()).map_err(|e| format!("发送失败：{e}"))?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| format!("读取失败：{e}"))?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (status_line, rest) = text
        .split_once("\r\n")
        .ok_or_else(|| "响应不完整".to_string())?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| format!("响应异常：{status_line}"))?;
    if code >= 400 {
        return Err(format!("HTTP {code}"));
    }
    // 跳过响应头（顺便不管 chunked：网页服务自己发的是固定长度）
    let body_text = match rest.split_once("\r\n\r\n") {
        Some((_, b)) => b.to_string(),
        None => String::new(),
    };
    Ok(body_text)
}
