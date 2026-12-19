# 本机总线（daemon）：GUI / 网页 / MCP 同时用一张卡

## 为什么要有它

hidapi 对设备的占用是**独占**的：两个进程各自 `hid_open_path`，第二个必然拿到
`0xE00002C5 exclusive access and device already open`。以前表现为「GUI 开着，
`--web` 就连不上卡」，反之亦然。

现在只让一个进程碰硬件：`--daemon` 独占 HID + 采集卡 + 帧解码，
其它入口（桌面 GUI、网页服务、MCP）都只是**客户端**。

```
              ┌──────────────┐
  GUI(egui) ──┤              │
  网页 --web ─┤  kvm daemon  ├── HID（键鼠 / 状态 / 切 USB / 复位）
  MCP --mcp ──┤  唯一持卡者   ├── 采集卡（1080p 帧，解一次，广播给所有人）
  脚本/其它 ──┤              │
              └──────────────┘
                  ↑ 本机 unix socket（0600）
```

## 怎么用

| 场景 | 命令 |
|---|---|
| 只想起 daemon | `KVM Card Mini.app/Contents/MacOS/kvm-card-mini --daemon` |
| 正常用 GUI | 直接开 App（**发现没有 daemon 会自动拉起一个**） |
| 网页 | `--web --port 7788 --token xxx`（同样自动找/拉起 daemon） |
| AI 调用 | `--mcp`（同样自动找/拉起 daemon） |
| 停掉 daemon | `--stop-daemon` |
| 强制老的单机模式 | 环境变量 `KVM_CARD_MINI_NO_DAEMON=1` |

socket：`~/Library/Application Support/KVM Card Mini/daemon.sock`（权限 0600）。
daemon 日志：同目录 `daemon.log`。

## 协议

客户端 → daemon：一行一个 JSON。

```json
{"cmd":"packet","hex":"01000800000000000000","urgent":true}   // 10 字节 HID 报文
{"cmd":"connect","on":true}
{"cmd":"refresh"}                                            // 重新枚举设备
{"cmd":"switch"}                                             // 查询 GPIO 切换状态
{"cmd":"status"}                                             // 立刻推一份快照
{"cmd":"frames","codec":"raw"}                               // 订阅画面：raw / jpeg / none
{"cmd":"quit"}                                               // 让 daemon 退出
```

daemon → 客户端：`[u8 type][u32 长度][负载]`

- `type = 'J'`：状态快照 JSON（`connected / packets / mcu / switch / devices / log / video{fps,frames,format} / uptime`），每秒一次。
- `type = 'F'`：一帧画面。负载 = `seq(8) + w(4) + h(4) + codec(1) + 数据`。
  - `codec = 0`：未压缩 RGBA（本机 GUI / 录像用，画面跟直连采集卡一模一样，不吃 JPEG 损失）
  - `codec = 1`：JPEG q80（给网页 / 远程这类带宽敏感的客户端；1080p 约 150–250KB/帧）

同一帧只编码一次再广播；某个客户端慢，就丢它的帧（画面要的是最新，不是全部）。

## 实测

- 三个客户端同时在线（GUI + `--web` + MCP），互不抢 HID：状态、键鼠、截图全部正常。
- 1080p60 画面经总线送进 GUI，状态条 `1920×1080 · 60 fps`，采集与显示都不掉帧。
- MCP 经总线 `kvm_type` / `kvm_key win` 落到被控机（被控机开始菜单真的弹出来了），
  `kvm_screenshot` 经总线取帧存盘（PNG 1172KB）。
- 网页端 `/api/status` 报 `connected: true`、设备 1 个、packets 递增。
- daemon 重启或被 kill：客户端 1.5 秒后自动重连并重新订阅画面，不需要重启 GUI。

## 已知边界

- **音频没有进总线**：录音/回放仍然是各入口直接从 `ast-kvm` 的音频设备抓。音频输入不是独占资源，
  所以现在多开没问题；等 WebRTC 那步再决定要不要统一由 daemon 出 PCM。
- **Windows 侧还没有命名管道实现**：`bus.rs` 目前是 unix socket；跨平台编译时 Windows 会退回单机模式。
- **daemon 只认配置里的摄像头**：切换摄像头目前要改配置重启 daemon（下一版会做成总线命令）。
- 客户端如果被系统挂起很久，重连后状态会立刻回灌，但历史日志只保留最近 60 行。

## 代码位置

- `src/bus.rs`：协议、daemon（服务端）、`BusClient`（客户端）、自动拉起 / 停止。
- `src/usb.rs`：`Service`（Local / Bus 两种后端）、`PacketTx` 双后端。
- `src/video.rs`：`VideoSource`（Local 采集 / Remote 总线帧）、`VideoShared::publish`。
- `src/app.rs`、`src/web.rs`、`src/mcp.rs`：入口统一改用 `Service::open` + `VideoSource`。
