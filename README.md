<p align="center">
  <img src="assets/logo.png" width="210" alt="KOU">
</p>

<h1 align="center">KOU</h1>
<p align="center"><b>KVM over USB</b> · macOS 原生客户端（Rust）</p>

参考 [ElluIFX/KVM-Card-Mini-PySide6](https://github.com/ElluIFX/KVM-Card-Mini-PySide6/tree/web)（`web` 分支）重写的 **macOS 原生**桌面端，替代原来的
「WebUSB + getUserMedia」网页方案：不用浏览器、不用 Chrome 的 WebUSB 白名单、也不依赖 Android WebView 壳。

硬件是那张 CH582F + MS2131 的 USB KVM 小卡：

- **控制通道**：CH582F 通过 vendor-specific HID 收 10 字节报文，再转成 USB1（上位机侧）/ USB2（被控机侧）的键盘、鼠标
- **视频通道**：MS2131 采集卡，被控机的 HDMI 变成 UVC 摄像头 → 本程序直接开摄像头预览
- **切换/供电**：`0x6F` 命令控制 USB 数据线走向与供电

## 被控机能力（B 档）

除了双向剪贴板，装 `kou-agent --allow-shell --allow-fs` 后还能：

- **读取被控机自述**：OS / 版本 / 架构 / 已装输入法 / MAC（用来诊断"敲不出中文"）
- **阻止本机键鼠**：让对方机器自己的键盘鼠标失效（Windows `BlockInput`）
- **聊天**：一条文字通道，不占画面
- **终端**：远程执行命令，输出流式回显
- **文件传输**：主控发文件到被控机（32 KB 分片），也能把被控机上的文件取回本机 Downloads

入口在顶栏 `被控机 ▾`，侧栏也有同一组按钮。

##

功能

| 能力 | 说明 |
| --- | --- |
| HDMI 画面 | 走 AVFoundation 直接吃 UVC，1920×1080 YUYV @30fps（实测 ~59fps 拉流、5.4ms/帧纯 Rust 解码） |
| 键盘 | 6KRO，修饰键与普通键一起打包；Ctrl/Alt/Shift/Cmd 支持「锁定式」点按，方便组合键 |
| 鼠标 | 绝对模式（光标在画面内即上报 0..0x7FFF 坐标）/ 相对模式（锁定指针，按原始位移走） |
| 特殊键 | F1–F12、Esc/Tab/Enter/Del/Home/End/PgUp/PgDn/Ins/PrtSc、方向键、CapsLock 等一键发送，另有 Ctrl+Alt+Del 组合 |
| 剪贴板 | 把 ASCII 文本逐字敲进被控机（中文需要被控机自带输入法） |
| USB 切换 | 上位机 / 被控机 / 断电悬空 / 查询 四种状态 |
| MCU 指示灯 | 写 WS2812B 的 RGB（`0x05`） |
| 状态位 | 轮询 `0x03`，显示就绪、USB1、USB2、键盘活动、鼠标活动、Num/Caps/Scroll |
| 截图 | `Cmd/Ctrl+Shift+S`，存 PNG 到截图目录（默认 `~/Pictures/KOU`）并复制到剪贴板 |
| 录制 | H.264 硬编 + AAC 有声，1080p@60 实测零丢帧；`Cmd/Ctrl+Shift+R` 开始/停止，存录制目录（默认 `~/Movies/KOU`） |
| 声音 | 播放被控机 HDMI 声音（cpal，48 kHz）；录制时同源混流，音画用同一条时间轴 |
| 全屏 / 日志面板 | `Cmd/Ctrl+Shift+F` 全屏，`Cmd/Ctrl+Shift+L` 调试日志 |

### 截图 / 录制 / 声音

![录制中](docs/screenshot-recording.png)

- **截图**：工具栏「截图」或 `Cmd+Shift+S`。走当前已解码的帧直接写出 PNG，同时进剪贴板。
- **录制**：工具栏「⏺ 录制」。视频用 `AVAssetWriter` + VideoToolbox 硬编 H.264，
  PTS 按帧真实到达时刻写（不假设固定帧率，掉帧也不会让时间轴漂）；音频用一条独立的
  `AVCaptureAudioDataOutput` 采采集卡 HDMI 音轨，AAC 48 kHz 双声道 128 kbps，混进同一个 MP4。
- **音画同步的坑**：音频 `CMSampleBuffer` 的时间戳来自媒体设备时钟（绝对值巨大），视频帧用的是
  `CACurrentMediaTime()`。做法是把音频首块的时间戳当媒体轴原点、同时记下那一刻的 host 时间，
  视频帧 PTS 用 `原点 + (host − 首块 host)` 换算，两条轨才落在同一条轴。只做一次，录制期间不漂。
- **参数**：侧栏可选 30/60 fps、2–40 Mbps、是否收录声音；录制中改参数下次录制生效。
  剩余磁盘 < 2 GB 拒绝开始。截图/录像目录都能在侧栏里改。
- **只存在于「被控机 → 本机」方向**：CH582F 没有 UAC gadget 也没有 I2S，卡本身发不出声音回给被控机，
  这是硬件限制，不是软件没做。

## MCP：让 AI 直接操作这台 KVM

`--mcp` 起一个 **stdio + 换行分隔 JSON-RPC 2.0** 的 MCP 服务端（协议版本 `2024-11-05`），
Claude Desktop / 各种 Agent 客户端都能直接接：

```json
{
  "mcpServers": {
    "kou": {
      "command": "/Users/<你>/.../dist/KOU.app/Contents/MacOS/kou",
      "args": ["--mcp"]
    }
  }
}
```

用 `.app` 里的这份二进制启动，才继承已经授予过的相机权限（截图/画面要用相机）。

12 个工具：

| 工具 | 作用 |
| --- | --- |
| `kvm_status` | 连接、USB 切换、MCU 状态位、视频流、光标位置 |
| `kvm_key` | 按组合键：`enter`、`f2`、`ctrl+alt+del`、`win+r` … |
| `kvm_type` | 逐字输入 ASCII（中文跳过，看被控机输入法） |
| `kvm_mouse_move` / `click` / `scroll` | 绝对定位 0..1（不依赖被控机分辨率）、点击、滚轮 |
| `kvm_screenshot` | 抓一帧返回 PNG（MCP image content）+ 落盘 |
| `kvm_video` | 开/关/查画面流 |
| `kvm_usb_switch` | `host` / `target` / `off` / `query` |
| `kvm_reset` | MCU 软复位 |
| `kvm_devices` | 列出 KVM 卡与所有 UVC 设备 |
| `kvm_logs` | 最近日志（排查“为什么没反应”） |

注意：**HID 设备是独占的**，`--mcp` 进程与 GUI 不能同时开；要 GUI 关掉再起 MCP。

实测（本机，MCP 客户端驱动）：`initialize` / `tools/list`(12) / `kvm_status`（connected=true、
mcu.ready=true）/ `kvm_key ctrl+alt+del` / `kvm_mouse_move` / `kvm_devices`（列出 ast-kvm）/
`kvm_screenshot`（1920×1080 PNG 144 KB，落盘 `~/Pictures/KOU`）全部通过。

## 为什么用 hidapi 而不是 libusb

这是这个移植最关键的一处踩坑：

- 卡在 macOS 上被 **IOHIDFamily 认领**，用 `rusb`（libusb）`claim_interface` 直接 `Access denied`，
  而且读到的配置描述符是错的（只有一个端点）。
- hidapi 走 IOUSBHostDevice 之外的 IO HID 通道，**不需要 root、不需要抢驱动**，也不用装 kext。
  设备上报 `usage_page=0xFF00 usage=0x0001`，10 字节 IN / 10 字节 OUT、无 Report ID，
  所以写入要自己补 report ID 0 → 缓冲 **11 字节**（`[0]=0x00` + 10 字节报文）。

## 为什么所有 USB 操作都在一条常驻线程里

macOS 的 hidapi 会把 `IOHIDDevice` 调度到「调用它的那个线程」的 `CFRunLoop` 上：

- 在 winit 的事件回调里调 hidapi → `tried to handle event while another event is currently being handled`，
  这个 panic 落在 IOKit 的 C 回调里无法 unwind → 进程直接 abort（双击闪退）。
- 用 `thread::scope` 临时线程包一层 hidapi → 线程退出、runloop 销毁，之后再访问就是
  `EXC_BREAKPOINT`（`IOHIDDeviceScheduleWithRunLoop` → `CFRunLoopAddSource` → SIGTRAP）。

所以 `usb.rs` 里只有一条名字叫 `kvm-usb` 的线程，**枚举、打开、读写、轮询全在它身上**；
UI 通过 crossbeam channel 发命令，从 `Arc<Shared>` 快照读状态，自己从不碰 hidapi。

## 报文格式（10 字节，`buf[0]` = 命令）

| 命令 | 内容 |
| --- | --- |
| `0x01` 键盘 | `[1]=0` `[2]=修饰键` `[3]=0` `[4..10]=6 个 HID 键码` |
| `0x02` 绝对鼠标 | `[2]=按键` `[3..5]=X LE` `[5..7]=Y LE(0..0x7FFF)` `[7]=滚轮` |
| `0x03` 读状态 | 应答 `[0]=3` `[2]=指示灯` `[3]=状态位` `[4]=LED自动` |
| `0x04` 软复位 | 复位 MCU |
| `0x05` WS2812B | `[2..5]=R,G,B` |
| `0x07` 相对鼠标 | `[2]=按键` `[3]=dx` `[4]=dy` `[5]=滚轮`（i8） |
| `0x6F` USB 切换 | `[2]=0 断电悬空 / 1 上位机 / 2 被控端 / 3 查询` |

修饰键位：LCtrl `0x01`、LShift `0x02`、LAlt `0x04`、LGui `0x08`、RCtrl `0x10`、RShift `0x20`、RAlt `0x40`、RGui `0x80`。
鼠标按键位：左 `0x01`、右 `0x02`、中 `0x04`、X1 `0x08`、X2 `0x10`。6KRO 上限 6 键，相对位移超过 ±127 自动分片。

## 构建与运行

```bash
./scripts/bundle.sh                 # release 构建 + 组 .app + 拷中文字体 + ad-hoc 签名
open "dist/KOU.app"
```

`cargo run` 也能跑，但**相机权限只对 .app 的责任进程生效**（终端跑的会被 TCC 拒绝或归属终端），
交付形态请用 `.app`。

命令行自检：

```bash
./target/release/kou --probe           # 设备信息、HID 报文描述符、状态应答、切换状态
./target/release/kou --probe-camera    # 列出系统摄像头（只枚举，不打开）
./target/release/kou --selftest-input  # 真发一遍键鼠报文，确认卡接受写入
```

日志：`~/Library/Logs/KOU.log`（同时打到 stderr，界面上 `Cmd/Ctrl+Shift+L` 看实时日志）。

## 摄像头格式协商的坑

macOS 上 nokhwa 的 AVFoundation 后端**不支持 MJPEG**（请求 1080p60/720p60 MJPEG 全部
`Cannot fulfill request`），`compatible_camera_formats()` 在 `None` 下还会返回 0 个格式。
现在的做法是拿 `RequestedFormatType::Closest` 按候选表逐个试，协商结果分辨率与请求一致才采纳：
1080p YUYV → 1080p MJPEG → 1600×1200 YUYV → 1080p RAWRGB → 720p YUYV → … → 640×480。
实测这块 MS2131 在 1080p YUYV@30 上稳定。

解码是纯 Rust：MJPEG 交给 `image` crate，YUYV/RAWRGB/GRAY 手写，
不依赖 ffmpeg / cmake / nasm（本机都没有）。

## 目录结构

```
src/main.rs      winit + glutin + egui 壳、字体注入、日志双写、CLI
src/app.rs       UI 与状态机（工具栏/侧栏/视频面板/日志面板）
src/usb.rs       UsbService 常驻线程：枚举、连接、读写、轮询 + probe / selftest
src/video.rs     nokhwa 采集线程、格式协商、纯 Rust 解码、坐标换算
src/protocol.rs  10 字节报文打包/解析 + 单测
src/keymap.rs    egui Key → HID 键码，字符 → HID 键码 + 单测
src/input.rs     6KRO 键盘状态机、绝对/相对鼠标状态机 + 单测
src/config.rs    配置持久化（目录、音频、录制参数）+ 目录选择
src/shot.rs      截图落盘 + 剪贴板
src/audio.rs     cpal 播放被控机声音 + 线性重采样
src/record.rs    AVAssetWriter 硬编录制（视频轨 + 音频轨混流）
src/record_audio.rs  AVCaptureAudioDataOutput 采集 + 时间轴对齐
src/offmain.rs   临时线程跑 AVFoundation 查询的小工具
examples/        hid_probe / cam_formats / cam_bench（探查用）
scripts/bundle.sh, resources/Info.plist
```

## ISO 启动：这张卡做不到

想「本机挂个 ISO，让被控机从它启动装系统」是做不到的：被控机那侧唯一的 USB 设备是
CH582F 的 HID 复合设备，没有大容量存储描述符，`0x6F` 只是 GPIO 切换数据线，不是数据通道。
能落地的三条路（网络 PXE、外挂树莓派做 USB gadget、换带 gadget 的卡）见
[`docs/ISO启动可行性.md`](docs/ISO启动可行性.md)。

## 已知限制

- 老固件（本机这张卡）的 `0x03` 应答里 **ready 位恒 0**，所以「就绪」指示灯不亮是正常的，不是连接失败；
  web 版固件里 `g_led_auto_mode` 恒 1，手动 RGB 会被状态色覆盖，指示灯写入只在老固件上可见。
- 键鼠是否真的落到被控机，取决于 USB2 侧有没有插一台电脑并正常枚举出这对 HID 设备；
  `--selftest-input` 只能证明「卡收下了报文」。
- 应用是 ad-hoc 签名、未公证，首次打开请右键 → 打开，或 `xattr -dr com.apple.quarantine`。
- 录制只能到 1080p：这张采集卡的 `AVCaptureDevice.formats` 最大就是 1920×1080（22 个格式全查过），
  4K 是硬件不支持，和软件无关。
- 只在 macOS 14/15（Apple Silicon + Intel 通用构建）实测，未在更老系统验证。

## 键盘/鼠标没反应怎么查

两个坑都踩过，按这个顺序排：

1. **看侧栏「输入」里的状态字**。`键盘透传已关闭` → 勾上；`侧栏输入框正占用键盘` → 点一下画面；
   `键盘就绪` 才是真的在往外发。早期版本用 egui 的全局焦点判断，点过按钮就会永久拦键盘，
   现在只跟踪真正吃文本的控件（剪贴板多行框、按键保持数字框）。
2. **看被控机侧有没有枚举**。键盘/鼠标只在被控机把这对 HID 设备枚举出来之后才能到达；
   HDMI 画面走采集卡，和键鼠链路完全无关，所以「有画面但键鼠没反应」是正常现象，
   先确认 USB2 那个口确实插在被控机上。
3. **开诊断日志**：`KOU_DEBUG_INPUT=1 ./kou`，日志里会写明每个键是 `转发` 还是 `拦下`（及原因），
   以及实际发出去的 10 字节报文（十六进制）。日志在 `~/Library/Logs/KOU.log`。
4. **瞬时按键会被丢**：按下即松开（<5ms）时，被控机（Windows 约 8–10ms 一轮 HID 轮询）读到的是松键帧。
   现在松键会被延后到至少「按键保持」时长（默认 40ms，侧栏可调 5–300ms）再发。

## 与参考项目的关系

协议常量、命令语义、修饰键/按键位定义来自参考仓库的 `Firmware/HID_CompliantDev/src/Main.c`
（`DevEP1_OUT_Deal()`）与 `WebClient/js/protocol.js`。参考项目的 `WebClient/js/app.js` 有语法错误
（重复的 `async function startCamera` 无函数体），不能作为行为基准，实现时以固件为准。
