# 用 ISO 给被控机装系统：这张卡能不能做

结论先说：**本机挂载 ISO 没问题，但「让被控机从这个 ISO 启动」这张 KVM 卡做不到**，
因为缺一条「本机 → 被控机」的 USB 设备通道。下面是原因和三条真能落地的替代方案。

## 为什么卡做不到

被控机看到的 USB 设备只有 CH582F 这一个（USB2 口那侧）。CH582F 上报的是
**复合 HID（键盘 + 鼠标）**，固件里没有大容量存储（MSC）描述符，也没有把主机数据
转发成大容量存储的代码路径：

| 能力 | 这张卡 | 说明 |
| --- | --- | --- |
| HID 键鼠 | ✅ | 10 字节厂商报文 → HID 报告 |
| USB 数据线切换 | ✅ | `0x6F`，纯 GPIO 切换 D+/D- 与 VBUS |
| 虚拟 U 盘（MSC） | ❌ | 无 MSC 描述符、无 bulk 端点、Flash 也放不下 ISO |
| USB 网卡（RNDIS/ECM） | ❌ | 同上，没有对应描述符 |
| HID 之外任何「设备模拟」 | ❌ | 64 字节中断端点，带宽物理上不够传 ISO |

「USB 切换」是**被动切换**：把被控机的 D+/D- 接到卡上的 USB1 口（也就是本机侧那条线），
它不是一条能承载 4 GB 镜像的数据通道。所以 `hdiutil attach xxx.iso` 挂到本机、
被控机 BIOS 里能看到这个「U 盘」——不会发生。

## 三条替代方案（按推荐度）

### 1. 网络装（PXE / iPXE）——零硬件，被控机能上网就行

被控机 BIOS 里开 PXE，指向本机或内网的一台 TFTP/HTTP 服务：

```bash
# 本机临时起一个 iPXE 引导（只做引导，ISO 从 HTTP 拿）
# 被控机选「网络启动」，iPXE 起来后 chain 到 distro 的 netboot 地址
```

推荐直接用 `netboot.xyz` 的 iPXE 脚本：一台机器 UEFI/BIOS 都能引导，
菜单里选 Ubuntu/Debian/Windows PE 等，装系统全程只走网络。
适合：被控机有网口、且与本机在同一网段（或用 EasyTier/Tailscale 打通）。

前提：DHCP 能给被控机下发 `next-server`（很多家用路由器不支持自定义 option 66/67，
那就把本机做成 DHCP 代理，或用 iPXE 的 U 盘/ISO 先引一次再网络装）。

### 2. 外挂一个「虚拟 U 盘」小盒子 —— 最接近你现在想要的效果

买/用一个能当 USB gadget 的小机器（**树莓派 Zero 2 W / Pi 4 / Pi 5**，
或任何支持 USB Device 模式的板子），把它插到被控机的 USB 口：

```bash
# 树莓派（OTG 口）把 ISO 直接当 U 盘暴露出去，支持运行中换镜像
sudo modprobe g_mass_storage file=/home/pi/ubuntu.iso removable=1
# 或者用 PiKVM 的 kvmd-msd，网页/CLI 一键挂载、弹出、换 ISO
```

这样「本机存 ISO → 被控机从 ISO 启动」就成立了：ISO 放在 Pi 上（或 Pi 上挂 NFS/SMB
回本机取），被控机 BIOS 里会看到一个可启动 U 盘。
代价：多一台小机器 + 一条 USB 线；这也是 PiKVM 的标准做法（MSD 功能）。

### 3. 换/加一块带 gadget 的 KVM 卡

CH32V307（内置 USB HS Device，可做 MSC + HID 复合设备）、或直接用 PiKVM 方案。
这等于换硬件，不属于本程序能解决的范围。

## 如果只是「装系统时手动操作」，现有功能已经够用

不进 BIOS 折腾 U 盘也能装：ISO 刻到被控机侧的 U 盘/光驱，然后用本程序的键鼠
完成整个安装流程（`kvm_screenshot` 看画面、`kvm_key` 发 F2/Del 进 BIOS、
`kvm_type` 填分区和用户名）。真正缺的只有「介质从哪来」这一环。

## 本机挂 ISO 的命令（备用）

```bash
hdiutil attach -nobrowse -readonly ~/Downloads/ubuntu-24.04.iso   # 挂到 /Volumes/...
hdiutil detach /Volumes/Ubuntu\ 24.04\ LTS\ amd64
```

挂载只是让**本机**能读 ISO 里的文件（比如提取 `vmlinuz`/`initrd` 做 PXE 或
给 iPXE 用），对被控机没有任何影响。
