<h1 align="center">Qgenie</h1>

<p align="center"><strong>An all-in-one Android agent</strong><br>Control your phone with a mouse and keyboard, delegate tasks, or build and test Android apps on a connected device.</p>

<p align="center"><a href="README.md">简体中文</a> · <a href="#quick-start-from-source">Build from source</a> · <a href="#documentation">Guides</a></p>

[![Qgenie demo. Click to open the full video showing a connected device alongside the agent conversation.](docs/assets/cover.png)](https://github.com/VioletJane/Qgenie/raw/refs/heads/main/docs/assets/qgenie.mp4)

<p align="center"><strong>▶ <a href="https://github.com/VioletJane/Qgenie/raw/refs/heads/main/docs/assets/qgenie.mp4">Watch or download the demo</a></strong> · Chinese · 01:58 · 1440p · MP4 · 25.5 MB · <a href="docs/assets/qgenie.mp4">Video file</a></p>

`00:04` Build an APK · `00:13` Test it · `00:42` Control a phone · `01:02` Diagnose logs · `01:25` Explore plugins · `01:38` Meet 大肥鱼

**[First public beta · v0.1.0-beta.1](https://github.com/VioletJane/Qgenie/releases/tag/v0.1.0-beta.1)** · [Windows installer](https://github.com/VioletJane/Qgenie/releases/download/v0.1.0-beta.1/Qgenie-setup-x64.exe) · [Portable ZIP](https://github.com/VioletJane/Qgenie/releases/download/v0.1.0-beta.1/Qgenie-windows-x64.zip) · [Linux server](https://github.com/VioletJane/Qgenie/releases/download/v0.1.0-beta.1/Qgenie-linux-x64.tar.gz)

Mirroring a phone requires neither an emulator image nor an AI model. All three packages include the Android helper.

## From a prompt to an app on your phone

> Make a pixel-art focus timer. Earn coins for focusing, then buy a cherry tree and a windmill for a tiny island. When night falls, light up the lighthouse.

We made **Pixel Island** in App Workshop. Pick a device on the left, watch the app run in the center, and follow the build in the agent conversation on the right.

![Pixel Island running on an Android emulator next to the APK delivery in Qgenie](docs/assets/island.png)

The agent can edit Kotlin sources, read compiler errors, and rebuild. Ask for just the APK, or have the agent install it on the selected device, verify the build, and open it for testing.

<p align="center">
  <img src="docs/assets/day.png" width="31%" alt="Windmill and cherry tree by day">
  <img src="docs/assets/dusk.png" width="31%" alt="The pier at sunset">
  <img src="docs/assets/night.png" width="31%" alt="The lighthouse on a rainy night">
</p>

### Let the agent test, fix, and retest

> Buy a tree and place it on the island. Close the app and reopen it. Is the tree still there? Do the coins arrive when the timer ends?

With Test Workshop enabled, the agent can run each check on the device and compare the outcome with the expected result. If a check fails, ask it to record reproduction steps, inspect logs, fix the project, and rerun the check on a new build.

<details>
<summary>Pixel Island test report · All 9 checks passed in this run</summary>

![Test results with the initial state check expanded](docs/assets/report.png)

</details>

## Three ways to connect

![Local instances, USB phones, and remote ADB connections](docs/assets/controls.png)

| Device | Getting started |
| --- | --- |
| Virtual Android device | Create an AVD on Windows or a ReDroid instance on a configured Linux server |
| Physical phone | Enable USB debugging and authorize the computer, or pair wirelessly on Android 11+ |
| Remote ADB device | Enter its address and port on a trusted network |

Mirroring uses **scrcpy**. Type, swipe, share the clipboard, take screenshots, and transfer files. Adjust resolution, frame rate, bitrate, and touch indicators per device. Each device keeps its own conversation.

## Give the agent a task and review each step

> Open Settings and find the Android version. Don't change anything.

![Inspecting the Android UI hierarchy and control properties](docs/assets/inspect.png)

- **Choose a model.** Use a supported provider or configure your own API. The agent can use screen captures and the UI hierarchy to locate controls.
- **Reduce round trips.** The agent can group predictable actions together and load tools and skills on demand to save context. Check token usage in the conversation.
- **Review decisions.** Check approval requests as they come in. Replay saved steps without running the model or repeating actions on the device.

## A red Logcat line. Did the app crash?

![Agent diagnosis tracing a log entry to mapper.ranchu](docs/assets/diagnosis.png)

In developer mode, filter logs by app, severity, or regular expression and send them to the agent in one click. In the demo, a red line appeared after setting an alarm. The agent traced it to the emulator's graphics component, `mapper.ranchu`, and found no evidence of a crash in the clock app.

## Bring your own tools

- **Skills** package repeatable workflows such as a test plan or a debugging checklist.
- **MCP** connects the built-in agent to tools over stdio or HTTP.
- **External agents** such as Codex can use Android tools through the desktop MCP server. You can review operations and revoke access.

### Find a plugin or build your own

Official plugins include App Workshop, Test Workshop, a performance overlay, and a theme editor. The marketplace discovers GitHub projects tagged `qgenie-plugin`. Check the source and permissions before installing.

<p align="center">
  <img src="docs/assets/market.png" width="49%" alt="Marketplace interface with illustrative listings">
  <img src="docs/assets/extensions.png" width="49%" alt="JavaScript SDK interfaces for events, device state, tools, and storage">
</p>

Use the **JavaScript SDK** to build a custom panel, respond to device events, store plugin data, or register an agent tool. Plugins declare the capabilities they need for you to approve. [Plugin author guide (Chinese) →](docs/插件作者指南.md)

### A companion on your desktop

<img align="right" src="docs/assets/fish.png" width="136" alt="大肥鱼 being picked up">

Pick up **大肥鱼** and give her a gentle shake, or let her roam and explore the phone on her own. Read her journal when she gets back.

<br clear="all">

![大肥鱼 exploring a packing list app](docs/assets/roaming.png)

## Desktop or browser

Use the Windows desktop app or run the Linux service and connect through the WebUI. The interface follows the system or browser language by default. You can switch between Chinese and English. Official plugins remain in Chinese.

![Linux WebUI](docs/assets/linux.png)

[Preview the English interface](docs/assets/webui.png) · [Linux setup](docs/Linux服务.md)

## Choose a package

For first-time setup, choose a complete package below. See [Software Updates](docs/软件更新.md) for future upgrades.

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
