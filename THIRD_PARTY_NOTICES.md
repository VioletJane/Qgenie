# Qgenie 发行说明 · 许可与素材

根目录 LICENSE 的 MIT 条款仅适用于本项目自有代码。下列外部组件、名称、标识及美术素材不随自有代码一并授权。

## 素材清单

| 内容 | 仓库位置 | 分发范围 |
| --- | --- | --- |
| Qgenie Logo、应用图标、网页图标 | src/logo.png、src-tauri/icons/ | 项目方确认可随 Qgenie 分发 |
| 大肥鱼正面、背面、侧面、闭眼立绘 | plugins/com.qgenie.big-fat-fish/assets/、src-tauri/templates/examples/big-fat-fish/assets/ | 项目方确认可随 Qgenie 分发 |

以上授权不代表单独使用、再许可或商标授权。原始素材和授权凭证由项目方保管。修改或新增素材时应同步核对授权范围。

## 随包组件

- [scrcpy-server 5.0.1](https://github.com/Genymobile/scrcpy/tree/v5.0.1) · Genymobile 及贡献者，Apache License 2.0。内嵌 vendor/scrcpy-server.jar，SHA-256 为 764eb6f79811d5211fe9df341120882ba9994c7a61b897d7bf3fb662e53bc536。
- [Kotlin 标准库](https://github.com/JetBrains/kotlin) · JetBrains 及贡献者，Apache License 2.0。随 Android 感知助手分发。Apache 许可全文见 licenses/Apache-2.0.txt。
- [Node.js](https://nodejs.org/dist/v24.24.0/) · Windows x64 包附官方 node.exe。Node.js 及其内含组件的许可和声明见 runtime/node/LICENSE。Linux 使用系统安装的 Node.js。
- Rust 依赖由 Cargo.lock 锁定，发行包的 licenses/Rust.txt 按平台列出包名、版本、来源及许可文本，包含构建依赖。WebView2 绑定、alloc-stdlib、selectors 缺少随 crate 提供的许可文件，分别补录自 [webview2-rs](https://github.com/wravery/webview2-rs/blob/edc2caf886175ccaebe86078c9cfe1ae2a187328/LICENSE)、[rust-alloc-no-stdlib](https://github.com/dropbox/rust-alloc-no-stdlib) 和 [MPL 2.0](https://www.mozilla.org/MPL/2.0/)。
- 源码中的 [Gradle Wrapper](https://github.com/gradle/gradle) 由 Gradle 项目提供，Apache License 2.0。桌面及服务端压缩包不含 Gradle 发行版。

Android SDK、ADB、模拟器、系统镜像、Docker、ReDroid 镜像、JDK 和 WebView2 运行时由用户自行安装或按需下载，适用各自的许可。第三方插件和模型服务遵循各自提供方的条款。
