<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.png">
    <img alt="Oink — Oink Is Not only a KVM. Your computers, working as one." src=".github/assets/banner-light.png" width="860">
  </picture>
</p>

# Oink — Unofficial Linux (Wayland / PipeWire) Fork

> [!IMPORTANT]
> **Modification Notice (GPL-3.0 Section 7):** This repository (`SimonBright751/oink`, `linux-port` branch) is an **unofficial modified fork** based on the original [**Oink**](https://github.com/oinkvm/oink) project (`v0.3.6`). Original macOS and Windows code is preserved, while Linux (Wayland + PipeWire) support has been added. This fork is neither affiliated with nor endorsed by the original Oink project. Original copyright, [LICENSE](LICENSE), and [LICENSE-ADDITIONAL-TERMS.md](LICENSE-ADDITIONAL-TERMS.md) remain in full effect.

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

Oink, short for "Oink Is Not only a KVM", is modern software that builds a peer-to-peer sharing network across Windows, macOS, and (in this fork) Linux Wayland computers. Use the keyboard, mouse and trackpad of any device to control any nearby device, with the same native feel everywhere; play the audio of several devices through the speakers or headphones connected to one of them; share the clipboard and drag and drop between devices; discover devices on the local network automatically; all traffic is encrypted by default.

## Linux Fork Status (`linux-port`)

Tested on **CachyOS / Arch Linux (KDE Plasma Wayland + PipeWire)**:
- **Supported on Linux:**
  - Wayland display enumeration (`wl_output` + `xdg-output`)
  - Wayland keyboard/mouse capture & injection (`xdg-desktop-portal` InputCapture / RemoteDesktop + `libei`)
  - Wayland clipboard synchronization (`ext-data-control-v1`, text/RTF/HTML/images)
  - PipeWire system audio capture, real-time playback, endpoint volume/mute control, and mute recovery
  - PipeWire microphone capture and virtual microphone loopback (`Oink Microphone`)
  - Tauri desktop GUI, system tray (`libayatana-appindicator`), system theme tracking, and XDG autostart
  - UDP DSCP EF QoS and real-time audio thread scheduling
- **Current Limitations:**
  - Requires a Wayland compositor supporting `xdg-desktop-portal` (`InputCapture` / `RemoteDesktop`) + `ext-data-control-v1` (e.g. KDE Plasma 6); X11 is not supported.
  - Cross-screen cursor locator overlay (`oink-locator`) and Linux drag-and-drop file paste (`paste_file`) remain platform stubs.
  - Original Windows/macOS paths are preserved behind `#[cfg(...)]` gates, but have not been natively rebuilt on Windows/macOS from this fork branch.
  - Peer compatibility tested directly against upstream Windows `v0.3.6` (note: Windows `VB-Audio Virtual Cable` playback when receiving Linux `Opus5ms` microphone audio may require matching `48000 Hz` formats on both `CABLE Input` and `CABLE Output`).

### Building on Linux

1. Install system dependencies (Arch / CachyOS example):
   - Rust toolchain (`1.99.0` per `Cargo.toml`) & Node.js / npm
   - C toolchain (`gcc`/`clang`), `pkg-config`, `cmake`
   - `pipewire`, `libopus`, `openssl`, `webkit2gtk-4.1`, `gtk3`, `libayatana-appindicator`, `xdg-desktop-portal`
2. Build frontend assets and Rust release binaries:
   ```bash
   npm install
   npm run -w apps/oink build
   cargo build --release -p oink-agent -p oink-ui --features custom-protocol
   ```
3. Run `./target/release/oink` (it automatically launches `oink --service` in the background and shows the tray/UI).

## Install (Upstream Win/Mac)

Get installers and matching source from [GitHub Releases](https://github.com/oinkvm/oink/releases).

Supported operating systems and versions:

- **Mac:** Apple silicon (arm64), macOS 14.2+; Intel (x64), macOS 14.2+ (untested)
- **Windows:** x64, Windows 10 version 1809 (build 17763) or later, or Windows 11. Windows 10 versions before 22H2 are untested. Windows 10 LTSC (such as LTSC 2019 / LTSC 2021) does not include the WebView2 Runtime; install the Microsoft Edge WebView2 Runtime (Evergreen) first: https://developer.microsoft.com/microsoft-edge/webview2/

If SmartScreen says "Windows protected your PC", use **More info → Run anyway** only if offered. UAC may show an unknown publisher.

### Sponsor

If this project helps you, consider sponsoring some of my AI subscription costs. Those tokens help make Oink better.

<a href="https://ko-fi.com/hachiwii"><img alt="Ko-fi" src="https://ko-fi.com/img/githubbutton_sm.svg" height="36"></a>

## Contributing

This project does not accept pull requests without context, because there is no one to review the code. Please use [Issues](https://github.com/oinkvm/oink/issues) for all bug reports and feature requests. When you report a problem, please include your device environment, diagnostic data, steps to reproduce and your AI-assisted investigation's conclusions. Using Oink in real environments and sending feedback is the biggest contribution to this project.

## FAQ

**Is Oink based on, or compatible with, Deskflow?**\
No. Oink is a project started completely from scratch. It uses its own peer-to-peer (not client–server) protocol and is not compatible with other software KVMs.

**Do I have to designate one device as the controller?**\
No. Oink uses a peer-to-peer design: the keyboard and mouse connected to any device can control the other devices.

**Can I share trackpad gestures?**\
Yes, but trackpads on Windows have not been tested.

**Does it support clipboard sharing and drag and drop across operating systems?**\
Yes. The clipboard is synced across devices automatically, and you can drag text, images and files directly from one device to another — even straight into apps such as Chrome.

**Do I need to buy a license for personal or commercial use?**\
No. Oink is free software released under GPL-3.0-only with additional terms, so you can use it for any personal or commercial purpose without asking for any further license. If you distribute Oink or a modified version of it, you must provide the complete source code under the same license, keep the original author attribution and license notices, and mark your changes; under the additional terms you also may not use the Oink name to promote derived products. Modifying Oink only for your own use, without distributing it, carries none of these obligations.

## License

This project is licensed under [GPL-3.0-only](LICENSE) with [additional terms](LICENSE-ADDITIONAL-TERMS.md).
