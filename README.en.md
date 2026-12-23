[简体中文](README.md)

# Qgenie

An Android device management and AI Agent workbench for Windows desktop and headless Linux x64 servers. Connect local emulators, USB physical devices, and wireless or remote ADB devices to mirror screens, send input, run multi-step Agent tasks, and replay execution history in one workspace.

> **Pre-release Notice**: Qgenie is currently in pre-release preparation, and prebuilt download packages are not yet published. Please build and run from source using the instructions below.

![Qgenie WebUI with sample devices](docs/assets/webui.png)

[Windows desktop preview](docs/assets/desktop.png) · Screenshots use sample devices. Official plugins use Chinese.

## Features

- **Unified Device Management**: Manage local Windows AVD emulators and snapshots, Linux ReDroid container slots, USB physical phones, and remote ADB endpoints.
- **Low-Latency Screen Mirroring**: Built on scrcpy with keyboard and mouse control, host/UHID text input, clipboard sync, screenshot capture, and drag-and-drop file/APK transfer.
- **Per-Device Agent Workbench**: Persistent sessions per device with editable multi-step task plans, action approval policies, live token/context telemetry, and step-by-step replay.
- **Device Perception**: Uses an optional signed Perception Helper (`helper.apk`) with Android Accessibility for fast UI tree inspection, falling back to basic perception when disabled.
- **Workshops, Plugins & Skills**: Extensible stage and tool runtime supporting built-in official plugins—including **App Workshop** (Kotlin Views or Compose `/apk` generation, local Gradle compilation, signature checks, and device verification), **Test Workshop**, Theme Workshop, Performance Overlay, Mini ADB Terminal, and APK Hot-Install Watcher—alongside MCP servers and `SKILL.md` skills.
- **Adaptive Modes & Localization**: UI language automatically follows the system or browser locale on first launch (Simplified Chinese for Chinese locales, English otherwise) and offers a switchable **Standard Mode** and **Developer Mode**.

## Planned Distribution Packages

Prebuilt binaries are not yet available for download. Once released, Qgenie will be distributed in three packages (see [Software Updates & Releases](docs/软件更新.md)):

- **`Qgenie-setup-x64.exe` (Windows x64 User Installer)**: Requires WebView2 Runtime. Installs per-user under `%LOCALAPPDATA%\Programs\Qgenie` without administrator privileges and preserves user settings, sessions, instances, and images upon uninstallation.
- **`Qgenie-windows-x64.zip` (Windows x64 Portable Archive)**: Requires WebView2 Runtime. Extract to a writable local directory and run `Qgenie.exe` directly with directory-isolated user data.
- **`Qgenie-linux-x64.tar.gz` (Linux x64 Headless Server)**: Headless WebUI server sharing the same Rust core, frontend, Agent, device, and plugin runtime as the desktop app (bundles `qgenie-server`, `runtime/helper.apk`, systemd units, and optional ReDroid scripts; no Tauri or WebView dependency).

## Quick Start from Source

### Windows x64 Desktop (`run.bat`)

**Prerequisites**:

1. Windows x64 with Microsoft Edge WebView2 Runtime, Rust 1.88+ MSVC toolchain, Visual Studio C++ Build Tools, and Node.js.
2. To build the Android Perception Helper (`helper.apk`) from source, install JDK 17 and Android SDK Platform 36 with required Gradle dependencies, and set `JAVA_HOME` and `ANDROID_HOME`. You can also specify `sdk.dir` in `helper/local.properties`.

**Build and Launch**:

1. Run `.\run.bat` in PowerShell from the repository root. The script builds the desktop binary and prepares missing Node runtime or helper APK artifacts. Subsequent launches can also open `Qgenie-debug.exe` directly.
2. USB and remote devices only require ADB (you can point to an existing SDK in **Settings → Components & Paths**). To run local emulators, fetch the image catalog in **Emulator & System Images** or click **Download & Manage** when creating an instance to install the emulator engine, ADB, and an AOSP or Google APIs system image on demand.
3. App Workshop's standalone APK build toolchain is optional and can be prepared on demand under **Extensions → App Workshop** only when `/apk` generation is needed (see [Storage & Migration](docs/存储与迁移.md)).

### Linux x64 Headless WebUI Server

Run as a regular non-root user on x86-64 GNU/Linux. Install Rust 1.88+ and system build tools. Prepare Linux `adb` (placed at `<home>/runtime/android/platform-tools/adb` or available in `PATH`) for device connections and Node.js for the plugin runtime.

Build `qgenie-server` from the repository root and start it with a dedicated data directory:

```sh
cargo build --locked --release --manifest-path src-tauri/Cargo.toml --no-default-features --features server --bin qgenie-server
cd src-tauri/target/release
./qgenie-server --home "$HOME/.local/share/qgenie" --port 8765
```

- **Local & SSH Access**: By default, `qgenie-server` binds only to `127.0.0.1` and writes an initial access token to `<home>/data/config/webui.json`. Open `127.0.0.1:8765` in a browser and sign in with that token. For remote hosts, tunnel the loopback port over SSH (`ssh -N -L 8765:127.0.0.1:8765 <user>@<host>`).
- **LAN & Security Boundaries**: LAN listening requires setting `QGENIE_WEB_TOKEN` (24–128 non-whitespace ASCII characters) and passing `--lan` explicitly. Because the built-in server speaks plain HTTP and grants device and Agent control to authenticated sessions, never expose it directly to the public internet.
- **Smoke Verification**: From the repository root with Node.js installed, verify headless startup, auth, and WebUI RPC without a physical device:

```sh
node tools/server-smoke.mjs src-tauri/target/release/qgenie-server
```

For systemd deployment, optional ReDroid container management, and server-side App Workshop setup, see [Headless Linux WebUI Server](docs/Linux服务.md).

## Documentation

Current detailed guides (in Chinese):

- [User Guide](docs/使用指南.md) · [Storage & Migration](docs/存储与迁移.md)
- [Headless Linux WebUI Server](docs/Linux服务.md)
- [Agent Execution & Sessions](docs/Agent.md)
- [Plugin System](docs/插件系统.md) · [Plugin Author Guide](docs/插件作者指南.md) · [Plugin SDK](sdk/README.md)
- [Development & Release Checks](docs/开发.md) · [Plugin Performance Baseline](docs/性能基线.md)
- [Software Updates & Releases](docs/软件更新.md) · [Public Beta Feedback Guide](docs/公测反馈.md)

## License & Privacy

- First-party source code is licensed under the [MIT License](LICENSE). Logos, character artwork, and bundled third-party notices are listed in [Third-Party Notices & Asset Manifest](THIRD_PARTY_NOTICES.md).
- For bug reports or suggestions, see the [Public Beta Feedback Guide](docs/公测反馈.md). You can optionally export a local diagnostic ZIP (`diagnostics.json` only, never auto-uploaded) from **Settings → About → Export Diagnostics** and inspect it before sharing.
- Active runtime directories may contain model API keys, session logs, screenshots, WebUI tokens, and virtual device disks. Publish only reviewed Git source commits—never archive and upload a live working directory—and verify third-party license terms before redistributing external components.
