<p align="center"><img src="src/logo.png" width="80" alt="Qgenie"></p>

<h1 align="center">Qgenie</h1>

<p align="center"><strong>你的 Android 工作台</strong><br>用键鼠操作手机，让 AI 助手执行任务，或一起开发和测试 Android 应用。</p>

<p align="center"><a href="README.en.md">English</a> · <a href="docs/使用指南.md">使用指南</a> · <a href="docs/Linux服务.md">Linux 部署</a> · <a href="docs/公测反馈.md">问题反馈</a></p>

**公测准备中** · 暂无安装包，可[从源码启动](#从源码启动)。

![Windows 实拍，左侧选择实例，中间运行《像素小岛》，右侧是 Agent 的 APK 交付结果](docs/assets/island.png)

<p align="center">Windows 桌面实拍 · <a href="docs/assets/linux.png">Linux WebUI 实拍</a> · <a href="docs/assets/webui.png">英文界面预览</a></p>

## 先连上一台设备

连接 USB 真机、远程 ADB 设备或模拟器，就能在电脑上滑动、打字、截图和传文件。只用真机投屏，无需下载模拟器镜像，也不用配置模型。

配置模型后，选中设备，在右侧输入一句话试试。

> 打开系统设置，找到 Android 版本，只查看，不修改任何设置。

你可以看着助手在屏幕上操作，检查需要批准的请求，完成后回放步骤。每台设备有自己的会话。

## 从一个想法到一座小岛

> 做一个像素风的专注计时器。每专注一段时间就能赚金币，用它买一棵樱花树、一架风车，慢慢建起自己的小岛。

这是我们用 **应用工坊** 实测的《像素小岛》。助手生成了 APK，安装到模拟器并核对版本。下面是同一个应用里的白天、黄昏和雨夜。

<p align="center">
  <img src="docs/assets/day.png" width="31%" alt="白天，海边的风车和樱花树">
  <img src="docs/assets/dusk.png" width="31%" alt="黄昏，夕阳下的码头">
  <img src="docs/assets/night.png" width="31%" alt="雨夜，灯塔亮起">
</p>

摆好的树重开后还在吗？专注倒计时结束，金币会到账吗？把同一版 APK 交给 **测试工坊**，就能按版本查看用例、预期、实际结果和证据。下图是这次演示的报告，9 项用例全部通过。

![像素小岛测试报告，展开首次启动初始状态用例](docs/assets/report.png)

## 工作台里还住着一条鱼

<img align="right" src="docs/assets/fish.png" width="180" alt="大肥鱼被拖起时的反应">

启用 **大肥鱼**，她会在投屏旁陪你。试着把她拎起来，或者让她出去「放风」，回来翻翻她写的手账。

想看帧率和内存占用，可以开启 **性能悬浮窗**。喜欢自己配色，可以打开 **主题工坊**。还可以通过[插件](docs/插件作者指南.md)、技能和 MCP 接入自己的工具。

界面默认跟随系统或浏览器语言，可手动切换中英文。官方插件保留中文。

<br clear="all">

## 选哪个版本

| 使用场景 | 计划提供的文件 | 使用方式 |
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
