<p align="center"><img src="src/logo.png" width="80" alt="Qgenie"></p>

<h1 align="center">Qgenie</h1>

<p align="center">在一个窗口里连接 Android 设备、控制屏幕，并让 AI 助手执行任务。</p>

<p align="center"><a href="README.en.md">English</a> · <a href="docs/使用指南.md">使用指南</a> · <a href="docs/Linux服务.md">Linux 部署</a> · <a href="docs/公测反馈.md">问题反馈</a></p>

**公测准备中** · 尚未发布安装包。开发者可[从源码启动](#从源码启动)。只想使用软件的朋友，建议等首个公测包。

![Windows 工作台，左侧选择实例，中间投屏，右侧与助手对话](docs/assets/desktop.png)

*Windows 桌面界面，使用示例实例展示。另见 [Linux WebUI 英文界面](docs/assets/webui.png)。*

## 可以用它做什么

- **连接和控制手机**　连接 USB 真机或远程 ADB，使用键鼠输入、共享剪贴板、截图和传文件。只连真机时，无需下载模拟器镜像。
- **让助手操作设备**　选中设备，配置模型，试着说「打开系统设置，找到 Android 版本，只查看，不改动」。可以检查操作步骤、审批请求和历史回放。
- **开发与测试 APK**　启用应用工坊，描述想做的应用，例如「做一个本地计数器，只生成 APK，不安装」。测试工坊可以按版本记录用例、证据和缺陷。
- **按需扩展**　用插件、技能和 MCP 接入其他工具。界面默认跟随系统或浏览器，可在设置里切换中英文。官方插件保留中文。

## 选哪个版本

| 使用场景 | 计划提供的文件 | 使用方式 |
| --- | --- | --- |
| Windows x64 日常使用 | `Qgenie-setup-x64.exe` | 安装到当前用户目录，无需管理员权限。卸载保留个人数据 |
| Windows x64 便携使用 | `Qgenie-windows-x64.zip` | 解压到可写目录，运行 `Qgenie.exe` |
| Linux x64 服务器 | `Qgenie-linux-x64.tar.gz` | 后台运行，通过浏览器使用，可选配 ReDroid |

Windows 需要 WebView2，可在资源页按需下载 AVD 引擎和镜像。首次启动可选日常或开发模式，之后随时可以更改。

## 从源码启动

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

## 数据与权限

模型执行任务时可能接收屏幕、控件文字或相关文件。请先了解模型服务商的数据政策，检查敏感操作再授权。分享问题前先检查诊断包，不要上传整个运行目录。

[操作与工坊](docs/使用指南.md) · [数据迁移](docs/存储与迁移.md) · [Agent 与会话](docs/Agent.md) · [插件系统](docs/插件系统.md) · [编写插件](docs/插件作者指南.md) · [SDK](sdk/README.md) · [开发说明](docs/开发.md) · [发布流程](docs/发布入门.md)

自有代码采用 [MIT 许可](LICENSE)。Logo、立绘和第三方组件的使用范围见[许可与素材清单](THIRD_PARTY_NOTICES.md)。
