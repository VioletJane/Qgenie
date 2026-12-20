# Qgenie Server 预览版

Linux x86-64 无界面入口与 Windows 桌面共用 qgenie_core、WebUI、Agent、设备和插件运行时。服务端构建不包含 Tauri、窗口、托盘、WebView 或桌面调试桥。Windows 桌面无需启动本服务。

## 启动

预览包面向 x86-64 GNU/Linux，交叉编译目标为 glibc 2.31。请以普通用户运行。若使用源码，在仓库根目录先执行以下命令。

```sh
cargo build --locked --release --manifest-path src-tauri/Cargo.toml --no-default-features --features server --bin qgenie-server
cd src-tauri/target/release
```

使用预览包时，解压进入程序目录即可。

```sh
./qgenie-server --home "$HOME/.local/share/qgenie" --port 8765
```

默认只监听 127.0.0.1。首次本地启动生成访问令牌，保存在服务数据目录的 data/config/webui.json 中。用浏览器打开 http://127.0.0.1:8765，输入其中的 token。远程使用时建议在自己的电脑上做 SSH 端口转发。

```sh
ssh -N -L 8765:127.0.0.1:8765 user@server
```

如需局域网访问，启动前通过服务管理器设置 QGENIE_WEB_TOKEN，并显式添加 --lan。使用随机生成的独立令牌，长度 24 至 128 个非空白 ASCII 字符。环境令牌不写入配置。--lan 会监听所有 IPv4 接口。服务使用 HTTP，请勿直接暴露到公网。浏览器连接拥有设备管理和 Agent 操作能力。

## 运行边界

- 目录按 --home、QGENIE_HOME、XDG_DATA_HOME/qgenie、HOME/.local/share/qgenie 顺序选择。请使用独立的绝对路径，切勿与运行中的桌面程序共用目录。
- 只提供 WebUI。监听范围及令牌由服务启动配置控制。桌面文件选择器、外部控制通道和入站 MCP 服务不开放。保留主 Agent 的工具及审批机制。
- 使用设备前需自行准备 Linux 版 ADB，默认路径为服务数据目录下的 runtime/android/platform-tools/adb。可以将系统的 adb 链接到该位置。网络工具需 curl、系统 CA 证书，插件运行时需 Node.js。独立安装的插件放在服务数据目录的 plugins 下。
- 本包不提供 Android 实例、镜像、ReDroid、Helper APK、Node 或 Linux APK 工具链。Windows 专用的安装包不能直接用于 Linux。当前仅完成共用核心和服务入口，尚未在 Linux 实机验收投屏、设备操作或 APK 构建。
- Ctrl+C 或 SIGTERM 会结束服务并清理流、插件和子进程，不主动关闭已运行的模拟器。--stop-on-eof 用于自动化测试。

## 本机验证

有 Node.js 的 Linux 环境中，在仓库根目录运行以下命令。测试创建临时目录，检查登录、WebUI RPC、访问隔离及正常退出，不需要真实设备。

```sh
node tools/server-smoke.mjs src-tauri/target/release/qgenie-server
```
