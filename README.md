<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.png">
    <img alt="Oink — Oink Is Not only a KVM. Your computers, working as one." src=".github/assets/banner-light.png" width="860">
  </picture>
</p>

# Oink — Unofficial Linux (Wayland / PipeWire) Fork

> [!IMPORTANT]
> **Modification Notice (GPL-3.0 Section 7):** This repository (`SimonBright751/oink`, `linux-port` branch) is an **unofficial modified fork** based on the original [**Oink**](https://github.com/oinkvm/oink) project (`v0.3.7`). Original macOS and Windows code is preserved, while Linux (Wayland + PipeWire) support has been added. This fork is neither affiliated with nor endorsed by the original Oink project. Original copyright, [LICENSE](LICENSE), and [LICENSE-ADDITIONAL-TERMS.md](LICENSE-ADDITIONAL-TERMS.md) remain in full effect.

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

Oink, short for "Oink Is Not only a KVM", is modern software that builds a peer-to-peer sharing network across Windows, macOS, and (in this fork) Linux Wayland computers. Use the keyboard, mouse and trackpad of any device to control any nearby device, with the same native feel everywhere; play the audio of several devices through the speakers or headphones connected to one of them; share the clipboard and drag and drop between devices; discover devices on the local network automatically; all traffic is encrypted by default.

## Linux Fork Status (`linux-port`)

Tested on **CachyOS / Arch Linux (KDE Plasma Wayland + PipeWire, GNOME 51 Wayland + PipeWire)**:
- **Supported on Linux:**
  - Wayland display enumeration (`wl_output` + `xdg-output`)
  - Wayland keyboard/mouse capture & injection (`xdg-desktop-portal` InputCapture / RemoteDesktop + `libei`)
  - Wayland clipboard synchronization (`ext-data-control-v1` on KDE Plasma; `org.freedesktop.portal.Clipboard` on GNOME; text/RTF/HTML/images)
  - GNOME keyboard repeat and touchpad/mouse natural-scroll preferences via GSettings
  - PipeWire system audio capture, real-time playback, endpoint volume/mute control, and mute recovery
  - PipeWire microphone capture and virtual microphone loopback (`Oink Microphone`)
  - Tauri desktop GUI, system tray (`libayatana-appindicator`), system theme tracking, and XDG autostart
  - UDP DSCP EF QoS and real-time audio thread scheduling
- **Current Limitations:**
  - Requires a Wayland compositor with `xdg-desktop-portal` (`InputCapture` / `RemoteDesktop`) support; clipboard sharing additionally needs `ext-data-control-v1` (KDE Plasma) or the Clipboard portal (GNOME). X11 is not supported.
  - Cross-screen cursor locator overlay (`oink-locator`) and Linux drag-and-drop file paste (`paste_file`) remain platform stubs.
  - Original Windows/macOS paths are preserved behind `#[cfg(...)]` gates, but have not been natively rebuilt on Windows/macOS from this fork branch.
  - Peer compatibility tested directly against upstream Windows `v0.3.6` (note: Windows `VB-Audio Virtual Cable` playback when receiving Linux `Opus5ms` microphone audio may require matching `48000 Hz` formats on both `CABLE Input` and `CABLE Output`).

### Building on Linux

1. Install system dependencies (Arch / CachyOS example):
   - Rust toolchain (`1.99.0` per `Cargo.toml`) & Node.js 24.14.1 (see `.node-version`) / npm
   - C toolchain (`gcc`/`clang`), `pkg-config`, `cmake`
   - `pipewire`, `libopus`, `openssl`, `webkit2gtk-4.1`, `gtk3`, `libayatana-appindicator`, `xdg-desktop-portal`, plus the desktop portal backend (`xdg-desktop-portal-kde` for KDE Plasma or `xdg-desktop-portal-gnome` for GNOME)
2. Build frontend assets and Rust release binaries:
   ```bash
   npm ci
   npm run -w apps/oink build
   cargo build --release -p oink-agent -p oink-ui --features custom-protocol
   ```
3. Run `./target/release/oink` (it automatically launches `oink --service` in the background and shows the tray/UI).

### Using Oink on GNOME (Wayland)

GNOME does not implement `ext-data-control-v1`, so Oink uses GNOME's XDG portals for input and clipboard access.

1. Log into a GNOME Wayland session (`echo $XDG_SESSION_TYPE` must print `wayland`; X11 is not supported) and make sure the GNOME portal backend is installed:
   - Arch / CachyOS: `sudo pacman -S xdg-desktop-portal xdg-desktop-portal-gnome`
   - Optional: install the AppIndicator extension for the tray icon (`gnome-shell-extension-appindicator`, extension ID `appindicatorsupport@rgcjonas.gmail.com`). Without it, the main window still works; only the tray icon is unavailable.
2. Start Oink:
   ```bash
   ./target/release/oink
   ```
   The UI launches the background service automatically. To run the backend in the foreground with logs, start `./target/release/oink-agent run` in a GNOME Wayland terminal first.
3. On first launch, allow GNOME's **Remote Desktop** and **Input Capture** portal permission prompts (the clipboard portal is attached to the Remote Desktop session). Oink stores the restore tokens in `~/.local/share/oink/linux-remote-desktop.token` and `~/.local/share/oink/linux-input-capture.token`, so later launches restore access without prompting again. Delete those files and restart Oink to force a fresh approval prompt.
4. Clipboard sync on GNOME goes through `org.freedesktop.portal.Clipboard` and works while Oink's backend is running and the portal session is authorized. If copying in an app does not reach the peer, confirm both token files exist, `xdg-desktop-portal-gnome` is installed, and the portal permission has not been revoked.
5. Keyboard repeat delay/rate and touchpad/mouse natural scrolling are read from `org.gnome.desktop.peripherals.{keyboard,touchpad,mouse}` via `gsettings` and refreshed every few seconds.
6. When a Mac controls this Linux device, the Mac's **Windows / Linux key mapping** setting applies (Linux uses the Windows-style Ctrl layout). The default **Mac feel** maps Command to Ctrl and Control to Super.

Useful checks while the service is running:

```bash
./target/release/oink-agent displays   # detected GNOME monitors
./target/release/oink-agent status     # service and sharing state
./target/release/oink-agent clipboard  # recent clipboard sync activity
```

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
