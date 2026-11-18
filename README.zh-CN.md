<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-zh-CN-dark.png">
    <img alt="Oink — Oink Is Not only a KVM。你的电脑，合而为一" src=".github/assets/banner-zh-CN-light.png" width="860">
  </picture>
</p>

# Oink — 非官方 Linux (Wayland / PipeWire) 移植分支

> [!IMPORTANT]
> **修改声明（GPL-3.0 第 7 条）：** 本仓库（`SimonBright751/oink` 的 `linux-port` 分支）是基于原项目 [**Oink**](https://github.com/oinkvm/oink)（`v0.3.6`）的**非官方修改与移植版本**。原有 Windows 与 macOS 代码均按条件编译完整保留，在此基础上新增了 Linux（Wayland + PipeWire）平台支持。本分支与原项目 Oink 官方无隶属或背书关系；原作者署名、[LICENSE](LICENSE) 与 [LICENSE-ADDITIONAL-TERMS.md](LICENSE-ADDITIONAL-TERMS.md) 保持不变。

[English](README.md) | **简体中文** | [日本語](README.ja.md) | [한국어](README.ko.md)

Oink 是 Oink Is Not only a KVM 的缩写，是一款在多台 Windows、Mac 以及（本分支新增支持的）Linux Wayland 设备间建立对等共享网络的现代软件。同时使用任何设备的键盘、鼠标、触摸板操控任意邻近设备，保持统一、原生的操作手感；将多台设备的音频通过连接至一台设备的扬声器或耳机播放；支持剪贴板共享和跨设备拖拽；支持局域网设备自动发现；默认加密传输。

## Linux 移植说明（`linux-port` 分支）

已在 **CachyOS / Arch Linux（KDE Plasma Wayland + PipeWire）** 上编译并实测运行：
- **Linux 已支持功能：**
  - Wayland 显示器拓扑枚举（`wl_output` + `xdg-output`）
  - Wayland 键鼠捕获与注入（`xdg-desktop-portal` `InputCapture` / `RemoteDesktop` + `libei`，含游戏模式相对位移）
  - Wayland 剪贴板同步（`ext-data-control-v1`，文本 / RTF / HTML / 图片）
  - PipeWire 系统音频采集、实时低延迟播放、输出设备音量/静音控制及异常退出恢复
  - PipeWire 麦克风分享与虚拟麦克风环回设备（`Oink Microphone`）
  - Tauri 桌面 GUI、系统托盘（`libayatana-appindicator`）、深浅主题跟随与 XDG 开机自启
  - UDP DSCP EF 服务质量标记与实时音频线程调度
- **当前限制：**
  - 仅支持具备 `xdg-desktop-portal`（`InputCapture` / `RemoteDesktop`）和 `ext-data-control-v1` 协议的 Wayland 合成器（如 KDE Plasma 6）；暂不支持 X11。
  - 跨屏定位浮层（`oink-locator`）与 Linux 跨屏文件拖拽落地（`paste_file`）目前仍为占位实现（stub）。
  - Windows 与 macOS 代码已通过 `#[cfg(...)]` 保留，但本分支未在 Win/Mac 本机重新跑过构建验证。
  - 已与上游 Windows `v0.3.6` 实测组网互通（注：Windows 端若用 `VB-Audio Virtual Cable` 接收 Linux `Opus5ms` 麦克风，请确保 `CABLE Input` 播放与 `CABLE Output` 录制两端的默认采样率均为 `48000 Hz`）。

### Linux 从源码编译与运行

1. 准备系统依赖（以 Arch / CachyOS 为例）：
   - Rust 工具链（`Cargo.toml` 指定 `1.99.0`）与 Node.js / npm
   - C 编译工具链（`gcc`/`clang`）、`pkg-config`、`cmake`
   - `pipewire`、`libopus`、`openssl`、`webkit2gtk-4.1`、`gtk3`、`libayatana-appindicator`、`xdg-desktop-portal`
2. 构建前端静态资源与 Release 二进制：
   ```bash
   npm install
   npm run -w apps/oink build
   cargo build --release -p oink-agent -p oink-ui --features custom-protocol
   ```
3. 运行 `./target/release/oink`（程序会自动在后台拉起 `oink --service` 并显示主界面与系统托盘）。

## 安装（原版 Win/Mac）

从 [GitHub Releases](https://github.com/oinkvm/oink/releases) 下载安装包和对应的源码。

支持的操作系统和版本：

- **Mac**：Apple 芯片（arm64），macOS 14.2 及以上；Intel（x64），macOS 14.2 及以上（未经测试）
- **Windows**：x64，Windows 10 1809（build 17763）及以上，或 Windows 11。22H2 之前的 Windows 10 版本未经测试。Windows 10 LTSC（如 LTSC 2019 / LTSC 2021）不自带 WebView2 Runtime，请先安装 Microsoft Edge WebView2 Runtime（Evergreen）：https://developer.microsoft.com/microsoft-edge/webview2/

如果 SmartScreen 提示“Windows 已保护你的电脑”，仅在出现相应选项时点击 **更多信息 → 仍要运行**。UAC 可能显示发布者未知。

### 赞助

如果这个项目帮助到了你，可以考虑赞助我一些 AI 订阅费用。这些 Token 会让 Oink 发展得更好。

<a href="https://ko-fi.com/hachiwii"><img alt="Ko-fi" src="https://ko-fi.com/img/githubbutton_sm.svg" height="36"></a>

## 贡献

本项目不接受没有上下文的 PR，因为没有人能对代码进行 Review。欢迎通过 [Issues](https://github.com/oinkvm/oink/issues) 提交一切问题反馈和功能请求，在反馈问题时，最好能带上你的设备环境、诊断数据、复现流程和 AI 排查结论。在真实环境中使用和反馈是对该项目的最大贡献。

## 常见问题

**Oink 是基于 Deskflow 或兼容 Deskflow 的吗？**\
不是。Oink 是完全从零开始的项目，使用自研的对等（非客户端-服务端）协议，不兼容其他软件 KVM。

**必须指定一台设备为控制端吗？**\
不必须。Oink 采用对等网络设计，连接在任何设备上的键鼠都可以用来控制其他设备。

**支持共享触摸板手势吗？**\
支持，但 Windows 触摸板未经过测试。

**支持跨操作系统的剪贴板共享和跨设备拖拽吗？**\
支持。剪贴板会在设备间自动同步，也可以直接将文字、图片、文件从一台设备拖拽到另一台设备，甚至直接拖进 Chrome 等应用内。

**个人或商业使用 Oink 需要购买许可吗？**\
不需要。Oink 是以 GPL-3.0-only（附带附加条款）发布的自由软件，可以用于任何个人或商业用途，无需申请额外许可。如果分发 Oink 或基于它修改的版本，必须以同一许可证提供完整源码，保留原作者署名和许可声明，并标明所做的修改；按附加条款，也不得以 Oink 的名义推广衍生产品。仅供自己使用的修改、不对外分发时，没有这些义务。

## 许可证

本项目以 [GPL-3.0-only](LICENSE) 许可证发布，并附有[附加条款](LICENSE-ADDITIONAL-TERMS.md)。
