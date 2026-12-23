<h1 align="center">Qgenie</h1>

<p align="center"><strong>一体式 Android Agent</strong><br>用键鼠操控手机，交给 Agent 执行任务，或从一句需求开始，开发、测试和调试 Android 应用。</p>

<p align="center"><a href="README.en.md">English</a> · <a href="#从源码启动">从源码启动</a> · <a href="docs/使用指南.md">使用指南</a> · <a href="docs/Linux服务.md">Linux 部署</a> · <a href="docs/公测反馈.md">问题反馈</a></p>

[![Qgenie 宣传片封面，点击获取完整视频。左侧是产品定位，右侧是正在运行像素小岛的 Android 工作台](docs/assets/cover.png)](https://github.com/VioletJane/Qgenie/raw/refs/heads/main/docs/assets/qgenie.mp4)

<p align="center"><strong>▶ <a href="https://github.com/VioletJane/Qgenie/raw/refs/heads/main/docs/assets/qgenie.mp4">观看或下载完整宣传片</a></strong>　01:58 · 1440p · MP4 · 25.5 MB　<a href="docs/assets/qgenie.mp4">仓库内文件</a></p>

视频速览　00:04 开发 APK　·　00:13 自主测试　·　00:42 操作手机　·　01:02 日志诊断　·　01:25 插件市场与开发　·　01:38 大肥鱼放风

**[首个公开测试版 · v0.1.0-beta.1](https://github.com/VioletJane/Qgenie/releases/tag/v0.1.0-beta.1)**　[Windows 安装版](https://github.com/VioletJane/Qgenie/releases/download/v0.1.0-beta.1/Qgenie-setup-x64.exe) · [便携版](https://github.com/VioletJane/Qgenie/releases/download/v0.1.0-beta.1/Qgenie-windows-x64.zip) · [Linux 服务端](https://github.com/VioletJane/Qgenie/releases/download/v0.1.0-beta.1/Qgenie-linux-x64.tar.gz)

只想投屏？连接真机就能使用，无需配置模型或下载模拟器镜像。首次使用请选择上面的完整安装包，感知助手已随包提供。

## 说出想法，让 Agent 把它装进手机

> 做一个像素风的专注计时器。每专注一段时间就赚一些金币，用它们买樱花树和风车。天黑了，让岛上的灯塔亮起来。

这是用 **应用工坊** 做出来的《像素小岛》。左边选设备，中间看应用实际运行，右边随时给 Agent 提需求、看构建进度、拿到 APK。

![Windows 桌面实拍，像素小岛运行在模拟器中，右侧是 Agent 的 APK 交付结果](docs/assets/island.png)

Agent 可以直接修改 Kotlin 工程，遇到编译错误就查看报错、修改代码、重新构建。你可以只拿 APK，也可以要求它安装到指定实例、核对版本，再打开应用验收。

<p align="center">
  <img src="docs/assets/day.png" width="31%" alt="白天，风车和樱花树">
  <img src="docs/assets/dusk.png" width="31%" alt="黄昏，夕阳下的码头">
  <img src="docs/assets/night.png" width="31%" alt="雨夜，灯塔亮起">
</p>

### Agent 自己测试，发现问题再自己修复

> 买一棵树摆好，关掉应用再打开，看看它还在不在。再试试倒计时结束后金币会不会到账。

启用 **测试工坊**，Agent 可以在设备上逐步操作，对照预期检查结果。遇到问题，让它记录复现步骤、查看日志、回到工程修复，再装上新版本复测。每轮报告都能回看版本、用例和证据。

<details>
<summary>查看《像素小岛》实测报告 · 本次 9 项用例全部通过</summary>

![测试报告，展开首次启动初始状态用例](docs/assets/report.png)

</details>

## 三种方式，接入 Android

![自建实例、USB 真机、远程 ADB 三种连接方式](docs/assets/controls.png)

| 手边有什么 | 从哪里开始 |
| --- | --- |
| 一台电脑或服务器 | 在 Windows 创建 AVD，或在配置好 ReDroid 的 Linux 服务器上创建实例 |
| 一部 Android 手机 | 开启 USB 调试并授权，Android 11 及以上也可无线配对 |
| 已开放 ADB 的远程设备 | 在可信网络内填入设备地址和端口，按需完成配对或授权 |

投屏基于 **scrcpy**。滑动、打字、共享剪贴板、截图、传文件都能在电脑上完成。长边、帧率、码率和触摸点可按设备调整。每台设备保留自己的会话，切换时能接着上次的任务继续。

## 一句话交代任务，每一步都能回看

> 打开系统设置，找到 Android 版本。只查看，不修改任何设置。

![控件检视，查看 Android 界面里可交互的控件和属性](docs/assets/inspect.png)

- **选你熟悉的模型** · 配置内置供应商或自定义 API。执行任务时，Agent 可以结合屏幕和控件树定位目标。
- **少等几轮** · 定位、点击、输入等可预判的操作可以合并执行。工具和技能按需加载，减少重复发送的上下文，界面可查看 Token 用量。
- **看清它做过什么** · 在操作前检查审批请求，完成后按步骤回看画面与控件树。历史回放不会再次操作设备，也不会调用模型。

## Logcat 报红，先让 Agent 看看

![Agent 根据 Logcat 日志定位到 mapper.ranchu，本次未发现闹钟应用崩溃](docs/assets/diagnosis.png)

在开发模式下按应用、级别或正则筛选日志，一键交给 Agent 诊断。视频里，闹钟操作后出现了一条红色日志。Agent 追到模拟器图形组件 `mapper.ranchu`，没有找到闹钟应用崩溃的证据。先确认错误来自哪里，再决定要不要改代码。

## 把自己的工具接进来

| 想做什么 | 怎么接入 |
| --- | --- |
| 复用一套测试或排障步骤 | 写成 **Skill**，需要时再让 Agent 读取 |
| 让内置 Agent 使用现有工具 | 添加 **MCP** 服务，支持 stdio 和 HTTP |
| 让外部 Agent 操作 Android | 在桌面端把设备能力提供给支持 MCP 的客户端，例如 Codex。可审批操作、撤销连接 |

### 从插件市场到自己的插件

官方插件包括应用工坊、测试工坊、性能悬浮窗和主题工坊。插件市场还会从 GitHub 发现带有 `qgenie-plugin` 主题的项目。安装前请核对来源和所需权限。

<p align="center">
  <img src="docs/assets/market.png" width="49%" alt="插件市场界面示例，使用演示数据">
  <img src="docs/assets/extensions.png" width="49%" alt="JavaScript 插件接口，可读设备状态、响应事件、注册工具和保存数据">
</p>

想在设备连接时自动打开自己的面板，或者给 Agent 加一个团队专用工具？用 **JavaScript SDK** 就能把界面、设备事件、工具和本地数据接起来。插件按需声明能力，由你授权。[从第一个插件开始 →](docs/插件作者指南.md)

### 工作台里还住着一条鱼

<img align="right" src="docs/assets/fish.png" width="136" alt="大肥鱼被拎起来时的反应">

把 **大肥鱼** 拎起来，轻轻晃一下，看看她的反应。你也可以让她出去「放风」，她会自己玩、自己探索手机。回来翻翻她的手账，看看她刚才去了哪里。

<br clear="all">

![大肥鱼放风实录，她自己打开了行囊清单](docs/assets/roaming.png)

## 在桌面操作，也能从浏览器接手

Windows 提供桌面工作台，Linux 可只运行后台服务，用 WebUI 连接。主界面默认跟随系统或浏览器语言，支持手动切换中英文。官方插件保留中文。

[![Linux WebUI 实拍，点击查看原图](docs/assets/linux.png)](docs/assets/linux.png)

[查看英文界面](docs/assets/webui.png) · [部署 Linux 服务](docs/Linux服务.md)

## 选哪个版本

| 使用场景 | 下载文件 | 使用方式 |
| --- | --- | --- |
| Windows x64 日常使用 | `Qgenie-setup-x64.exe` | 安装到当前用户目录，无需管理员权限。卸载保留个人数据 |
| Windows x64 便携使用 | `Qgenie-windows-x64.zip` | 解压到可写目录，运行 `Qgenie.exe` |
| Linux x64 服务器 | `Qgenie-linux-x64.tar.gz` | 后台运行，通过浏览器使用，可选配 ReDroid |

Windows 需要 WebView2，可在资源页按需下载 AVD 引擎和镜像。首次启动可选日常或开发模式，之后随时可以更改。

## 从源码启动

<details>
<summary>展开 Windows 和 Linux 的环境要求与启动命令</summary>

在仓库根目录执行。首次构建需要下载依赖。普通投屏不需要配置 AI 模型。

### Windows PowerShell

准备 Rust 1.88+ MSVC、Visual Studio C++ 构建工具、WebView2 和 Node.js。首次构建还会编译 Android 感知助手，需要 JDK 17 和 Android SDK Platform 36。请设置 `JAVA_HOME` 和 `ANDROID_HOME`，也可在 `helper/local.properties` 用 `sdk.dir` 指定 SDK。

```powershell
.\run.bat
```

脚本编译并启动桌面端。源码没变时可直接打开本机生成的 `Qgenie-debug.exe`。更新源码后再运行脚本。

### Linux x86-64

使用普通用户，准备 Rust 1.88+ 和系统编译工具。连接设备需 ADB，插件运行需要 Node.js。

```sh
cargo run --locked --manifest-path src-tauri/Cargo.toml --no-default-features --features server --bin qgenie-server -- --home "$HOME/.local/share/qgenie" --port 8765
```

本机打开 `http://127.0.0.1:8765`，使用数据目录下 `data/config/webui.json` 中的令牌登录。远程访问、助手和容器配置请看 [Linux 服务指南](docs/Linux服务.md)。不要直接把控制端口暴露到公网。

</details>

## 数据与权限

模型执行任务时可能接收屏幕、控件文字或相关文件。请先了解模型服务商的数据政策，检查敏感操作再授权。分享问题前先检查诊断包，不要上传整个运行目录。

[使用指南](docs/使用指南.md) · [存储与迁移](docs/存储与迁移.md) · [软件更新](docs/软件更新.md) · [Linux 部署](docs/Linux服务.md) · [问题反馈](docs/公测反馈.md)

自有代码采用 [MIT 许可](LICENSE)。Logo、立绘和第三方组件的使用范围见[许可与素材清单](THIRD_PARTY_NOTICES.md)。
