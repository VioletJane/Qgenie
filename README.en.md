<p align="center"><img src="src/logo.png" width="80" alt="Qgenie"></p>

<h1 align="center">Qgenie</h1>

<p align="center"><strong>Your Android workbench</strong><br>Control a phone from your computer, give an AI agent a task, or build and test an Android app together.</p>

<p align="center"><a href="README.md">简体中文</a> · <a href="#quick-start-from-source">Build from source</a> · <a href="#documentation">Guides</a></p>

**Pre-release** · Installers are not available yet.

![Pixel Island running on an Android emulator next to the Agent's APK delivery in Qgenie](docs/assets/island.png)

<p align="center">Windows desktop · <a href="docs/assets/linux.png">Linux WebUI in action</a> · <a href="docs/assets/webui.png">English UI preview</a></p>

## Connect a device

Mirror a USB phone, remote ADB device, or emulator. Use your mouse and keyboard, share the clipboard, capture screenshots, and transfer files. Mirroring a phone requires neither an emulator image nor an AI model.

Once you configure a model, choose a device and try this request.

> Open Settings and find the Android version. Don't change anything.

Watch the agent navigate, review approval requests, and replay the steps later. Each device keeps its own conversation.

## From a focus timer to a tiny island

> Build a pixel-art focus timer. Earn coins as you focus, then spend them on a cherry tree and a windmill to grow your island.

We used **App Workshop** to build Pixel Island, install its APK on an emulator, and verify the installed build. Here’s the same island by day, at sunset, and on a rainy night.

<p align="center">
  <img src="docs/assets/day.png" width="31%" alt="Windmill and cherry tree by day">
  <img src="docs/assets/dusk.png" width="31%" alt="The pier at sunset">
  <img src="docs/assets/night.png" width="31%" alt="The lighthouse on a rainy night">
</p>

Does the tree stay where you planted it after a restart? Does the timer award coins? **Test Workshop** records the expected outcome, actual behavior, and evidence for each build. All nine checks in this demo passed.

![Pixel Island test report with the first launch check expanded](docs/assets/report.png)

## A little company

<img align="right" src="docs/assets/fish.png" width="180" alt="The desktop companion reacts to being picked up">

Pick up **大肥鱼**, the companion who lives beside your mirrored screen. Let her explore and see what she writes in her journal.

Enable Performance Overlay to track frame rate and memory, customize colors with Theme Workshop, or connect your own tools using [plugins](docs/插件作者指南.md), skills, and MCP.

The interface follows your system or browser language. You can switch between English and Simplified Chinese. Official plugins are in Chinese.

<br clear="all">

## Planned Distribution Packages

Prebuilt binaries are not yet available for download. Once released, Qgenie will be distributed in three packages (see [Software Updates](docs/软件更新.md)):

- **`Qgenie-setup-x64.exe` (Windows x64 User Installer)**: Requires WebView2 Runtime. Installs per-user under `%LOCALAPPDATA%\Programs\Qgenie` without administrator privileges and preserves user settings, sessions, instances, and images upon uninstallation.
- **`Qgenie-windows-x64.zip` (Windows x64 Portable Archive)**: Requires WebView2 Runtime. Extract to a writable local directory and run `Qgenie.exe` directly with directory-isolated user data.
- **`Qgenie-linux-x64.tar.gz` (Linux x64 Headless Server)**: Headless WebUI server sharing the same Rust core, frontend, Agent, device, and plugin runtime as the desktop app (bundles `qgenie-server`, `runtime/helper.apk`, systemd units, and optional ReDroid scripts; no Tauri or WebView dependency).

## Quick Start from Source

<details>
<summary>Windows and Linux prerequisites and commands</summary>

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

For systemd deployment, optional ReDroid container management, and server-side App Workshop setup, see [Headless Linux WebUI Server](docs/Linux服务.md).

</details>

## Documentation

Current detailed guides (in Chinese):

- [User Guide](docs/使用指南.md) · [Storage & Migration](docs/存储与迁移.md)
- [Headless Linux WebUI Server](docs/Linux服务.md)
- [Software Updates](docs/软件更新.md) · [Public Beta Feedback Guide](docs/公测反馈.md)

## License & Privacy

- First-party source code is licensed under the [MIT License](LICENSE). Logos, character artwork, and bundled third-party notices are listed in [Third-Party Notices & Asset Manifest](THIRD_PARTY_NOTICES.md).
- For bug reports or suggestions, see the [Public Beta Feedback Guide](docs/公测反馈.md). You can optionally export a local diagnostic ZIP (`diagnostics.json` only, never auto-uploaded) from **Settings → About → Export Diagnostics** and inspect it before sharing.
- Active runtime directories may contain model API keys, session logs, screenshots, WebUI tokens, and virtual device disks. Keep these files private when sharing feedback.
