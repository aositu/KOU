# 被控机 agent（直接剪贴板互通）

## 为什么需要它

KVM 卡只提供 HID **输入**端点：能敲键、能移鼠标，没有文本通道，也没有回传通道。
所以「主控复制 → 被控机粘贴」用纯 HID 只能逐字打 ASCII（中文、emoji 打不出来），
「被控机复制 → 主控」在物理上完全做不到。

要让剪贴板真正双向、中文/emoji 不丢，只能在被控机上跑一个小程序，走网络交换文本。
这就是 `kou-agent`：纯 Rust、单文件、不装服务、不写注册表，退出即干净。

不装它也能用：桌面/网页里的「剪贴板中转」仍然可用（通过浏览器或 API 手工搬文本）。

## 装哪、怎么起

主控侧不用做任何配置，core 启动时就在 **7799** 端口监听（token 复用 `config.web_token`）。

被控机上：

```bash
kou-agent --host 192.168.100.107 --port 7799 --token <主控的 web_token> --name WIN-XLITE
```

- `--host` 主控的局域网 IP 或 Tailscale IP（`100.x.x.x`）
- `--token` 必须与主控 `~/Library/Application Support/KOU/config.json` 里的 `web_token` 一致
- `--name` 面板上显示的名字，默认取主机名
- `--no-write` 只打印不写剪贴板，用来验证链路
- `--once` 跑一次就退出（排查用）
- `-q` 安静模式

连不上会每 3 秒重连，所以被控机可以比主控先开机；token 不对会直接退出。

Windows 想开机自启：把 exe 放进
`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup` 的快捷方式里，参数照上面填。

## 行为

- 每 400ms 看一次本机剪贴板，变了就推给主控
- 收到主控的文本就写进本机剪贴板
- 两边都做「最后一条」去重，不会来回反弹
- 主控侧勾上「自动同步」才会做「主控→被控机」的自动推送；不勾就只能手动点「直接发到被控机」

## 协议

一行一个 JSON，UTF-8，换行分隔，端口 7799。

客户端 → 服务端：

```json
{"hello":{"token":"...","name":"WIN-XLITE","os":"windows"}}
{"ev":"clip","text":"..."}
{"ev":"pong"}
```

服务端 → 客户端：

```json
{"ok":true,"port":7799}
{"ok":false,"error":"token 不对"}
{"cmd":"clip","text":"..."}
{"cmd":"ping"}
```

握手失败即断开；`ping` 每约 15 秒一次，用来及时发现半死连接。

## 安全

明文 TCP，没有 TLS。**只在局域网或 Tailscale/WireGuard 里用**，不要把 7799 暴露到公网。
token 就是唯一的门禁，泄露了就在设置里换一个（会同时换掉网页端的 token）。

## 自己编译

```bash
cargo build --release --bin kou-agent
```

产物 `target/release/kou-agent`（Windows 是 `kou-agent.exe`）。三个平台都有 CI：
`.github/workflows/build-agent.yml` 推上去就出 `kou-agent-windows-x64.exe`、
`kou-agent-macos-arm64`、`kou-agent-linux-x64`。

Linux 上因为同一个 lib 里还有采集/音频代码，需要 `libasound2-dev libudev-dev libxkbcommon-dev` 等系统库，CI 里已经装了。

## 排错

| 现象 | 原因 |
| --- | --- |
| 面板显示「未连接」 | agent 没起，或端口/防火墙挡住 7799 |
| 连上又立刻断 | token 不对，看 agent 输出的 `token 不对` |
| 收到但不进剪贴板 | 用了 `--no-write`，或目标机剪贴板被别的程序独占 |
| 中文变问号 | 两端编码问题；本项目全程 UTF-8，检查是否中途被别的工具转码 |


---

## B 档：从"只同步剪贴板"扩展成"被控机能力通道"

同一条 TCP（7799）现在承载五类事情，一行一个 JSON：

| 能力 | 主控发 | 被控机回 |
| --- | --- | --- |
| 自述 | `{"cmd":"info"}` | `{"ev":"info","host","os","arch","ver","ime","mac","allow_shell","allow_fs"}` |
| 聊天 | `{"cmd":"chat","text"}` | `{"ev":"chat","text"}`（回执） |
| 阻止本机键鼠 | `{"cmd":"block","on":true}` | `{"ev":"chat","text":"本机键鼠已屏蔽"}` |
| 执行命令 | `{"cmd":"shell","id":7,"cmdline":"ipconfig"}` | `{"ev":"shell","id":7,"out":"…","done":false}` … `{"done":true,"code":0}` |
| 主控→被控机 传文件 | `{"cmd":"file_put","id":3,"name":"a.zip","seq":0,"total":9,"data":"<b64>","last":false}` | `{"ev":"file_ack","id":3,"name":"C:\\…\\a.zip","bytes":N}` |
| 被控机→主控 取文件 | `{"cmd":"file_get","id":4,"name":"C:\\x.txt"}` | `{"ev":"file","id":4,"name":"x.txt","seq":0,"data":"<b64>","last":true}` |

**默认全关**，要显式打开：

```text
kou-agent --host 192.168.1.10 --port 7799 --token <token> --allow-shell --allow-fs
```

- 不给 `--allow-shell`，终端面板会显示"被控机未开启 shell 权限"
- 不给 `--allow-fs`，文件面板同理
- `block` 只有 Windows 有（`user32!BlockInput`），且要管理员权限；macOS/Linux 会回"该平台不支持"

### 文件落地规则

`file_put` 的 `name` 如果是绝对路径且父目录存在，就按路径写；否则落到被控机的 `Downloads/`。

### 分片

32 KB 一片，base64 后单行约 43 KB，避免一行 JSON 过大把 socket 顶住。主控侧 `push_file` 每片间隔 2ms。

### 顺手修的一个坑

主控重启时，agent 的握手写会失败——原来直接 `exit(1)` 退出，只能手工重启。现在改成 `return false` 走 3 秒重连循环。

### UI 入口

- 顶栏：`被控机 ▾` → 读取信息 / 阻止本机键鼠 / 聊天… / 终端… / 文件传输…，末尾还带最近三条对话
- 侧栏：`被控机能力` 区块，读取信息 + 阻止输入开关 + 三个窗口按钮
- 面板都是独立窗口（默认位置错开），不占画面

### 已验证（macOS 环回，2026-12-20）

`info` → 拿到 host/os/arch/ver/ime/mac；`chat` 双向；`shell` 流式回显中文；`file_put` 2300 字节落地 `~/Downloads/kou-test.txt`；`file_get` 回传 2300 字节并保存成功。
