# Qgenie Server · Linux x64

Linux x86-64 无界面入口与 Windows 桌面共用 qgenie_core、WebUI、Agent、设备和插件运行时。服务端构建不包含 Tauri、窗口、托盘、WebView 或桌面调试桥。Windows 桌面无需启动本服务。

## 启动

发行包面向 x86-64 GNU/Linux，发布流水线在 Ubuntu 22.04 构建。请以普通用户运行。若使用源码，在仓库根目录先执行以下命令。

```sh
cargo build --locked --release --manifest-path src-tauri/Cargo.toml --no-default-features --features server --bin qgenie-server
cd src-tauri/target/release
```

使用发行包时，解压后从包含 qgenie-server 的根目录执行命令。下文的 redroid/ 和 systemd 单元均相对此目录。源码用户可从 tools/ 取得对应文件。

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
- 使用设备前需自行准备 Linux 版 ADB，默认路径为服务数据目录下的 runtime/android/platform-tools/adb。该路径缺少 adb 时，Linux 服务端会查找 PATH 中的 adb。网络工具使用内置 HTTP 与系统 CA 证书，插件运行时需 Node.js。独立安装的插件放在服务数据目录的 plugins 下。
- 本包附带 ReDroid 管理脚本和 runtime/helper.apk，不内置 Android 镜像、Docker、ADB、Node 或 Linux APK 工具链。已在 Ubuntu x86-64 上验证 WebUI、ADB、截图、scrcpy 视频流和 Node 插件调用。应用构建按下文单独启用。

### 可选的应用工坊

仅支持 Linux x86-64 独立服务。管理员先准备 OpenJDK 17 JDK 和系统 CA 证书。可在服务环境设置 `QGENIE_APK_BUILD=1`，重启服务并启用插件，从「扩展 → 应用工坊 → 准备环境」查看组件和许可，确认后下载和自检。也可用服务账户在同一数据目录执行以下维护命令（先退出占用该目录的服务）。准备命令会联网下载缺失的组件和 Maven 依赖，不会启动 WebUI。

```bash
export QGENIE_HOME=/var/lib/qgenie
/opt/qgenie/qgenie-server --apk-kit plan
# 阅读并同意输出中的组件和许可后，使用本次计划的 ticket
/opt/qgenie/qgenie-server --apk-kit '替换成计划中的 ticket'
```

环境自检成功后即可开始构建。在绑定设备的主 Agent 中输入 `/apk --compose 做一个计数器，仅生成`。每次任务使用工坊均需确认，源码可能发送给当前模型。只向可信用户开放此能力，同一服务的使用者共享工程和构建资源。关闭环境开关并重启即可撤销服务端入口，工程和密钥保留。网页只允许准备工坊的固定组件，不接受宿主目标路径。

在应用工坊按版本下载 Debug APK，展开「工程与发布」可下载 Gradle 源码 ZIP 或签名 Release APK。草稿可单独下载。下载凭据仅供发起操作的已登录会话使用，成品就绪后五分钟失效，一次只能准备一项，请保持页面打开。

连接本机 ReDroid 后，在成品的「更多操作」里可安装到当前实例、打开匹配版本，或勾选实例做「设备验收」。验收会覆盖安装同包名的 Debug APK，核对摘要并检查启动稳定性，可选保存首屏。网页不修改系统环境，也不提供宿主目录操作。

启用测试工坊后，「交给测试工坊」会在当前实例填入含包名、设备和构建编号的草稿。确认后发送才会调用模型。先核对安装版本，再续测或从旧版记录发起回归。启动通过不能代替功能测试。

首次发布选择「新建发布密钥」，以后同包名使用「复用发布密钥」。仅通过 HTTPS 或本机回环地址输入签名密码。管理员请分别备份服务数据目录下的 `developer/release-keys/<包名>.p12`、`developer/versions/` 和密码。私钥由服务器保管，不随 APK 或源码下载。遗失密码或密钥将影响后续升级。

低内存服务器优先使用单个 Gradle 工作线程，按可用内存限制堆大小。可用内存不足 1152 MiB 时拒绝新编译。该数值是启动检查，不能保证编译期间不会发生内存不足。
- Ctrl+C 或 SIGTERM 会结束服务并清理流、插件和子进程，不主动关闭已运行的模拟器。--stop-on-eof 用于自动化测试。

## 本机验证

有 Node.js 的 Linux 环境中，在仓库根目录运行以下命令。测试创建临时目录，检查登录、WebUI RPC、访问隔离及正常退出，不需要真实设备。

```sh
node tools/server-smoke.mjs src-tauri/target/release/qgenie-server
```

## ReDroid 实例

「占用监控」按实例采样。管理员执行 `sudo qgenie-redroid start 1` 时，脚本会核验容器标签并更新 `/etc/qgenie/redroid-1.id`。已运行的容器不会重启。升级管理脚本后，对每个已运行的槽位执行一次对应命令。替换容器后也需更新映射。

配置的 ReDroid 槽位使用 cgroup v2。CPU 按配额计算，首个样本显示「—」，内存读 memory.current，进度条按 memory.max 计算。缺少映射或统计权限时不使用整机数据。普通远程设备读取 Android 侧统计。磁盘取设备 /data，帧率来自对应的活动投屏。WebUI 无需访问 Docker 套接字。

仅在允许特权容器的专用主机上操作。脚本按 [ReDroid 官方部署方式](https://github.com/remote-android/redroid-doc) 使用特权容器，Android 应用可能影响宿主安全，请勿在其中安装不可信的软件。WebUI 服务使用独立普通用户，不加入 docker 组，不需要免密 sudo。默认由管理员通过服务器终端管理，可选启用下方的本机管理组件。

宿主需安装本地 Docker Engine、ADB、Node 及支持 binder_linux 的内核。脚本默认使用腾讯云镜像站的固定 Android 12 x86-64 镜像摘要。仅对受支持的主机使用。已预装相同摘要时无需重新下载。

```sh
sudo install -m 0755 qgenie-redroid /usr/local/sbin/qgenie-redroid
sudo qgenie-redroid start 1
sudo qgenie-redroid status 1
sudo qgenie-redroid stop 1
```

start 首次执行时自动拉取、创建和启动，也可用 pull 或 create 分步准备。支持编号 1 到 8，端口为 15554 加编号，仅发布到 IPv4 回环地址。每个实例单独使用 qgenie-redroid-编号-data 卷，停止不删除数据。Android 使用 720×1280、320 dpi、软件渲染，新建时限制 1.5 CPU、2 GiB 内存和额外 1 GiB Swap。已有容器可用 `sudo docker update --memory 2g --memory-swap 3g qgenie-redroid-1` 在线调整。Android 12 在小内存实例上可用 `sudo docker exec qgenie-redroid-1 device_config put activity_manager max_cached_processes 12` 限制缓存进程数量，恢复默认用 `device_config delete activity_manager max_cached_processes`。监控同时展示含缓存的总量、扣除文件缓存后的估算值和 Swap。内存压力提示结合工作集比例、Swap 使用率和最近 10 秒的完全阻塞时间占比。健康探测随当前页面刷新，状态变化记入 logs/cast.jsonl，设备无响应时暂停自动重连，不自动重启容器。小内存服务器建议先开一个。手动停止后不会随 Docker 重启自动打开。

## 常驻服务

1. 创建专用普通用户 qgenie，家目录 /var/lib/qgenie，权限 0700。将 runtime/helper.apk 复制到 /var/lib/qgenie/runtime/helper.apk 并确保服务用户可读，将二进制安装到 /opt/qgenie/qgenie-server，将 qgenie-server.service 安装到 /etc/systemd/system。若需要开机自动加载 Binder，将 binder_linux 写入 /etc/modules-load.d/qgenie-redroid.conf。
2. 在 /etc/qgenie/server.env 中设置 QGENIE_REDROID_SLOTS=1，多实例用逗号分隔。仅填写已分配给本服务的槽位。新槽位启动时自动添加本地 ADB 绑定，已有同地址的绑定保留原名。启动重试结束后可手动重新连接。取消自动连接时先从环境文件中移除相应编号，避免重启后重新绑定。
3. 运行 sudo systemctl daemon-reload 和 sudo systemctl enable --now qgenie-server。修改环境文件后运行 sudo systemctl restart qgenie-server。WebUI 内的「断开」只断开 ADB，未安装管理组件时，停止容器使用管理员命令。自动启动的桌面端和容器互不依赖。
4. 同一台机器上的其他进程也可能连接回环 ADB，请限制主机账户访问。通过 SSH 隧道使用 WebUI，避免在公网开放 8765、5037 和实例端口。

## 可选的 WebUI 实例管理

适用环境为 x86_64 Linux、systemd、Python 3.10+、Docker 和已加载的 binder_linux。仅在专用服务器上启用，所有持有 WebUI 登录令牌的人都能管理这些特权 Android 实例。要求 /opt/qgenie 及其父目录由 root 持有且普通用户不可写。先按上文为现有实例登记 ID。未运行的老实例请在计划启动时登记。

在 /etc/qgenie/server.env 中单独增加一行 QGENIE_REDROID_MANAGER=1，再从仓库根目录执行以下命令。管理器以 systemd socket 按需唤起，只接受本机 qgenie 用户。升级时同步更新三个 Python 文件。

```sh
sudo install -d -o root -g root -m 0755 /opt/qgenie/manager
sudo install -o root -g root -m 0644 redroid/manager.py redroid/images.py redroid/engine.py /opt/qgenie/manager/
sudo install -o root -g root -m 0644 redroid/qgenie-manager.socket redroid/qgenie-manager@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now qgenie-manager.socket
sudo systemctl restart qgenie-server
```

启用后以 /etc/qgenie/redroid-N.id 登记的实例为准。资源中心和新建面板共用同一份 Android 12 固定摘要镜像，腾讯源失败后尝试官方源。创建前选择设备型号和帧率，创建后可改 CPU 和内存。首次从 WebUI 启动时应用保存的初始化设置，旧容器不补跑初始化。停止与断开 ADB 分开。只有已停止的容器允许删除，数据卷与历史保留，旧卷占用的编号不会自动复用。管理员应单独备份并管理这些卷。关闭管理功能时执行 sudo systemctl disable --now qgenie-manager.socket，核对 QGENIE_REDROID_SLOTS 再重启服务。

## 从浏览器使用

在客户端终端运行 `ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:18765:127.0.0.1:8765 用户名@服务器`，保持终端打开，在 Chrome 或 Edge 打开 http://127.0.0.1:18765 。本地登录令牌见服务器数据目录的 data/config/webui.json，勿附在分享链接里。事件连接中断后按 1、2、4、8、16、30 秒退避，最长间隔 30 秒。会话失效时需重新登录。

在实例的更多菜单中选择「管理 ReDroid」，检查 ADB 端口和连接状态，按需连接或断开。仅已登记的槽位显示此入口。未启用管理组件时可复制终端命令。端口可达不代表 Android 已完成启动。

插件页面通过登录校验后，WebUI 将静态 img 标签引用的同插件本地 PNG、JPEG、WebP、GIF 随页面交付，每页最多 32 次引用、原图合计 4 MiB。沙箱不接收登录凭据。动态路径和 CSS 背景图建议直接使用内嵌资源。

## 运行与资源管理

- WebUI 首次加载按浏览器支持返回预压缩 HTML、CSS、JS，刷新时按内容摘要复核缓存。登录和业务接口不复用静态缓存。
- 启用最小化暂停时，切换浏览器标签会暂停该页的音视频订阅，返回时重新订阅。Agent 事件仍然接收。独立服务使用同端口推流。
- 同时最多 64 个 WebUI 连接，含 HTTP 和 WebSocket。登录会话与 Cookie 同为 30 天有效，最多保留 128 个会话，超出时先淘汰最早的。服务重启后需要重新登录。
- Node 优先使用 QGENIE_NODE、内置 runtime/node/node、服务进程 PATH 和系统标准目录。版本管理器安装的 Node 建议在服务环境中指定绝对路径。插件页统计 Node 主进程 RSS，可能含共享页，不含子进程。
- 设备代理自动同步只针对本地模拟器，ReDroid、远程 ADB 和真机不继承宿主代理。组件缓存使用进程间文件锁，传输和解压前检查可用空间。
