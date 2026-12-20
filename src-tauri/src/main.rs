#![cfg_attr(windows, windows_subsystem = "windows")]

mod access;
mod agent;
mod ctl;
mod external;
mod debug;
mod host;
mod install;
mod avd;
mod llm;
mod token_budget;
mod token_trace;
mod mcp;
mod mcp_server;
mod picker;
mod paths;
mod downloads;
mod plugin;
mod plugin_agent;
mod preinstall;
mod runner;
mod runtime;
mod skills;
mod store_plugin;
mod screen;
mod cast_log;
mod scrcpy;
mod store;
mod tool;
mod ui;
mod http;
mod websearch;
mod webui;
mod workshop;
mod providers;
mod ws_stream;

/// 同时向桌面 Tauri 窗口与所有已连接的 WebUI 浏览器广播事件。
pub(crate) fn emit_both<S: serde::Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    let _ = app.emit(event, payload.clone());
    webui::broadcast_event(event, &payload);
}

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

pub struct Preview {
    pub id: u64,
    pub latest: Option<screen::Frame>,
    pub stop: Arc<AtomicBool>,
}

/// control 通道的写命令。前端只负责「把事件塞进队列」，写 socket 交给常驻线程，
/// 这样输入不再和 IPC/解码抢同一把锁，也不会被轮询那一路的事务阻塞。
pub enum CtrlMsg {
    Touch { action: u8, x: i32, y: i32, w: u16, h: u16 },
    Scroll { x: i32, y: i32, w: u16, h: u16, v: i16 },
    Key { action: u8, code: u32, repeat: u32, meta: u32 },
    Text(String),
    Clipboard { seq: u64, text: String, paste: bool },
    UhidCreate { id: u16 },
    UhidInput { id: u16, report: [u8; 8] },
    UhidDestroy { id: u16 },
    DisplayPower { on: bool },
}

/// 单个实例的一条推流会话。
///
/// 之前这些都是 AppState 上的**全局单例**，直接导致三个 bug：
///   1. 启动第二个实例时覆盖第一个的 socket，第一个画面冻死
///   2. 停止任意实例都清掉全局状态 → 两个一起断
///   3. 队列/测量混在一起，前端分不清哪帧属于谁
/// 现在按 serial 分槽，互不干扰。
pub struct StreamSession {
    id: u64,
    owner: String,
    pub stop: Arc<AtomicBool>,
    pub stream: Option<TcpStream>,
    pub ctrl: Option<TcpStream>,
    pub ctrl_tx: Option<std::sync::mpsc::Sender<CtrlMsg>>,
    pub queue: VecDeque<scrcpy::ScPacket>,
    /// 音频包（和视频同格式，但走独立连接）。开了音频推送才有内容
    pub aqueue: VecDeque<scrcpy::ScPacket>,
    /// 音频 codec 名，实测是 "opus"
    pub acodec: String,
    /// UHID 虚拟键盘的设备 id；0 表示没创建
    pub uhid_id: u16,
    /// 设备剪贴板：序号 + 内容。序号每收到一次就 +1，用来判断"这次是不是新值"
    pub clip_seq: u64,
    pub clip_text: String,
    pub meta: Option<scrcpy::StreamMeta>,
    /// 读线程是否已判定这条流死了
    pub dead: bool,
}

impl StreamSession {
    fn accepts(&self, id: u64) -> bool {
        self.id == id && !self.dead && !self.stop.load(Ordering::Relaxed)
    }

    fn new(id: u64, owner: String, stop: Arc<AtomicBool>) -> Self {
        StreamSession {
            id,
            owner,
            stop,
            stream: None,
            ctrl: None,
            ctrl_tx: None,
            queue: VecDeque::new(),
            aqueue: VecDeque::new(),
            acodec: String::new(),
            uhid_id: 0,
            clip_seq: 0,
            clip_text: String::new(),
            meta: None,
            dead: false,
        }
    }
}

pub struct AppState {
    pub sdk: Mutex<Option<avd::SdkPaths>>,
    pub procs: Arc<Mutex<HashMap<String, Child>>>,
    pub preview: Mutex<HashMap<String, Preview>>,
    /// serial -> 该实例的推流会话（多实例关键结构）
    /// serial -> 推流会话。用 Arc 是为了让 Agent 后台线程能共享
    pub streams: Arc<Mutex<HashMap<String, StreamSession>>>,
    /// 占用监控：每个 serial 上一次的 (时刻, qemu 累计 CPU 秒)
    pub cpu_prev: Mutex<HashMap<String, (f64, f64)>>,
    /// 前端上报的推流帧率（整数），供占用监控与性能悬浮窗插件读取
    pub last_fps: Arc<std::sync::atomic::AtomicU32>,
    /// 无障碍控件树缓存（每 serial 一份最新快照）
    pub ui: Arc<ui::UiHub>,
    /// Agent 运行时会话，按 **AVD 名** 隔离（不是 serial）。
    ///
    /// 必须是 map：实测要求「不同实例对应不同会话」。早期是全局单例，
    /// 两个实例会互相覆盖目标、步骤和审批状态，切来切去完全错乱。
    ///
    /// 键用 AVD 名而不是 serial，因为 serial 只在实例运行时才有、而且换个端口就变；
    /// 用它做键会让「选择实例」这个动作查不到任何东西，历史只能靠猜。
    pub agent: Arc<Mutex<HashMap<String, Arc<runner::Runtime>>>>,
    /// 前端是否已报告启动成功（用于白屏兜底）
    pub frontend_ready: AtomicBool,
    /// 主窗口是否已完成初始化并正式现身（未现身前绝不把启动过渡坐标写进 window.json）
    pub main_revealed: AtomicBool,
    /// 上次退出时主窗口是否最大化（延迟到正式现身时再 maximize，避免启动阶段提前露窗）
    pub pending_maximize: AtomicBool,
    /// 每次 agent_run 递增。旧任务的审批 / 编号引用带不上这个代号就作废。
    pub agent_epoch: std::sync::atomic::AtomicU64,
    /// 窗口当前是否处于最小化态（用原生 is_minimized 追踪，绕开 WebView2 visibilityState 失灵）
    pub win_minimized: AtomicBool,
    /// 窗口当前是否处于最大化态（用于同步自绘顶栏最大化/还原图标）
    pub win_maximized: AtomicBool,
    /// 关闭主窗口时是否隐藏到系统托盘（落盘 tray.json，默认开启）
    pub close_to_tray: AtomicBool,
    stop_on_exit: Mutex<Vec<String>>,
}

impl AppState {
    /// 取（或创建）某个 AVD 的 Agent 会话。Arc 克隆零成本，
    /// 后台线程拿着它跑循环，不受主线程锁影响。
    ///
    /// 首次创建时从磁盘日志折叠出上一次的对话——这就是「重启后对话还在」的入口。
    /// 只在这个 AVD 第一次被访问时读一次盘，之后都在内存里，不拖慢轮询。
    pub fn agent_rt(&self, key: &str) -> Arc<runner::Runtime> {
        let mut map = self.agent.lock().unwrap();
        map.entry(key.to_string())
            .or_insert_with(|| {
                let rt = Arc::new(runner::Runtime::new());
                // 记住自己属于哪个实例：插件工具的回复靠它找回来
                rt.set_avd(key);
                let previous = store::load(key);
                *rt.workspace.lock().unwrap() = runner::extensions::restore(key,previous.as_ref());
                if let Some(prev) = previous {
                    let ctx = store::load_context(key)
                        .unwrap_or_else(|| runner::seed_history_from_turns(&prev.turns));
                    rt.restore_context(ctx);
                    rt.restore(prev);
                } else if let Some(ctx) = store::load_context(key) {
                    rt.restore_context(ctx);
                }
                rt
            })
            .clone()
    }
}

fn init_state() -> AppState {
    let streams = Arc::new(Mutex::new(HashMap::new()));
    AppState {
        sdk: Mutex::new(avd::find_sdk().ok()),
        procs: Arc::new(Mutex::new(HashMap::new())),
        preview: Mutex::new(HashMap::new()),
        streams: streams,
        cpu_prev: Mutex::new(HashMap::new()),
        last_fps: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ui: Arc::new(ui::UiHub::new()),
        agent: Arc::new(Mutex::new(HashMap::new())),
            frontend_ready: AtomicBool::new(false),
            main_revealed: AtomicBool::new(false),
            pending_maximize: AtomicBool::new(false),
            agent_epoch: std::sync::atomic::AtomicU64::new(
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default().as_millis() as u64 + 1,
            ),
            win_minimized: AtomicBool::new(false),
            win_maximized: AtomicBool::new(false),
            stop_on_exit: Mutex::new(Vec::new()),
            close_to_tray: AtomicBool::new(load_close_to_tray_from(&tray_cfg_path())),
        }
}

/// 画面流是否还活着。前端用它做兜底巡检——只看「有没有帧」会把静止画面误判成断流。
/// 多实例：必须带 serial，查的是那一槽的状态。
#[tauri::command]
fn stream_alive(state: State<'_, AppState>, serial: String, stream_id: u64) -> bool {
    let g = state.streams.lock().unwrap();
    match g.get(&serial) {
        Some(s) => s.accepts(stream_id) && s.stream.is_some(),
        None => false,
    }
}

/// 返回本地二进制推流 WebSocket 的端口和一次性鉴权 token（仅 127.0.0.1 可连）。
#[tauri::command]
fn stream_ws_info() -> serde_json::Value {
    let b = ws_stream::bus();
    serde_json::json!({
        "port": b.port(),
        "token": b.token(),
    })
}

/// 查询主窗口是否处于最小化或已收起到系统托盘（直接调原生窗口态，绕开 WebView2 visibilityState 失灵）。
#[tauri::command]
fn window_is_minimized(window: tauri::Window) -> bool {
    window.is_minimized().unwrap_or(false) || !window.is_visible().unwrap_or(true)
}

/// 同步原生窗口标题，格式：
///   `Qgenie / <实例名> · Android <api> · <abi> · <宽>×<高>`
/// 没有实例名时只显示 `Qgenie`。
///
/// async 的原因：要调 `avd::list_avds` 拿规格，那是 `emulator -list-avds` 子进程（~40ms）。
/// 同步版本会让每次点选实例都卡一下主线程。
#[tauri::command]
async fn set_title(app: AppHandle, state: State<'_, AppState>, name: String) -> Result<(), String> {
    let w = match app.get_webview_window("main") {
        Some(w) => w,
        None => return Ok(()),
    };
    let name = name.trim().to_string();
    if name.is_empty() {
        let _ = w.set_title("Qgenie");
        return Ok(());
    }

    // 从 AVD 列表里取这台机的规格（api / abi / 分辨率），拼成标题里那串技术信息
    let info = {
        let g = state.sdk.lock().unwrap();
        g.as_ref()
            .and_then(|sdk| avd::list_avds(sdk).ok())
            .and_then(|list| list.into_iter().find(|a| a.name == name))
    };

    let title = match info {
        Some(a) => format!(
            "Qgenie / {} · Android {} · {} · {}×{}",
            name, a.api, a.abi, a.width, a.height
        ),
        None => format!("Qgenie / {}", name),
    };
    let _ = w.set_title(&title);
    Ok(())
}

/// 前端上报当前推流帧率，供「占用监控」显示。
#[tauri::command]
fn report_fps(state: State<'_, AppState>, fps: u32) {
    state.last_fps.store(fps, Ordering::Relaxed);
}

/// 让系统标题栏跟着应用主题走。
///
/// 默认情况下 Win11 会用系统的「主题色」给标题栏上色——用户开了
/// 「在标题栏上显示主题色」时，标题栏会变成紫色，和应用自己的配色打架。
/// 这里用 DWM 直接指定标题栏/文字/边框颜色，把它钉死成和界面一致。
///
/// 把 #RGB / #RRGGBB 解析成 Windows COLORREF（0x00BBGGRR）。
/// 传非法值返回 None，回退到默认明暗标题栏色。
fn parse_hex_colorref(hex: &str) -> Option<u32> {
    let s = hex.trim().strip_prefix('#')?;
    let (r, g, b) = match s.len() {
        3 => {
            let b0 = u8::from_str_radix(&s[0..1], 16).ok()?;
            let b1 = u8::from_str_radix(&s[1..2], 16).ok()?;
            let b2 = u8::from_str_radix(&s[2..3], 16).ok()?;
            (b0 * 17, b1 * 17, b2 * 17)
        }
        6 => (
            u8::from_str_radix(&s[0..2], 16).ok()?,
            u8::from_str_radix(&s[2..4], 16).ok()?,
            u8::from_str_radix(&s[4..6], 16).ok()?,
        ),
        _ => return None,
    };
    Some(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
}

/// Win10 及更早版本没有这几个属性，调用会返回失败，忽略即可。
#[tauri::command]
fn window_theme(
    app: AppHandle,
    light: bool,
    bg: Option<String>,
    text: Option<String>,
    border: Option<String>,
) -> Vec<i32> {
    let mut ret = Vec::new();
    #[cfg(windows)]
    {
        #[link(name = "dwmapi")]
        extern "system" {
            fn DwmSetWindowAttribute(
                hwnd: isize,
                attr: u32,
                pv: *const core::ffi::c_void,
                cb: u32,
            ) -> i32;
        }
        #[link(name = "user32")]
        extern "system" {
            fn SetWindowPos(
                hwnd: isize,
                after: isize,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                flags: u32,
            ) -> i32;
        }
        let Some(w) = app.get_webview_window("main") else {
            return ret;
        };
        let Ok(h) = w.hwnd() else { return ret };
        let hwnd = h.0 as isize;

        // COLORREF 是 0x00BBGGRR，别按 RGB 顺序写；与 style.css 的 --bg / --text / --border 对齐，
        // 主题包覆盖了基础色时优先跟主题包走，避免无边框窗口 1px 外框与正文割裂。
        let (def_cap, def_txt, def_brd) = if light {
            (0x00EC_E7E6u32, 0x0024_201Fu32, 0x00DC_D3CFu32)
        } else {
            (0x000E_0C0Cu32, 0x00EF_EDEDu32, 0x002B_2626u32)
        };
        let cap = bg.as_deref().and_then(parse_hex_colorref).unwrap_or(def_cap);
        let txt = text.as_deref().and_then(parse_hex_colorref).unwrap_or(def_txt);
        let brd = border.as_deref().and_then(parse_hex_colorref).unwrap_or(def_brd);
        let dark: i32 = if light { 0 } else { 1 };
        let round: u32 = 2; // DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND
        unsafe {
            // 20 = DWMWA_USE_IMMERSIVE_DARK_MODE（影响阴影/系统控件色调）
            ret.push(DwmSetWindowAttribute(
                hwnd,
                20,
                &dark as *const i32 as *const _,
                4,
            ));
            // 33 = DWMWA_WINDOW_CORNER_PREFERENCE（Windows 11 原生圆角；Win10 忽略无副作用）
            let _ = DwmSetWindowAttribute(
                hwnd,
                33,
                &round as *const u32 as *const _,
                4,
            );
            ret.push(DwmSetWindowAttribute(
                hwnd,
                35,
                &cap as *const u32 as *const _,
                4,
            ));
            ret.push(DwmSetWindowAttribute(
                hwnd,
                36,
                &txt as *const u32 as *const _,
                4,
            ));
            ret.push(DwmSetWindowAttribute(
                hwnd,
                34,
                &brd as *const u32 as *const _,
                4,
            ));
            // 改完属性 DWM 不一定立刻重画非客户区，强制刷一次边框
            SetWindowPos(hwnd, 0, 0, 0, 0, 0, 0x0020 | 0x0001 | 0x0002 | 0x0004 | 0x0010);
        }
    }
    #[cfg(not(windows))]
    let _ = (app, light, bg, text, border);
    ret
}

/// Windows 11 无边框自绘顶栏原生质感增强：强制启用系统原生圆角（DWMWCP_ROUND），
/// 搭配 tauri.conf.json 的 `decorations: false + shadow: true + resizable: true` 保留原生阴影与贴边分屏。
#[cfg(windows)]
fn setup_frameless_win(w: &tauri::WebviewWindow) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attr: u32,
            pv: *const core::ffi::c_void,
            cb: u32,
        ) -> i32;
    }
    if let Ok(h) = w.hwnd() {
        let round: u32 = 2; // DWMWCP_ROUND
        let dark: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(h.0 as isize, 20, &dark as *const i32 as *const _, 4);
            let _ = DwmSetWindowAttribute(h.0 as isize, 33, &round as *const u32 as *const _, 4);
        }
    }
}

/// 自绘顶栏窗口控制：最小化 / 最大化切换 / 关闭 / 原生拖动 / 查询最大化态。
/// 走统一 Rust 命令，避免双击重复触发且关闭仍完整经过 CloseRequested 退出确认。
#[tauri::command]
fn win_action(app: AppHandle, action: String) -> Result<bool, String> {
    let w = app
        .get_webview_window("main")
        .ok_or_else(|| "主窗口不可用".to_string())?;
    match action.as_str() {
        "minimize" => {
            w.minimize().map_err(|e| e.to_string())?;
            Ok(false)
        }
        "toggle_maximize" => {
            let max = w.is_maximized().unwrap_or(false);
            if max {
                w.unmaximize().map_err(|e| e.to_string())?;
                Ok(false)
            } else {
                w.maximize().map_err(|e| e.to_string())?;
                Ok(true)
            }
        }
        "close" => {
            w.close().map_err(|e| e.to_string())?;
            Ok(true)
        }
        "start_drag" => {
            w.start_dragging().map_err(|e| e.to_string())?;
            Ok(true)
        }
        "is_maximized" => Ok(w.is_maximized().unwrap_or(false)),
        other => Err(format!("未知窗口动作: {other}")),
    }
}

/// 调试用：在 WebView 里执行一段 JS。
/// 只用于自动化验证（点按钮很难命中动态定位的元素），不含任何业务逻辑。
///
/// **只在 debug 构建可用**：这是任意 JS 执行，等同于把整个前端交出去。
/// release 里留着它没有任何收益，只有风险。
#[tauri::command]
fn dbg_eval(app: AppHandle, js: String) -> Result<(), String> {
    if !cfg!(debug_assertions) {
        return Err("dbg_eval 只在调试构建可用".into());
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.eval(&js);
    }
    Ok(())
}

/// 只有设了 QGENIE_DEBUG_PORT 才开一个本地端口接收 JS 片段并转发给 WebView。
/// 用于自动化测试：`curl -d "showCfg()" 127.0.0.1:PORT`。不设环境变量就完全不存在。
///
/// **只在 debug 构建可用**，和 dbg_eval 同理：这个端口收到什么就执行什么，
/// 等于把前端交给本机任意进程。release 里留着的唯一后果是被人拿去注入。
fn spawn_debug_bridge(app: AppHandle) {
    if !cfg!(debug_assertions) {
        return;
    }
    let port = match std::env::var("QGENIE_DEBUG_PORT").ok().and_then(|v| v.parse::<u16>().ok()) {
        Some(p) => p,
        None => return,
    };
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let listener = match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[boot] debug bridge bind failed: {e}");
                return;
            }
        };
        eprintln!("[boot] debug bridge on {port}");
        for stream in listener.incoming() {
            let s = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut reader = BufReader::new(match s.try_clone() {
                Ok(c) => c,
                Err(_) => continue,
            });
            // 逐行读头，直到空行
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let l = line.to_ascii_lowercase();
                if let Some(v) = l.strip_prefix("content-length:") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            // 按 Content-Length 精确读体（一次 read 可能读不全）
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                use std::io::Read;
                let mut off = 0;
                while off < content_len {
                    match reader.read(&mut body[off..]) {
                        Ok(0) => break,
                        Ok(n) => off += n,
                        Err(_) => break,
                    }
                }
                body.truncate(off);
            }
            let js = String::from_utf8_lossy(&body).to_string();
            if !js.is_empty() {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.eval(&js);
                }
            }
            let mut out = s;
            let _ = out.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            );
            let _ = out.flush();
        }
    });
}

/// 彻底清理某个实例名对应的 Agent 运行时内存、会话历史与设备人格配置。
///
/// 顺序必须先发取消信号、清空 `rt.avd`（防止后台尾步把 context.json 写回盘）
/// 并释放 `SessionLog` 文件句柄（Windows 下句柄未关会导致目录删除失败），
/// 最后再删除磁盘目录。
fn purge_instance_agent_data(state: &AppState, name: &str) {
    let removed = {
        let mut map = state.agent.lock().unwrap();
        map.remove(name)
    };
    if let Some(rt) = removed {
        if let Some(flag) = rt.cancel.lock().unwrap().take() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Ok(mut avd_g) = rt.avd.lock() {
            avd_g.clear();
        }
        *rt.log.lock().unwrap() = None;
        if let Ok(mut s) = rt.session.lock() {
            *s = runner::Session::default();
        }
        rt.clear_context();
        *rt.approval_result.lock().unwrap() = None;
    }
    store::purge(name);
    agent::purge_instance_notes(name);
}

/// 新建实例。
/// 走手写 AVD 配置（本机 Java 11，`avdmanager` 要 17+），细节见 avd::create_avd。
#[tauri::command]
async fn create_avd(state: State<'_, AppState>, spec: avd::NewAvdSpec) -> Result<String, String> {
    let sdk = state.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    let name = {
        let _guard=downloads::android::AVD.lock().unwrap();
        avd::create_avd(&sdk, &spec)?
    };
    // 兜底清掉旧版本遗留的同名会话/笔记，保证新建实例从空白历史开始
    purge_instance_agent_data(&state, &name);
    Ok(name)
}

/// 改配置（分辨率 / 内存 / 磁盘 / CPU / GPU）。名称与系统镜像不可改。
#[tauri::command]
async fn update_avd(state: State<'_, AppState>, spec: avd::NewAvdSpec) -> Result<(), String> {
    let _operation = avd::snapshots::Guard::take(&spec.name)?;
    let g = state.sdk.lock().unwrap();
    let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
    avd::update_avd(sdk, &spec)
}

/// 删除本地实例或解绑远程实例（同时清空其 Agent 会话历史与内存状态）。
#[tauri::command]
async fn delete_avd(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let _operation = avd::snapshots::Guard::take(&name)?;
    if let Some(rem) = avd::find_remote(&name) {
        stop_session(&state, &rem.addr);
        avd::unbind_remote(&name)?;
        purge_instance_agent_data(&state, &name);
        if let Some(adb) = state.sdk.lock().unwrap().as_ref().map(|s| s.adb.clone()) {
            let addr = rem.addr;
            std::thread::spawn(move || avd::disconnect_remote(&adb, &addr));
        }
        return Ok(());
    }
    {
        let g = state.sdk.lock().unwrap();
        let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
        avd::delete_avd(sdk, &name)?;
    }
    purge_instance_agent_data(&state, &name);
    Ok(())
}

/// 绑定或编辑远程 ADB 实例（`old_name` 非空表示编辑已有远程实例）。
#[tauri::command]
async fn remote_bind(
    state: State<'_, AppState>,
    name: String,
    addr: String,
    old_name: Option<String>,
) -> Result<avd::AvdInfo, String> {
    let is_new = old_name.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
    let info = {
        let sdk = state.sdk.lock().unwrap().clone();
        avd::bind_remote(sdk.as_ref(), &name, &addr, old_name.as_deref(), None)?
    };
    if is_new {
        purge_instance_agent_data(&state, &info.name);
    }
    Ok(info)
}

/// 解绑远程 ADB 实例（不会删除远程设备上的数据，但会清空本机该实例的会话历史）。
#[tauri::command]
async fn remote_unbind(state: State<'_, AppState>, name: String) -> Result<(), String> {
    if let Some(rem) = avd::unbind_remote(&name)? {
        stop_session(&state, &rem.addr);
        if let Some(adb) = state.sdk.lock().unwrap().as_ref().map(|s| s.adb.clone()) {
            std::thread::spawn(move || avd::disconnect_remote(&adb, &rem.addr));
        }
    }
    purge_instance_agent_data(&state, &name);
    Ok(())
}

/// 测试远程 ADB 连通性并探测机型、系统版本与分辨率（放后台线程，不阻塞界面）。
#[tauri::command]
async fn remote_test(
    state: State<'_, AppState>,
    addr: String,
) -> Result<avd::RemoteProbe, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().ok_or("未找到 Android SDK（需要 adb.exe）")?.adb.clone()
    };
    std::thread::spawn(move || avd::probe_remote_device(&adb, &addr))
        .join()
        .map_err(|_| "远程 ADB 测试线程异常".to_string())?
}

/// 连接已绑定的远程 ADB 实例（执行 `adb connect` 并回填真实分辨率/机型）。
#[tauri::command]
async fn remote_connect(
    state: State<'_, AppState>,
    name: String,
) -> Result<avd::AvdInfo, String> {
    let rem = avd::find_remote(&name).ok_or_else(|| format!("未找到远程实例「{name}」"))?;
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().ok_or("未找到 Android SDK（需要 adb.exe）")?.adb.clone()
    };
    let addr = rem.addr.clone();
    let probe = std::thread::spawn(move || avd::probe_remote_device(&adb, &addr))
        .join()
        .map_err(|_| "连接远程设备线程异常".to_string())??;
    Ok(avd::update_remote_probe(&name, &probe).unwrap_or_else(|| rem.to_avd_info()))
}

/// 断开远程 ADB 实例（停推流 + `adb disconnect`，绝不关远程设备本身）。
#[tauri::command]
async fn remote_disconnect(
    state: State<'_, AppState>,
    name: String,
    serial: Option<String>,
) -> Result<(), String> {
    let target = serial
        .filter(|s| !s.trim().is_empty())
        .or_else(|| avd::find_remote(&name).map(|r| r.addr));
    if let Some(s) = target.as_deref() {
        stop_session(&state, s);
    }
    let adb = state.sdk.lock().unwrap().as_ref().map(|x| x.adb.clone());
    std::thread::spawn(move || {
        if let (Some(adb), Some(s)) = (adb, target) {
            avd::disconnect_remote(&adb, &s);
        }
    });
    Ok(())
}

/// Android 11+ 无线调试配对：`adb pair <host:port> <code>`。
#[tauri::command]
async fn adb_pair(
    state: State<'_, AppState>,
    addr: String,
    code: String,
) -> Result<String, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().ok_or("未找到 Android SDK（需要 adb.exe）")?.adb.clone()
    };
    std::thread::spawn(move || avd::adb_pair(&adb, &addr, &code))
        .join()
        .map_err(|_| "无线调试配对线程异常".to_string())?
}

/// 将 USB 连接的真机一键切换为无线 ADB（`adb tcpip <port>` + `adb connect <ip>:<port>`）。
#[tauri::command]
async fn adb_tcpip(
    state: State<'_, AppState>,
    serial: String,
    port: Option<u16>,
) -> Result<String, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().ok_or("未找到 Android SDK（需要 adb.exe）")?.adb.clone()
    };
    let p = port.unwrap_or(5555);
    std::thread::spawn(move || avd::adb_enable_tcpip(&adb, &serial, p))
        .join()
        .map_err(|_| "切换无线 ADB 线程异常".to_string())?
}

/// 切换真机物理屏幕开关（投屏期间熄屏省电/防烧屏，投屏与触控不受影响）。
/// 绑定当前投屏，过期请求不回退到其他连接。
#[tauri::command]
async fn device_screen_power(
    state: State<'_, AppState>,
    serial: String,
    stream_id: u64,
    on: bool,
) -> Result<(), String> {
    let (owner, tx) = {
        let g = state.streams.lock().unwrap();
        let s = g.get(&serial).filter(|s| s.accepts(stream_id)).ok_or("投屏已切换")?;
        (s.owner.clone(), s.ctrl_tx.clone())
    };
    if !scrcpy::is_readonly() {
        if let Some(tx) = tx {
            return tx.send(CtrlMsg::DisplayPower { on }).map_err(|_| "投屏已结束".into());
        }
    }
    let adb = checked_device(&state, &owner, &serial)?.adb;
    let key = if on { "KEYCODE_WAKEUP" } else { "KEYCODE_SLEEP" };
    std::thread::spawn(move || {
        let mut cmd = crate::host::background(&adb);
        cmd.args(["-s", &serial, "shell", "input", "keyevent", key]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let out = cmd.output().map_err(|e| format!("切换屏幕状态失败: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    })
    .join()
    .map_err(|_| "切换屏幕状态线程异常".to_string())?
}

/// 实例占用快照，供「占用监控」窗口采样。
#[derive(serde::Serialize, Clone)]
pub struct Usage {
    pub cpu_pct: f64,
    pub mem_gb: f64,
    pub disk_gb: f64,
    pub disk_total_gb: f64,
    pub fps: f64,
}

/// 采集占用。
///   CPU / 内存：宿主上真实的 qemu 进程（走 Win32 API，不 fork 子进程）
///   磁盘：设备端 /data 的 df
///   帧率：前端上报的推流帧率
///
/// 注意：**绝不能在这里 fork PowerShell 去查进程**。原来那版每秒起两个 powershell.exe
/// （每个 ~150ms），实测让窗口直接变成"未响应"。现在改成直接调 Win32
/// （CreateToolhelp32Snapshot + OpenProcess + GetProcessTimes），单次 <1ms。
#[tauri::command]
async fn usage(state: State<'_, AppState>, serial: Option<String>) -> Result<Usage, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
        sdk.adb.clone()
    };

    // --- 磁盘：设备端 /data 使用量（37ms，走 adb，可接受）---
    let (mut used, mut total) = (0.0f64, 0.0f64);
    if let Some(s) = serial.as_deref() {
        if let Ok(o) = crate::host::background(&adb)
            .args(["-s", s, "shell", "df -k /data"])
            .output()
        {
            let txt = String::from_utf8_lossy(&o.stdout);
            for line in txt.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 3 {
                    if let (Ok(t), Ok(u)) = (cols[1].parse::<f64>(), cols[2].parse::<f64>()) {
                        total = t / 1024.0 / 1024.0;
                        used = u / 1024.0 / 1024.0;
                        break;
                    }
                }
            }
        }
    }

    // --- CPU / 内存：直接查宿主 qemu 进程 ---
    // 先把这个 serial 映射回本进程启动的 emulator.exe，只统计它的子进程。
    // 映射不到（实例不是本应用启的）时退回汇总，至少数字还能量级正确。
    let mut parent_pid: Option<u32> = None;
    if let Some(s) = serial.as_deref() {
        let avd_name = {
            let g = state.sdk.lock().unwrap();
            g.as_ref().map(|sdk| avd::avd_of_serial(sdk, s))
        };
        if let Some(n) = avd_name.filter(|n| !n.is_empty()) {
            if let Ok(mut procs) = state.procs.lock() {
                if let Some(c) = procs.get_mut(&n) {
                    parent_pid = Some(c.id());
                }
            }
        }
    }
    let (cpu_secs, mem_bytes) = qemu_usage(parent_pid);
    let mem = mem_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let now = now_secs();

    let mut cpu = 0.0f64;
    {
        let key = serial.clone().unwrap_or_default();
        let mut prev = state.cpu_prev.lock().unwrap();
        if let Some((t0, c0)) = prev.get(&key).copied() {
            let dt = now - t0;
            if dt > 0.05 {
                cpu = ((cpu_secs - c0) / dt / cores * 100.0).clamp(0.0, 100.0);
            }
        }
        prev.insert(key, (now, cpu_secs));
    }

    let _ = &state;

    Ok(Usage {
        cpu_pct: (cpu * 10.0).round() / 10.0,
        mem_gb: (mem * 100.0).round() / 100.0,
        disk_gb: (used * 10.0).round() / 10.0,
        disk_total_gb: (total * 10.0).round() / 10.0,
        fps: state.last_fps.load(Ordering::Relaxed) as f64,
    })
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 返回 (qemu 累计 CPU 秒, qemu 常驻内存字节)。走 Win32，不 fork。
///
/// `parent` 指定时只统计「这个 emulator.exe 拉起来的 qemu」。
/// 以前这里无条件汇总**所有** qemu 进程：两个实例同时跑时，各自面板显示的
/// 都是两台的合计，数字看着正常（都在动）但语义是错的，用户按这个判断
/// 「哪台占用高」会直接判反。
#[cfg(windows)]
fn qemu_usage(parent: Option<u32>) -> (f64, u64) {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    let mut cpu_total = 0.0f64;
    let mut mem_total = 0u64;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return (0.0, 0);
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut pe) != 0;
        while ok {
            let name = String::from_utf16_lossy(
                &pe.szExeFile[..pe.szExeFile.iter().position(|c| *c == 0).unwrap_or(pe.szExeFile.len())],
            );
            if name.starts_with("qemu-system") {
                // 只认这台实例的子进程；给了 parent 就不统计别人的
                if let Some(p) = parent {
                    if pe.th32ParentProcessID != p {
                        ok = Process32NextW(snap, &mut pe) != 0;
                        continue;
                    }
                }
                let h = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
                    0,
                    pe.th32ProcessID,
                );
                if !h.is_null() {
                    let mut c = std::mem::zeroed();
                    let mut e = std::mem::zeroed();
                    let mut k = std::mem::zeroed();
                    let mut u = std::mem::zeroed();
                    if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0 {
                        let to_f = |ft: windows_sys::Win32::Foundation::FILETIME| -> f64 {
                            (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64) as f64
                                / 1e7
                        };
                        cpu_total += to_f(k) + to_f(u);
                        // 记住内存：用 GetProcessMemoryInfo 更准，这里用 WorkingSet 的近似
                        let mut pmc: windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS =
                            std::mem::zeroed();
                        pmc.cb = size_of::<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS>() as u32;
                        if windows_sys::Win32::System::ProcessStatus::GetProcessMemoryInfo(
                            h,
                            &mut pmc,
                            pmc.cb,
                        ) != 0
                        {
                            mem_total += pmc.WorkingSetSize as u64;
                        }
                    }
                    CloseHandle(h);
                }
            }
            ok = Process32NextW(snap, &mut pe) != 0;
        }
        CloseHandle(snap);
    }
    (cpu_total, mem_total)
}

#[cfg(not(windows))]
fn qemu_usage(_parent: Option<u32>) -> (f64, u64) {
    (0.0, 0)
}

#[tauri::command]
fn env_info(state: State<'_, AppState>) -> serde_json::Value {
    // 设置面板的「设备与连接 / 数据与存储 / 关于」要用这几个路径和版本号，
    // 都在这里一并给出，省得前端各拼各的（拼错了用户按路径找不到东西）
    let data_dir = paths::data();
    let work_dir = crate::host::work_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    let g = state.sdk.lock().unwrap();
    match g.as_ref() {
        Some(s) => serde_json::json!({
            "ok": true,
            "root": s.root,
            "emulator": s.emulator,
            "adb": s.adb,
            "avdHome": s.avd_home,
            "images": paths::images(),
            "dataDir": data_dir,
            "workDir": work_dir,
            "version": env!("CARGO_PKG_VERSION"),
            "perf": std::env::var_os("QGENIE_PERF").is_some(),
            "probe": std::env::var_os("QGENIE_PROBE").is_some(),
        }),
        None => serde_json::json!({
            "ok": false,
            "root": paths::sdk(), "avdHome": paths::instances(), "images": paths::images(),
            "dataDir": data_dir,
            "workDir": work_dir,
            "version": env!("CARGO_PKG_VERSION"),
        }),
    }
}

/// 环境探测：SDK 路径、镜像数量、CPU、内存、加速器、GPU。
/// 供「新建/改配置」面板顶部显示——能探测到的不让用户回答。
#[tauri::command]
async fn probe_env(state: State<'_, AppState>) -> Result<avd::Probe, String> {
    let sdk = state.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    Ok(avd::probe(&sdk))
}

/// 仅桌面端可调用原生选择器，不接受 WebUI 提交的宿主路径。
#[tauri::command]
async fn import_avd_image(window: tauri::WebviewWindow, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let sdk = state.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    let Some(dir) = picker::choose(window, true, "选择 Android Emulator 镜像目录").await? else {
        return Ok(None);
    };
    avd::images::register(&sdk, std::path::Path::new(&dir)).map(Some)
}

/// 画面下方的功能条要用的设备操作：
///   key    —— 返回/主屏/多任务等，走 `input keyevent`
///   rotate —— 横竖屏切换
///   volume —— 音量上下
///   shot   —— 截图存到本地并返回路径
#[tauri::command]
async fn device_action(
    state: State<'_, AppState>,
    serial: String,
    avd: String,
    action: String,
    arg: Option<String>,
) -> Result<String, String> {
    let adb = checked_device(&state, &avd, &serial)?.adb;
    external::takeover(&serial);
    crate::plugin_agent::ARBITER.record_user_input(&serial);
    let run = |args: Vec<String>| -> Result<String, String> {
        let out = crate::host::background(&adb)
            .args(&args)
            .output()
            .map_err(|e| format!("adb 调用失败: {e}"))?;
        let mut s = String::from_utf8_lossy(&out.stdout).to_string();
        s.push_str(&String::from_utf8_lossy(&out.stderr));
        if !out.status.success() {
            return Err(s.trim().to_string());
        }
        Ok(s.trim().to_string())
    };

    match action.as_str() {
        // 返回 / 主屏 / 多任务 / 电源 / 通知栏
        "key" => {
            let code = arg.unwrap_or_else(|| "KEYCODE_BACK".into());
            run(vec!["-s".into(), serial.clone(), "shell".into(), "input".into(),
                     "keyevent".into(), code])?;
            Ok(String::new())
        }
        /* 横竖屏切换：交换 wm size 的宽高。
           为什么不用 user_rotation：实测在 headless 模拟器上它被冻住了——
           设置里 user_rotation 已经变成 1/2/3、WindowManager 也认了 USER_ROTATION_LOCKED，
           但 mRotation 恒为 ROTATION_0，画面一点不动（Android 16 + -no-window 实测）。
           而 `wm size` 交换宽高会真的重建显示尺寸：Configuration 变成 land、编码流也跟着换分辨率。 */
        "rotate" => {
            let cur = run(vec!["-s".into(), serial.clone(), "shell".into(), "wm".into(),
                               "size".into()])?;
            let mut physical = (1080u32, 2400u32);
            let mut override_size: Option<(u32, u32)> = None;
            for line in cur.lines() {
                let line = line.trim();
                if let Some(v) = line.strip_prefix("Physical size:") {
                    if let Some((w, h)) = parse_size(v) {
                        physical = (w, h);
                    }
                } else if let Some(v) = line.strip_prefix("Override size:") {
                    override_size = parse_size(v);
                }
            }
            // 已经是横的（宽>高）就转回竖屏，否则转横屏
            /* 当前**生效**的尺寸 = override 优先，没有 override 就是物理尺寸。
               早先写成 physical.0 < physical.1 当兜底，等于把竖屏判成横屏，按下去只会原地不动。 */
            let (cur_w, cur_h) = override_size.unwrap_or(physical);
            let landscape_now = cur_w > cur_h;
            let (w, h) = if landscape_now {
                (physical.0.min(physical.1), physical.0.max(physical.1))
            } else {
                (physical.0.max(physical.1), physical.0.min(physical.1))
            };
            run(vec![
                "-s".into(),
                serial.clone(),
                "shell".into(),
                "wm".into(),
                "size".into(),
                format!("{w}x{h}"),
            ])?;
            Ok(if landscape_now { "0".to_string() } else { "1".to_string() })
        }
        // 音量：up / down / mute
        "volume" => {
            let code = match arg.as_deref() {
                Some("down") => "KEYCODE_VOLUME_DOWN",
                Some("mute") => "KEYCODE_VOLUME_MUTE",
                _ => "KEYCODE_VOLUME_UP",
            };
            run(vec!["-s".into(), serial.clone(), "shell".into(), "input".into(),
                     "keyevent".into(), code.into()])?;
            Ok(String::new())
        }
        // 截图：落盘到 %TEMP%\qgenie\shots\，返回路径
        "shot" => {
            let dir = crate::paths::cache().join("shots");
            std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败: {e}"))?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let path = dir.join(format!("{}-{}.png", serial, stamp));
            let out = crate::host::background(&adb)
                .args(["-s", &serial, "exec-out", "screencap", "-p"])
                .output()
                .map_err(|e| format!("截图失败: {e}"))?;
            if !out.status.success() || out.stdout.is_empty() {
                return Err("截图失败：设备没有返回图像".into());
            }
            std::fs::write(&path, &out.stdout).map_err(|e| format!("写文件失败: {e}"))?;
            Ok(path.to_string_lossy().to_string())
        }
        other => Err(format!("不支持的操作: {other}")),
    }
}

/* ================= Agent 配置 =================
   模型列表、当前模型、权限档位存在 data/config/agent.json。
   API Key 只留在后端：前端拿到的是 has_key 布尔值，不是明文。
*/

/// 读配置（密钥已脱敏）。
#[tauri::command]
async fn agent_config_get() -> Result<agent::AgentConfigView, String> {
    Ok(agent::load().view())
}

/// 保存配置。`value` 是一个 JSON 值，按 key 决定怎么落盘。
///   permission  -> 字符串 view/workspace/full
///   model_id    -> 字符串
///   models      -> 数组（整体替换模型列表）
///   add_model   -> 对象（追加一个模型，含 api_key）
///   remove_model-> 字符串（模型 id）
#[tauri::command]
async fn agent_config_set(key: String, value: serde_json::Value) -> Result<(), String> {
    static EDIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _edit=EDIT.lock().map_err(|_|"配置暂不可写")?;
    let mut cfg = agent::load();
    match key.as_str() {
        "permission" => {
            // 落盘的值必须是四档之一，写错就退回默认档，别把非法值留在配置里
            let p = value.as_str().unwrap_or("");
            cfg.permission = if matches!(p, "view" | "workspace" | "full" | "auto") {
                p.to_string()
            } else {
                "workspace".to_string()
            };
        }
        "mode" => {
            let m = value.as_str().unwrap_or("");
            cfg.mode = if m == "debug" {
                "debug".to_string()
            } else {
                "general".to_string()
            };
        }
        "dev_mode" => {
            let on = value.as_bool().unwrap_or(false);
            cfg.dev_mode = on;
            if !on { crate::plugin_agent::ARBITER.clear_debug(None); }
            // 关闭开发者模式时自动把 Agent 工作模式切回 general，避免普通模式残留专业排障报告风格
            if !on && cfg.mode == "debug" {
                cfg.mode = "general".to_string();
            }
        }
        "plugin_model" => {
            let id=value["plugin"].as_str().ok_or("缺少插件标识")?;
            let model=value["model"].as_str().ok_or("缺少模型标识")?;
            if !plugin::declares_agent(id){return Err("插件未声明 Agent 能力".into());}
            if model.is_empty(){
                cfg.plugin_models.remove(id);
            } else if cfg.models.iter().any(|m|m.id==model){
                cfg.plugin_models.insert(id.into(),model.into());
            } else {return Err("所选模型已移除".into());}
        }
        "model_id" => {
            cfg.model_id = value.as_str().unwrap_or("").to_string();
        }
        "step_timeout" => {
            let secs = value.as_u64().unwrap_or_else(agent::default_step_timeout).clamp(5, 300);
            cfg.step_timeout = secs;
        }
        "tree_fresh" => {
            cfg.tree_fresh = value.as_bool().unwrap_or(true);
        }
        "remove_model" => {
            let id = value.as_str().unwrap_or("");
            cfg.models.retain(|m| m.id != id);
            if cfg.model_id == id {
                cfg.model_id = String::new();
            }
        }
        "add_model" => {
            let mut m: agent::ModelCfg = serde_json::from_value(value)
                .map_err(|e| format!("模型配置格式不对: {e}"))?;
            if m.id.trim().is_empty() {
                return Err("模型 id 不能为空".into());
            }
            m.protocol = llm::normalize_protocol(&m.protocol, &m.base_url);
            m.reasoning_effort = llm::normalize_reasoning_effort(&m.reasoning_effort);
            if m.compact_percent != 0 { m.compact_percent = m.compact_percent.clamp(50, 95); }
            if m.max_output > 0 { m.max_output = m.max_output.clamp(128, 2_000_000); }
            if m.ctx_budget > 0 {
                m.ctx_budget = m.ctx_budget.clamp(4_000, 2_000_000);
            }
            // 同 id 视为编辑更新：未重填 Key 时保留原 Key，未改地址/模型且未重测时保留原探测窗口；
            // 同提供商新增第二个模型时若留空 Key，也自动复用该提供商已存密钥。
            if let Some(old) = cfg.models.iter().find(|x| x.id == m.id) {
                if m.api_key.trim().is_empty() && !old.api_key.is_empty() {
                    m.api_key = old.api_key.clone();
                }
                if m.detected_context.is_none()
                    && m.protocol == old.protocol
                    && m.base_url.trim() == old.base_url.trim()
                    && m.model.trim() == old.model.trim()
                {
                    m.detected_context = old.detected_context;
                }
            }
            if m.api_key.trim().is_empty() && !m.provider.trim().is_empty() {
                if let Some(same_prov) = cfg
                    .models
                    .iter()
                    .find(|x| x.provider == m.provider && !x.api_key.is_empty())
                {
                    m.api_key = same_prov.api_key.clone();
                }
            }
            if let Some(slot) = cfg.models.iter_mut().find(|x| x.id == m.id) {
                *slot = m.clone();
            } else {
                cfg.models.push(m.clone());
            }
            if cfg.model_id.is_empty() {
                cfg.model_id = m.id;
            }
        }
        "save_custom_provider" => {
            let mut p: agent::CustomProviderCfg = serde_json::from_value(value)
                .map_err(|e| format!("自定义提供商配置格式不对: {e}"))?;
            p.id = p.id.trim().to_ascii_lowercase();
            if p.id.is_empty()
                || !p.id.chars().next().map(|c| c.is_ascii_lowercase()).unwrap_or(false)
                || !p
                    .id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            {
                return Err("Provider ID 须以小写字母开头，仅含小写字母、数字、- 或 _".into());
            }
            p.base_url = p.base_url.trim().trim_end_matches('/').to_string();
            if p.base_url.is_empty() {
                return Err("API 地址不能为空".into());
            }
            if p.name.trim().is_empty() {
                p.name = p.id.clone();
            } else {
                p.name = p.name.trim().to_string();
            }
            p.protocol = llm::normalize_protocol(&p.protocol, &p.base_url);
            p.reasoning_effort = llm::normalize_reasoning_effort(&p.reasoning_effort);
            if p.ctx_budget > 0 {
                p.ctx_budget = p.ctx_budget.clamp(4_000, 2_000_000);
            }
            if let Some(old) = cfg.custom_providers.iter().find(|x| x.id == p.id) {
                if p.api_key.trim().is_empty() && !old.api_key.is_empty() {
                    p.api_key = old.api_key.clone();
                }
            }
            // 去重清理目录模型
            let mut seen = std::collections::HashSet::new();
            let mut clean_models = Vec::new();
            for mut cm in p.models.drain(..) {
                cm.id = cm.id.trim().to_string();
                let ctx = cm.ctx_budget.unwrap_or(p.ctx_budget);
                cm.ctx_budget = Some(if ctx == 0 { 0 } else { ctx.clamp(4_000, 2_000_000) });
                cm.reasoning_effort = Some(llm::normalize_reasoning_effort(cm.reasoning_effort.as_deref().unwrap_or(&p.reasoning_effort)));
                if cm.compact_percent != 0 { cm.compact_percent = cm.compact_percent.clamp(50, 95); }
                if cm.max_output > 0 { cm.max_output = cm.max_output.clamp(128, 2_000_000); }
                if !cm.id.is_empty() && seen.insert(cm.id.clone()) {
                    clean_models.push(cm);
                }
            }
            p.models = clean_models;

            if let Some(slot) = cfg.custom_providers.iter_mut().find(|x| x.id == p.id) {
                *slot = p.clone();
            } else {
                cfg.custom_providers.push(p.clone());
            }

            // 将该自定义提供商目录同步进 models（供底部模型选择器与主/插件 Agent 直接选用）
            let prefix = format!("{}::", p.id);
            let mut keep_ids = std::collections::HashSet::new();
            let mut first_synced: Option<String> = None;
            for entry in &p.models {
                let mid = format!("{prefix}{}", entry.id);
                keep_ids.insert(mid.clone());
                if first_synced.is_none() {
                    first_synced = Some(mid.clone());
                }
                let prev_det = cfg
                    .models
                    .iter()
                    .find(|x| x.id == mid && x.base_url == p.base_url && x.protocol == p.protocol)
                    .and_then(|x| x.detected_context);
                let mc = agent::ModelCfg {
                    id: mid.clone(),
                    name: entry.id.clone(),
                    provider: p.id.clone(),
                    provider_name: p.name.clone(),
                    protocol: p.protocol.clone(),
                    base_url: p.base_url.clone(),
                    model: entry.id.clone(),
                    api_key: p.api_key.clone(),
                    meta: format!("{} · {}", entry.id, p.name),
                    reasoning_effort: entry.reasoning_effort.clone().unwrap_or_default(),
                    ctx_budget: entry.ctx_budget.unwrap_or_default(),
                    max_output: entry.max_output,
                    compact_percent: entry.compact_percent,
                    detected_output: entry.detected_output,
                    detected_context: entry.detected_context.or(prev_det),
                };
                if let Some(slot) = cfg.models.iter_mut().find(|x| x.id == mid) {
                    *slot = mc;
                } else {
                    cfg.models.push(mc);
                }
            }
            // 清理已从该提供商目录移除的旧模型
            cfg.models
                .retain(|m| !m.id.starts_with(&prefix) || keep_ids.contains(&m.id));
            if !cfg.model_id.is_empty() && !cfg.models.iter().any(|m| m.id == cfg.model_id) {
                cfg.model_id = first_synced.clone().unwrap_or_default();
            } else if cfg.model_id.is_empty() {
                if let Some(fid) = first_synced {
                    cfg.model_id = fid;
                }
            }
        }
        "remove_custom_provider" => {
            let pid = value.as_str().unwrap_or("").trim();
            cfg.custom_providers.retain(|p| p.id != pid);
            let prefix = format!("{pid}::");
            cfg.models.retain(|m| !m.id.starts_with(&prefix));
            if cfg.model_id.starts_with(&prefix) {
                cfg.model_id = cfg
                    .models
                    .first()
                    .map(|m| m.id.clone())
                    .unwrap_or_default();
            }
        }
        other => return Err(format!("不认识的配置项: {other}")),
    }
    agent::save(&cfg)
}

/// 弹原生文件选择框，返回路径（取消返回 null）。
#[tauri::command]
async fn pick_file(window: tauri::WebviewWindow) -> Result<Option<String>, String> {
    picker::choose(window, false, "选择要发给 Agent 的文件").await
}

#[tauri::command]
async fn pick_folder(window: tauri::WebviewWindow, purpose: Option<String>) -> Result<Option<String>, String> {
    let title = match purpose.as_deref() {
        Some("install") => "选择包含 manifest.json 的插件目录",
        Some("export") => "选择插件导出目录",
        Some("skill") => "选择技能导出目录",
        Some("scope") => "选择允许插件访问的目录",
        Some("workshop") => "选择作品导出目录",
        _ => "选择目录",
    };
    picker::choose(window, true, title).await
}

/// 若编辑已有模型/自定义提供商时前端未重填 Key，后端按 model_id / provider_id 补回已存密钥（绝不回传前端）。
fn resolve_model_api_key(
    api_key: String,
    model_id: Option<&str>,
    provider_id: Option<&str>,
) -> String {
    if !api_key.trim().is_empty() {
        return api_key;
    }
    let cfg = agent::load();
    if let Some(id) = model_id.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(m) = cfg.models.iter().find(|x| x.id == id) {
            if !m.api_key.is_empty() {
                return m.api_key.clone();
            }
        }
    }
    if let Some(pid) = provider_id.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(p) = cfg.custom_providers.iter().find(|x| x.id == pid) {
            if !p.api_key.is_empty() {
                return p.api_key.clone();
            }
        }
        if let Some(m) = cfg.models.iter().find(|x| x.provider == pid && !x.api_key.is_empty()) {
            return m.api_key.clone();
        }
    }
    api_key
}

/// 测试模型端点（全协议支持）。真发一次最小请求，并顺带探测该模型在服务端实际给出的上下文窗口。
#[tauri::command]
async fn agent_test_model(
    base_url: String,
    model: String,
    api_key: String,
    model_id: Option<String>,
    protocol: Option<String>,
    provider_id: Option<String>,
) -> Result<agent::TestModelResult, String> {
    let key = resolve_model_api_key(api_key, model_id.as_deref(), provider_id.as_deref());
    let proto = protocol.unwrap_or_default();
    // 模型测试与正常请求共用连接池。
    std::thread::spawn(move || agent::test_model(&base_url, &model, &key, &proto))
        .join()
        .map_err(|_| "测试线程异常".to_string())
}

/// 从端点拉取可用模型列表（支持 OpenAI Chat/Responses、Anthropic、Gemini、Ollama）。
#[tauri::command]
async fn agent_list_models(
    base_url: String,
    api_key: String,
    protocol: Option<String>,
    model_id: Option<String>,
    provider_id: Option<String>,
) -> Result<Vec<llm::RemoteModelInfo>, String> {
    let key = resolve_model_api_key(api_key, model_id.as_deref(), provider_id.as_deref());
    let proto = protocol.unwrap_or_default();
    std::thread::spawn(move || llm::list_models(&base_url, &key, &proto))
        .join()
        .map_err(|_| "拉取模型线程异常".to_string())?
}

/// 仅探测端点给出的模型实际上下文窗口（不消耗 chat token）。
#[tauri::command]
async fn agent_probe_context(
    base_url: String,
    model: String,
    api_key: String,
    model_id: Option<String>,
    protocol: Option<String>,
    provider_id: Option<String>,
) -> Result<serde_json::Value, String> {
    let key = resolve_model_api_key(api_key, model_id.as_deref(), provider_id.as_deref());
    let proto = protocol.unwrap_or_default();
    let m_for_fallback = model.clone();
    let (detected, output) = std::thread::spawn(move || {
        let ctx = llm::probe_context_with_protocol(&base_url, &model, &key, &proto);
        (ctx, token_budget::known_output(&base_url, &model, &proto))
    })
    .join()
    .map_err(|_| "探测线程异常".to_string())?;
    let fallback = runner::model_window(&m_for_fallback) as u64;
    Ok(serde_json::json!({
        "detected_context": detected,
        "detected_output": output,
        "fallback_context": fallback,
    }))
}

/* ================= 无障碍感知（Agent 的眼睛） =================
   设备侧 helper App（qgenie/helper）把控件树打到 logcat，这里负责：
     1. 一键装好并启用（root 下免人工点击）
     2. 常驻监听，缓存最新快照
     3. 提供给前端/Agent 查询与按文字定位
*/

/// 列出预装 APK 目录路径及其中所有 `.apk`（自动确保 `helper.apk` 存在于目录内）。
#[tauri::command]
fn preinstall_list() -> Result<preinstall::PreinstallList, String> {
    preinstall::list()
}

/// 在系统资源管理器中打开预装 APK 目录。
#[tauri::command]
fn preinstall_open_dir() -> Result<String, String> {
    preinstall::open_dir()
}

/// 从预装目录删除用户放入的 APK（后端强制禁止删除 `helper.apk`）。
#[tauri::command]
fn preinstall_delete(name: String) -> Result<(), String> {
    preinstall::delete_apk(&name)
}

/// 读取「首次启动实例系统设置」（精简 Google、飞行模式、语言、时区、常亮无锁屏）。
#[tauri::command]
fn first_boot_opts_get() -> preinstall::FirstBootOpts {
    preinstall::load_first_boot_opts()
}

/// 保存「首次启动实例系统设置」（原子落盘并带 .bak 自愈）。
#[tauri::command]
fn first_boot_opts_set(opts: preinstall::FirstBootOpts) -> Result<preinstall::FirstBootOpts, String> {
    preinstall::save_first_boot_opts(&opts)
}

/// 读取当前 WebUI 服务配置与实时运行状态（访问地址、端口、令牌、在线连接数）。
#[tauri::command]
fn webui_status() -> webui::WebUiStatus {
    webui::status()
}

/// 更新 WebUI 配置并立即生效（启停、切监听范围、改端口或密码，无需重启应用）。
#[tauri::command]
fn webui_config_set(
    app: AppHandle,
    enabled: bool,
    bind_mode: String,
    port: u16,
    token: String,
    mcp_enabled: Option<bool>,
    external_enabled: Option<bool>,
    external_allow_shell: Option<bool>,
    external_allow_install: Option<bool>,
) -> Result<webui::WebUiStatus, String> {
    let prev = webui::load_config();
    let cfg = webui::WebUiConfig {
        enabled,
        bind_mode,
        port,
        token,
        mcp_enabled: mcp_enabled.unwrap_or(prev.mcp_enabled),
        external_enabled: external_enabled.unwrap_or(prev.external_enabled),
        external_allow_shell: external_allow_shell.unwrap_or(prev.external_allow_shell),
        external_allow_install: external_allow_install.unwrap_or(prev.external_allow_install),
    };
    webui::apply_config(app, cfg, true)
}

/// 读取本地 `qgenie ctl` 热通道状态、外部 MCP 片段与 `qgenie-android/SKILL.md` 预览。
#[tauri::command]
fn ctl_status() -> serde_json::Value {
    let port = webui::local_ctl_port();
    let exe = ctl::current_exe_display();
    let w = webui::status();
    let mcp_url = w
        .mcp_urls
        .first()
        .cloned()
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", w.port));
    let mcp_cfg = mcp_server::sample_client_config(&mcp_url, &w.token);
    serde_json::json!({
        "running": port > 0,
        "port": port,
        "exe": exe,
        "ctl_file": ctl::ctl_file_path().to_string_lossy().to_string(),
        "mcp_enabled": w.mcp_enabled,
        "mcp_running": w.running && w.mcp_enabled,
        "mcp_urls": w.mcp_urls,
        "mcp_config": serde_json::to_string_pretty(&mcp_cfg).unwrap_or_default(),
        "skill_preview": ctl::render_external_skill_md(&exe),
    })
}

/// 列出外部 Coding Agent（Claude Code / Cursor / Codex / DeepSeek Harness / 反重力）的 SKILL 导出状态。
#[tauri::command]
fn skill_export_list() -> Vec<ctl::ExportTargetInfo> {
    ctl::list_export_targets()
}

/// 将 `qgenie-android/SKILL.md` 一键导出到指定外部 Agent（传 `"all"` 安装到全部 5 个目标）。
#[tauri::command]
fn skill_export_install(target: String) -> Result<Vec<ctl::ExportTargetInfo>, String> {
    if target.trim().eq_ignore_ascii_case("all") {
        return ctl::export_skill_to_all();
    }
    ctl::export_skill_to_target(target.trim())?;
    Ok(ctl::list_export_targets())
}

/// 从指定外部 Agent 移除 `qgenie-android` 技能目录。
#[tauri::command]
fn skill_export_remove(target: String) -> Result<Vec<ctl::ExportTargetInfo>, String> {
    ctl::remove_skill_from_target(target.trim())?;
    Ok(ctl::list_export_targets())
}

/// 将 `qgenie-android/SKILL.md` 导出到用户自定义目录（如某项目 `.agents/skills`）。
#[tauri::command]
fn skill_export_custom(dir: String) -> Result<String, String> {
    let d = dir.trim();
    if d.is_empty() {
        return Err("导出目录不能为空".into());
    }
    let exe = ctl::current_exe_display();
    let p = ctl::export_skill_to_root(std::path::Path::new(d), &exe)?;
    Ok(p.to_string_lossy().to_string())
}

/* ---------- 外部 `qgenie ctl` / `/mcp` 复用的设备热通道辅助函数 ---------- */

fn adb_cmd_no_win(adb: &str, args: &[&str]) -> Result<std::process::Output, String> {
    let mut c = crate::host::background(adb);
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c.output().map_err(|e| format!("调用 adb 失败: {e}"))
}

fn ctl_type_impl(
    state: &State<'_, AppState>,
    serial: &str,
    text: &str,
) -> Result<serde_json::Value, String> {
    // 非 ASCII（中文等）优先走活跃 scrcpy control 通道剪贴板粘贴，其次走 cmd clipboard + paste
    if !text.is_ascii() {
        if !scrcpy::is_readonly() {
            let tx = {
                let g = state.streams.lock().unwrap();
                g.get(serial).filter(|s| !s.dead).and_then(|s| s.ctrl_tx.clone())
            };
            if let Some(tx) = tx {
                let seq = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(1);
                if tx
                    .send(CtrlMsg::Clipboard {
                        seq,
                        text: text.to_string(),
                        paste: true,
                    })
                    .is_ok()
                {
                    return Ok(serde_json::json!({ "ok": true, "via": "scrcpy-paste", "len": text.chars().count() }));
                }
            }
        }
        let adb = adb_of(state)?;
        let quoted = format!("'{}'", text.replace('\'', "'\\''"));
        let out = adb_cmd_no_win(
            &adb,
            &["-s", serial, "shell", &format!("cmd clipboard set-text {quoted} && input keyevent 279")],
        )?;
        if !out.status.success() { return Err("设备不支持剪贴板输入".into()); }
        return Ok(serde_json::json!({ "ok": true, "via": "adb-clipboard", "len": text.chars().count() }));
    }
    let adb = adb_of(state)?;
    let escaped = debug::shell_quote(&text.replace(' ', "%s"));
    let out = adb_cmd_no_win(&adb, &["-s", serial, "shell", "input", "text", &escaped])?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(serde_json::json!({ "ok": true, "via": "input-text", "len": text.chars().count() }))
}

fn ctl_shot_impl(
    state: &State<'_, AppState>,
    serial: &str,
    out_path: Option<String>,
) -> Result<serde_json::Value, String> {
    let adb = adb_of(state)?;
    let out = adb_cmd_no_win(&adb, &["-s", serial, "exec-out", "screencap", "-p"])?;
    if !out.status.success() || out.stdout.len() < 8 || &out.stdout[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("截取设备 PNG 画面失败（设备可能未就绪或处于安全页面）".into());
    }
    let dest = match out_path.filter(|p| !p.trim().is_empty()) {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let dir = crate::paths::cache().join("ctl-shots");
            let _ = std::fs::create_dir_all(&dir);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            dir.join(format!("shot-{ts}.png"))
        }
    };
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !dest.extension().is_some_and(|ext|ext.eq_ignore_ascii_case("png")) {
        return Err("截图需要使用 .png 文件名".into());
    }
    use std::io::Write;
    std::fs::File::create_new(&dest).and_then(|mut f|f.write_all(&out.stdout))
        .map_err(|e|format!("请指定未占用的 PNG 文件名：{e}"))?;
    Ok(serde_json::json!({
        "ok": true,
        "path": dest.to_string_lossy().to_string(),
        "bytes": out.stdout.len(),
    }))
}

fn ctl_install_impl(
    state: &State<'_, AppState>,
    serial: &str,
    apk_path: &str,
) -> Result<serde_json::Value, String> {
    let p = std::path::Path::new(apk_path.trim());
    if !p.is_file() {
        return Err(format!("APK 文件不存在：{}", p.display()));
    }
    let adb = adb_of(state)?;
    let out = adb_cmd_no_win(&adb, &["-s", serial, "install", "-r", "-t", "-d", apk_path.trim()])?;
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string();
    if !out.status.success() || msg.contains("Failure [") {
        return Err(if msg.is_empty() { "安装 APK 失败".into() } else { msg });
    }
    Ok(serde_json::json!({ "ok": true, "apk": apk_path.trim(), "output": msg }))
}

/// 重新生成 WebUI 访问令牌（自动失效旧的浏览器登录会话）。
#[tauri::command]
fn webui_regen_token(app: AppHandle) -> Result<webui::WebUiStatus, String> {
    let mut cfg = webui::load_config();
    cfg.token = webui::generate_token();
    webui::apply_config(app, cfg, true)
}

/// 在宿主机默认浏览器中打开指定 WebUI 地址。
#[tauri::command]
fn webui_open_browser(url: String) -> Result<(), String> {
    let u = url.trim();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return Err("仅允许打开 http:// 或 https:// 地址".into());
    }
    #[cfg(windows)]
    {
        crate::host::background("cmd")
            .args(["/C", "start", "", u])
            .spawn()
            .map_err(|e| format!("打开浏览器失败: {e}"))?;
    }
    Ok(())
}

/// 仅由感知面板显式调用，Agent 启动和状态轮询只读。
#[tauri::command]
async fn ui_enable(
    state: State<'_, AppState>, serial: String, avd: String, confirmed: bool, install: bool,
) -> Result<(), String> {
    if !confirmed { return Err("需先确认安装和启用感知助手".into()); }
    let adb = checked_device(&state, &avd, &serial)?.adb;
    access::configure(&adb, &serial, if install { access::Action::InstallAndEnable } else { access::Action::Enable })?;
    ui::start_watch(state.ui.clone(), adb, serial);
    Ok(())
}

#[tauri::command]
async fn ui_disable(state: State<'_, AppState>, serial: String, avd: String) -> Result<(), String> {
    let adb = checked_device(&state, &avd, &serial)?.adb;
    access::configure(&adb, &serial, access::Action::Disable)?;
    state.ui.stop(&serial);
    ui::close_forwards(Some(&serial));
    Ok(())
}

/// 自动检查只允许本地受管实例。更新与快照、主任务和插件设备租约互斥。
#[tauri::command]
async fn ui_update(
    state: State<'_, AppState>,
    avd: String,
    serial: String,
    confirmed: bool,
) -> Result<&'static str, String> {
    let (sdk, local) = checked_connection(&state, &avd, &serial)?;
    let automatic = !confirmed;
    if automatic && !(local && avd::avd_exists(&sdk, &avd)) {
        return Ok("skip");
    }
    let ui = state.ui.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let adb = &sdk.adb;
        let caps = access::probe(adb, &serial);
        if !caps.booted
            || caps.installed.is_none()
            || (caps.installed == Some(true)
                && (caps.version_code.is_none() || caps.enabled.is_none()))
        {
            return Ok("later");
        }
        if !caps.eligible(automatic) {
            return Ok("skip");
        }
        let Ok(_operation) = avd::snapshots::Guard::take(&avd) else {
            return Ok("later");
        };
        let Ok(_lease) = plugin_agent::ARBITER.reserve_snapshot(&serial) else {
            return Ok("later");
        };
        if !avd::list_devices(&sdk)?
            .iter()
            .any(|d| device_matches(d, &avd, &serial))
        {
            return Err("设备连接已变化".into());
        }
        if local {
            access::check_emulator(adb, &serial, &avd)?;
        }
        let result = access::configure(adb, &serial, access::Action::Update { automatic });
        ui.stop(&serial);
        ui::close_forwards(Some(&serial));
        let enabled = access::probe(adb, &serial).enabled == Some(true);
        if enabled {
            ui::start_watch(ui, adb.clone(), serial.clone());
        }
        result?;
        if enabled {
            for _ in 0..8 {
                if ui::ping(adb, &serial) {
                    return Ok("updated");
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            return Err("助手已更新，尚未连接，请在感知面板检查无障碍服务".into());
        }
        Ok("updated")
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 由助手校验缓存。主动通道失败时只回落到现场抓取的 XML。
#[tauri::command]
async fn ui_tree(
    state: State<'_, AppState>,
    serial: String,
    max: Option<usize>,
    fresh: Option<bool>,
) -> Result<serde_json::Value, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().map(|s| s.adb.clone()).ok_or("未找到 Android SDK")?
    };
    let want_fresh = fresh.unwrap_or(true);
    let t0 = std::time::Instant::now();

    let budget = ui::Budget::default();
    let (snap, source, fallback_err) = match ui::fetch_within(&adb, &serial, want_fresh, budget) {
        Ok(s) => {
            let source = if s.cache_age_ms.is_some() { "cache" } else { "socket" };
            (s, source, None)
        }
        Err(e) => match ui::dump_within(&adb, &serial, budget) {
            Ok(s) => (s, "uiautomator", Some(e)),
            Err(e2) => return Err(format!("取控件树失败：{e} / uiautomator: {e2}")),
        },
    };
    let rtt_ms = t0.elapsed().as_millis() as u64;

    let limit = max.unwrap_or(200);
    let total = snap.nodes.len();
    let mut v = serde_json::to_value(&snap).map_err(|e| e.to_string())?;
    if total > limit {
        if let Some(arr) = v.get_mut("nodes").and_then(|x| x.as_array_mut()) {
            arr.truncate(limit);
        }
    }
    if let Some(o) = v.as_object_mut() {
        o.insert("total".into(), serde_json::json!(total));
        o.insert("returned".into(), serde_json::json!(limit.min(total)));
        o.insert("source".into(), serde_json::json!(source));
        o.insert("rtt_ms".into(), serde_json::json!(rtt_ms));
        if let Some(e) = fallback_err {
            o.insert("fallback_reason".into(), serde_json::json!(e));
        }
        // 快照年龄：Agent 必须能判断这份树有多旧
        let now = now_secs() * 1000.0;
        o.insert("age_ms".into(), serde_json::json!((now - snap.at_ms as f64).max(0.0) as u64));
    }
    Ok(v)
}

/// 按文字/描述/id 找节点，直接返回可点击的中心坐标。
/// Agent 最常用的一个调用：`ui_find(serial, "网络和互联网")` → 点哪里。
#[tauri::command]
async fn ui_find(
    state: State<'_, AppState>,
    serial: String,
    text: String,
) -> Result<serde_json::Value, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().map(|s| s.adb.clone()).ok_or("未找到 Android SDK")?
    };
    let t0 = std::time::Instant::now();
    // 找目标必须用最新的树，否则会点到上一屏的位置
    let snap = ui::fetch_tree(&adb, &serial)
        .or_else(|_| ui::dump_uiautomator(&adb, &serial))?;
    let rtt_ms = t0.elapsed().as_millis() as u64;

    match snap.find_target(&text) {
        Some(hit) => {
            let (cx, cy) = hit.target.center();
            Ok(serde_json::json!({
                "found": true,
                // 点到哪里
                "x": cx,
                "y": cy,
                "bounds": hit.target.b,
                "clickable": hit.target.clk,
                "scrollable": hit.target.scr,
                "enabled": !hit.target.dis,
                // 命中的文本是什么（可能是目标的子节点）
                "label": hit.matched.label(),
                "matched_id": hit.matched.id,
                "matched_bounds": hit.matched.b,
                // 是否向上回溯到了可点击祖先
                "via_ancestor": hit.via_ancestor,
                "target_class": hit.target.c,
                "target_id": hit.target.id,
                "rtt_ms": rtt_ms,
            }))
        }
        None => {
            // 找不到时把候选一起返回，方便模型下一轮换说法而不是重复同一个词
            let hints: Vec<String> = snap
                .nodes
                .iter()
                .filter(|n| n.clk || !n.t.is_empty())
                .map(|n| n.label())
                .filter(|s| !s.is_empty())
                .take(25)
                .collect();
            Ok(serde_json::json!({
                "found": false,
                "hints": hints,
                "rtt_ms": rtt_ms,
                "total": snap.nodes.len(),
            }))
        }
    }
}

/// 感知通道的健康状态，供 UI 显示。
#[tauri::command]
async fn ui_status(state: State<'_, AppState>, serial: String, refresh: Option<bool>) -> Result<serde_json::Value, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        g.as_ref().map(|s| s.adb.clone())
    };
    let updates = state.ui.updates.load(Ordering::Relaxed);
    let Some(adb) = adb else { return Ok(serde_json::json!({"ready":false,"socket":false})); };
    if refresh == Some(true) { access::forget(&adb, &serial); }
    let caps = access::probe(&adb, &serial);
    let Some((socket, active)) = ui::health(&adb, &serial) else {
        return Ok(serde_json::json!({
            "release":access::release(),"capabilities":caps,"busy":true,"source":"busy","updates":updates,"ready":false,"socket":false,
            "nodes":0,"age_ms":0,"build_ms":0.0,"seq":0
        }));
    };
    // 优先展示最新一次有效读取的摘要，不将旧树当作当前页面。
    let now = (now_secs() * 1000.0) as u64;
    let passive = state.ui.latest.lock().ok().and_then(|g| {
        g.get(&serial).filter(|s| !s.stale)
            .map(|s| (now.saturating_sub(s.at_ms), s.nodes.len(), s.seq, s.build_ms, "cache"))
    });
    let (age,nodes,seq,ms,source) = active.map(|(age,n,seq)| (age,n,seq,0.0,"socket"))
        .into_iter().chain(passive).filter(|s| s.0 <= 3000).min_by_key(|s| s.0)
        .unwrap_or((0,0,0,0.0,if socket { "ping" } else { "unavailable" }));
    Ok(serde_json::json!({
        "release":access::release(),"capabilities":caps, "ready": socket && nodes > 0, "socket": socket, "nodes": nodes,
        "source": source, "age_ms": age, "build_ms": ms, "seq": seq, "updates": updates,
    }))
}

/* ================= Agent 执行 =================
   闭环跑在独立线程里，主线程只负责起停和查询状态。
   本项目因为"在主线程 fork 子进程"出过四次「未响应」，这里格外注意。
*/

#[cfg(test)]
#[test]
fn trace_scales_tracks_and_cancels_without_replay(){
    use runner::Device;
    let (tx,rx)=std::sync::mpsc::channel();
    let stop=Arc::new(AtomicBool::new(false));
    let mut session=StreamSession::new(7,"sample".into(),stop.clone());
    session.ctrl_tx=Some(tx);
    session.meta=Some(scrcpy::StreamMeta{codec:"h264".into(),width:360,height:640});
    let dev=RealDevice{adb:String::new(),sdk_root:String::new(),serial:"mock".into(),
        streams:Arc::new(Mutex::new(HashMap::from([("mock".into(),session)])))};
    let points=[[60,60],[300,400],[500,800]];
    let cancel=AtomicBool::new(false);
    assert!(!dev.trace_touch(&points,(1280,720),0,100,&cancel).unwrap());
    assert!(rx.try_recv().is_err());
    assert!(dev.trace_touch(&points,(720,1280),0,100,&cancel).unwrap());
    let touch=|m|match m{CtrlMsg::Touch{action,x,y,..}=>(action,x,y),_=>panic!()};
    let sent:Vec<_>=rx.try_iter().map(touch).collect();
    assert_eq!(sent.first(),Some(&(0,30,30)));
    assert!(sent.contains(&(2,150,200)));
    assert_eq!(sent.last(),Some(&(1,250,400)));
    std::thread::scope(|s|{
        let job=s.spawn(||dev.trace_touch(&points,(720,1280),500,100,&cancel));
        assert_eq!(touch(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap()).0,0);
        stop.store(true,Ordering::Relaxed);
        assert!(job.join().unwrap().is_err());
        assert_eq!(touch(rx.try_recv().unwrap()).0,3);
        assert!(rx.try_recv().is_err());
    });
}

/// 主 Agent 使用的设备接口。
struct RealDevice {
    adb: String,
    sdk_root: String,
    serial: String,
    /// 推流会话表，用来走 scrcpy control 点击（比 adb input 快 4 倍）
    streams: Arc<Mutex<HashMap<String, StreamSession>>>,
}

/* ===== 插件往 agent 上下文里塞的注记 =====
   插件说「这屏每小时弹一次广告，别理它」——这类信息进下一轮的上下文，
   而不是假装成用户说的话。带来源、会过期：没人清理的注记过几天就变成误导。 */
struct PluginNote {
    avd:String,
    plugin: String,
    text: String,
    at: std::time::Instant,
}

static PLUGIN_NOTES: std::sync::LazyLock<std::sync::Mutex<Vec<PluginNote>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

const NOTE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
const NOTE_MAX: usize = 20;

struct PluginAgent {
    app: Option<AppHandle>,
    streams: Arc<Mutex<HashMap<String, StreamSession>>>,
    adb: Mutex<String>,
}

impl PluginAgent {
    #[cfg(test)]
    fn stub() -> Self {
        Self {
            app: None,
            streams: Arc::new(Mutex::new(HashMap::new())),
            adb: Mutex::new(String::new()),
        }
    }

    fn adb_path(&self) -> Result<String, String> {
        if let Ok(g) = self.adb.lock() {
            if !g.is_empty() {
                return Ok(g.clone());
            }
        }
        let p = avd::find_sdk()?.adb;
        if let Ok(mut g) = self.adb.lock() {
            *g = p.clone();
        }
        Ok(p)
    }

    fn dev(&self, serial: &str) -> Result<RealDevice, String> {
        Ok(RealDevice {
            adb: self.adb_path()?,
            sdk_root: avd::find_sdk().map(|s| s.root).unwrap_or_default(),
            serial: serial.to_string(),
            streams: self.streams.clone(),
        })
    }

    fn display_name(plugin_id: &str) -> String {
        let (_, items) = crate::plugin::scan();
        items
            .into_iter()
            .find(|p| p.id == plugin_id)
            .map(|p| if p.name.trim().is_empty() { p.id } else { p.name })
            .unwrap_or_else(|| plugin_id.to_string())
    }
}

impl crate::runtime::AgentSvc for PluginAgent {
    fn note(&self, plugin: &str, avd:&str, text: &str) -> Result<serde_json::Value, String> {
        let mut g = PLUGIN_NOTES.lock().map_err(|_| "注记表锁坏了".to_string())?;
        // 同一个插件只留最新一条：它要表达的是"当前情况"，不是日志
        g.retain(|n| n.at.elapsed() < NOTE_TTL && (n.plugin != plugin || n.avd!=avd));
        if g.len() >= NOTE_MAX {
            return Err(format!("已经有 {NOTE_MAX} 条注记，太多会把上下文挤掉"));
        }
        g.push(PluginNote {
            avd:avd.to_owned(),
            plugin: plugin.to_string(),
            text: text.to_string(),
            at: std::time::Instant::now(),
        });
        Ok(serde_json::json!({ "pending": g.len() }))
    }

    fn complete(&self, plugin: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let name = Self::display_name(plugin);
        crate::plugin_agent::complete_once(plugin, &name, &params)
    }

    fn run_task(
        &self,
        plugin: &str,
        serial: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let name = Self::display_name(plugin);
        let dev = self.dev(serial)?;
        let app = self.app.clone();
        crate::plugin_agent::run_delegated(
            plugin,
            &name,
            &dev,
            serial,
            &params,
            Some(&|act| {
                let mut event = act.clone();
                event["serial"] = serde_json::json!(serial);
                if let Some(a) = &app {
                    emit_both(a, "agent-act", event.clone());
                }
                if !matches!(event["phase"].as_str(), Some("prepare" | "cancel")) {
                    crate::runtime::broadcast(crate::runtime::TOPIC_ACT, &event);
                }
            }),
        )
    }

    fn forget(&self, plugin: &str) {
        if let Ok(mut g) = PLUGIN_NOTES.lock() {
            g.retain(|n| n.plugin != plugin);
        }
        crate::plugin_agent::ARBITER.cancel_plugin(plugin, "plugin_stopped");
    }
}

/// 拼进下一轮上下文的插件注记。空字符串表示没有。
fn plugin_notes_block(avd:&str, consume:bool) -> String {
    let Ok(mut g) = PLUGIN_NOTES.lock() else {
        return String::new();
    };
    g.retain(|n| n.at.elapsed() < NOTE_TTL);
    if !g.iter().any(|n| n.avd==avd) {return String::new();}
    let mut out = String::from("\n【插件提供的背景信息（不是用户说的，酌情参考）】\n");
    for n in g.iter().filter(|n|n.avd==avd) {
        out.push_str("- [");
        out.push_str(&n.plugin);
        out.push_str("] ");
        out.push_str(&n.text);
        out.push('\n');
    }
    if consume {g.retain(|n|n.avd!=avd);}
    out
}

/* ===== 插件运行时的设备桥 =====
   和 agent 走同一个 RealDevice：两套设备访问迟早不一致，
   而不一致的那一天，插件的 bug 会看起来像 agent 的 bug。 */
struct PluginUi {
    app: tauri::AppHandle,
}

impl crate::runtime::UiSvc for PluginUi {
    fn set_button(&self, plugin: &str, patch: serde_json::Value) -> Result<serde_json::Value, String> {
        let payload = serde_json::json!({
            "plugin": plugin,
            "patch": patch,
        });
        crate::webui::broadcast_event("plugin-ui", &payload);
        let _ = self.app.emit("plugin-ui", &payload);
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct PluginDevices {
    procs: Arc<Mutex<HashMap<String, Child>>>,
    streams: Arc<Mutex<HashMap<String, StreamSession>>>,
    /// 与 AppState 共享的实时推流帧率
    last_fps: Arc<std::sync::atomic::AtomicU32>,
    /// 设备端 /proc/stat 上一次的 (total_jiffies, idle_jiffies)，按 serial 隔离
    dev_cpu_prev: Mutex<HashMap<String, (u64, u64)>>,
    /// adb 路径缓存。SDK 位置不会中途变，但每次探测都要查几个路径，缓存住省事
    adb: Mutex<String>,
}

/// 解析合并后的设备采样文本：`/proc/stat` 首行 + `/proc/meminfo` 前 6 行 + `dumpsys battery`。
/// 返回 `(json, new_cpu_totals)`，抽成纯函数便于单测覆盖。
fn parse_device_metrics_output(
    raw: &str,
    prev_cpu: Option<(u64, u64)>,
    fps: u32,
) -> (serde_json::Value, Option<(u64, u64)>) {
    let mut section = 0u8; // 0=stat, 1=mem, 2=bat
    let mut cur_cpu: Option<(u64, u64)> = None;
    let mut mem_total_kb: u64 = 0;
    let mut mem_avail_kb: Option<u64> = None;
    let mut mem_free_kb: u64 = 0;
    let mut mem_buf_kb: u64 = 0;
    let mut mem_cached_kb: u64 = 0;
    let mut bat_level: Option<u32> = None;
    let mut bat_temp_c: Option<f64> = None;
    let mut bat_charging = false;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line == "__PL_MEM__" {
            section = 1;
            continue;
        }
        if line == "__PL_BAT__" {
            section = 2;
            continue;
        }
        if line.is_empty() {
            continue;
        }
        match section {
            0 => {
                if cur_cpu.is_none() && line.starts_with("cpu ") {
                    let nums: Vec<u64> = line
                        .split_whitespace()
                        .skip(1)
                        .filter_map(|t| t.parse::<u64>().ok())
                        .collect();
                    if nums.len() >= 4 {
                        let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
                        let total: u64 = nums.iter().copied().sum();
                        cur_cpu = Some((total, idle));
                    }
                }
            }
            1 => {
                let parse_kb = |s: &str| -> Option<u64> {
                    s.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok())
                };
                if line.starts_with("MemTotal:") {
                    mem_total_kb = parse_kb(line).unwrap_or(0);
                } else if line.starts_with("MemAvailable:") {
                    mem_avail_kb = parse_kb(line);
                } else if line.starts_with("MemFree:") {
                    mem_free_kb = parse_kb(line).unwrap_or(0);
                } else if line.starts_with("Buffers:") {
                    mem_buf_kb = parse_kb(line).unwrap_or(0);
                } else if line.starts_with("Cached:") {
                    mem_cached_kb = parse_kb(line).unwrap_or(0);
                }
            }
            2 => {
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "level" => {
                            if let Ok(n) = v.parse::<u32>() {
                                bat_level = Some(n.min(100));
                            }
                        }
                        "temperature" => {
                            if let Ok(t) = v.parse::<i64>() {
                                bat_temp_c = Some(((t as f64) / 10.0 * 10.0).round() / 10.0);
                            }
                        }
                        "status" => {
                            if v == "2" || v == "5" {
                                bat_charging = true;
                            }
                        }
                        "AC powered" | "USB powered" | "Wireless powered" => {
                            if v.eq_ignore_ascii_case("true") {
                                bat_charging = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let cpu_pct: Option<f64> = match (prev_cpu, cur_cpu) {
        (Some((t0, i0)), Some((t1, i1))) if t1 > t0 => {
            let dt = t1 - t0;
            let di = i1.saturating_sub(i0);
            let busy = dt.saturating_sub(di) as f64;
            let pct = (busy / (dt as f64) * 100.0).clamp(0.0, 100.0);
            Some((pct * 10.0).round() / 10.0)
        }
        _ => None,
    };

    let avail_kb = mem_avail_kb.unwrap_or_else(|| mem_free_kb + mem_buf_kb + mem_cached_kb);
    let used_kb = mem_total_kb.saturating_sub(avail_kb);
    let mem_total_mb = ((mem_total_kb as f64 / 1024.0) * 10.0).round() / 10.0;
    let mem_used_mb = ((used_kb as f64 / 1024.0) * 10.0).round() / 10.0;
    let mem_pct = if mem_total_kb > 0 {
        ((used_kb as f64 / mem_total_kb as f64 * 100.0) * 10.0).round() / 10.0
    } else {
        0.0
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    (
        serde_json::json!({
            "ts": ts,
            "fps": fps,
            "cpu_pct": cpu_pct,
            "mem_used_mb": mem_used_mb,
            "mem_total_mb": mem_total_mb,
            "mem_pct": mem_pct,
            "battery_pct": bat_level,
            "temp_c": bat_temp_c,
            "charging": bat_charging,
        }),
        cur_cpu,
    )
}

impl PluginDevices {
    fn adb_path(&self) -> Result<String, String> {
        if let Ok(g) = self.adb.lock() {
            if !g.is_empty() {
                return Ok(g.clone());
            }
        }
        let p = avd::find_sdk()?.adb;
        if let Ok(mut g) = self.adb.lock() {
            *g = p.clone();
        }
        Ok(p)
    }

    fn dev(&self, serial: &str) -> Result<RealDevice, String> {
        Ok(RealDevice {
            adb: self.adb_path()?,
            sdk_root: avd::find_sdk().map(|s| s.root).unwrap_or_default(),
            serial: serial.to_string(),
            streams: self.streams.clone(),
        })
    }
}

impl crate::runtime::DeviceSvc for PluginDevices {
    fn list(&self) -> Result<serde_json::Value, String> {
        let sdk = avd::find_sdk()?;
        let items = avd::list_devices(&sdk)?;
        Ok(serde_json::json!(items
            .iter()
            .map(|d| serde_json::json!({ "serial": d.serial, "avd": d.avd, "state": d.state }))
            .collect::<Vec<_>>()))
    }

    fn installed_build(&self,serial:&str,pkg:&str)->Result<serde_json::Value,String>{
        self.dev(serial)?;
        debug::installed_build(&self.adb_path()?,serial,pkg)
    }
    fn foreground(&self, serial: &str) -> Result<serde_json::Value, String> {
        use crate::runner::Device as _;
        let a = self.dev(serial)?.current_activity()?;
        /* 区分"没前台应用"和"没这台设备"：两者以前都返回空串，插件没法判断。
           get-state 是一次很轻的 adb 调用；foreground 不是热路径，值得多这一趟。 */
        let online = self
            .adb_path()
            .ok()
            .map(|adb| {
                crate::host::background(adb)
                    .args(["-s", serial, "get-state"])
                    .output()
                    .map(|o| {
                        o.status.success()
                            && String::from_utf8_lossy(&o.stdout).trim() == "device"
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        Ok(serde_json::json!({ "activity": a, "online": online }))
    }

    fn elements(&self, serial: &str) -> Result<serde_json::Value, String> {
        // fresh=true：插件拿到的是**当前**这一屏，不是十几秒前的缓存。
        // 缓存快照不能用来做动作，而插件调完大概率马上就要点
        use crate::runner::Device as _;
        let s = self.dev(serial)?.screen(true, ui::Budget::default())?;
        Ok(serde_json::json!({ "seq": s.seq, "nodes": s.nodes }))
    }

    fn metrics(&self, serial: &str) -> Result<serde_json::Value, String> {
        let adb = self.adb_path()?;
        let script = "head -n 1 /proc/stat; echo __PL_MEM__; head -n 6 /proc/meminfo; echo __PL_BAT__; dumpsys battery";
        let out = adb_run_quiet(&adb, serial, &["shell", script])?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "设备未在线或拒绝采样".into()
            } else {
                err
            });
        }
        let txt = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        let prev = self
            .dev_cpu_prev
            .lock()
            .ok()
            .and_then(|g| g.get(serial).copied());
        let fps = self.last_fps.load(Ordering::Relaxed);
        let (val, cur_cpu) = parse_device_metrics_output(&txt, prev, fps);
        if let Some(c) = cur_cpu {
            if let Ok(mut g) = self.dev_cpu_prev.lock() {
                g.insert(serial.to_string(), c);
            }
        }
        Ok(val)
    }

    fn screenshot(&self, serial: &str) -> Result<serde_json::Value, String> {
        use crate::runner::Device as _;
        use base64::Engine as _;
        let png = self.dev(serial)?.screenshot(ui::Budget::default())?;
        // 4MB 原图 base64 后约 5.4MB，仍在 8MB 帧上限内；再大就该换 elements 了
        if png.len() > 4 * 1024 * 1024 {
            return Err("截图超过 4MB，改用 device.elements 拿控件表".into());
        }
        let (w, h) = runner::png_size(&png).unwrap_or((0, 0));
        Ok(serde_json::json!({
            "w": w, "h": h,
            "png": base64::engine::general_purpose::STANDARD.encode(&png),
        }))
    }

    fn tap(&self, serial: &str, x: i32, y: i32) -> Result<serde_json::Value, String> {
        use crate::runner::Device as _;
        self.dev(serial)?.tap(x, y)?;
        Ok(serde_json::json!({ "ok": true }))
    }

    fn key(&self, serial: &str, key: &str) -> Result<serde_json::Value, String> {
        use crate::runner::Device as _;
        self.dev(serial)?.key(key)?;
        Ok(serde_json::json!({ "ok": true }))
    }

    fn swipe(&self, serial: &str, dir: &str) -> Result<serde_json::Value, String> {
        // 插件 swipe 指手指方向，区别于主 Agent 的内容翻页方向。
        use crate::runner::Device as _;
        let v: i16 = if dir == "up" { 2 } else { -2 };
        self.dev(serial)?.scroll(v)?;
        Ok(serde_json::json!({ "ok": true }))
    }

    fn app_list(&self, serial: &str, third_party: bool) -> Result<serde_json::Value, String> {
        let adb = self.adb_path()?;
        let args: &[&str] = if third_party {
            &["shell", "pm", "list", "packages", "-3"]
        } else {
            &["shell", "pm", "list", "packages"]
        };
        let out = adb_run_quiet(&adb, serial, args)?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let mut pkgs: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().strip_prefix("package:"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        pkgs.sort();
        Ok(serde_json::json!({ "packages": pkgs }))
    }

    fn app_install(&self, serial: &str, apk_path: &str, development: bool) -> Result<serde_json::Value, String> {
        let dev = self.dev(serial)?;
        let package = if development {
            let mut manifest = false;
            if !visit_zip_entries(std::path::Path::new(apk_path), |name| manifest |= name == "AndroidManifest.xml") || !manifest {
                return Err("APK 未写完或缺少 AndroidManifest.xml，已跳过".into());
            }
            debug::apk_package(&dev.sdk_root, apk_path)
        } else {
            None
        };
        let msg = install::install_with_options(&dev.adb, serial, apk_path, &mut install::Timing::default(), development)?;
        Ok(serde_json::json!({ "ok": true, "message": msg, "package": package }))
    }

    fn app_launch(&self, serial: &str, target: &str) -> Result<serde_json::Value, String> {
        use crate::runner::Device as _;
        self.dev(serial)?.open_app(target)?;
        Ok(serde_json::json!({ "ok": true }))
    }

    fn app_stop(&self, serial: &str, pkg: &str) -> Result<serde_json::Value, String> {
        let pkg = validate_pkg_arg(pkg)?;
        let adb = self.adb_path()?;
        let out = adb_run_quiet(&adb, serial, &["shell", "am", "force-stop", &pkg])?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(serde_json::json!({ "ok": true, "message": format!("已强制停止 {pkg}") }))
    }

    fn app_clear(&self, serial: &str, pkg: &str) -> Result<serde_json::Value, String> {
        let pkg = validate_pkg_arg(pkg)?;
        let adb = self.adb_path()?;
        let out = adb_run_quiet(&adb, serial, &["shell", "pm", "clear", &pkg])?;
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        let stderr = String::from_utf8_lossy(&out.stderr).replace('\r', "");
        if !out.status.success() || !stdout.to_ascii_lowercase().contains("success") {
            let reason = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else {
                stdout.trim().to_string()
            };
            return Err(format!("清除 {pkg} 数据失败: {reason}"));
        }
        Ok(serde_json::json!({ "ok": true, "message": format!("已清除 {pkg} 数据") }))
    }

    fn app_restart(&self, serial: &str, pkg: &str) -> Result<serde_json::Value, String> {
        let pkg = validate_pkg_arg(pkg)?;
        let adb = self.adb_path()?;
        let stop = adb_run_quiet(&adb, serial, &["shell", "am", "force-stop", &pkg])?;
        if !stop.status.success() {
            return Err(format!(
                "强杀 {pkg} 失败: {}",
                String::from_utf8_lossy(&stop.stderr).trim()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(180));
        let mut launched = false;
        if let Ok(res) = adb_run_quiet(
            &adb,
            serial,
            &["shell", "cmd", "package", "resolve-activity", "--brief", &pkg],
        ) {
            let txt = String::from_utf8_lossy(&res.stdout).replace('\r', "");
            if let Some(comp) = parse_resolved_component(&txt) {
                if let Ok(st) = adb_run_quiet(&adb, serial, &["shell", "am", "start", "-n", &comp])
                {
                    if st.status.success() && !String::from_utf8_lossy(&st.stdout).contains("Error:") {
                        launched = true;
                    }
                }
            }
        }
        if !launched {
            let mk = adb_run_quiet(
                &adb,
                serial,
                &["shell", "monkey", "-p", &pkg, "-c", "android.intent.category.LAUNCHER", "1"],
            )?;
            if !mk.status.success() || String::from_utf8_lossy(&mk.stdout).contains("No activities found") {
                return Err(format!("已强杀 {pkg}，但未能自动拉起"));
            }
        }
        Ok(serde_json::json!({ "ok": true, "message": format!("已重启 {pkg}") }))
    }

    fn shell(&self, serial: &str, cmd: &str, as_root: bool) -> Result<serde_json::Value, String> {
        use crate::runner::Device as _;
        let (code, out) = self.dev(serial)?.device_shell(cmd, as_root)?;
        Ok(serde_json::json!({ "output": out, "exit_code": code }))
    }

    fn settings_get(&self, serial: &str, ns: &str, key: &str) -> Result<serde_json::Value, String> {
        let adb = self.adb_path()?;
        let out = adb_run_quiet(&adb, serial, &["shell", "settings", "get", ns, key])?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let val = String::from_utf8_lossy(&out.stdout).replace('\r', "").trim().to_string();
        Ok(serde_json::json!({ "value": if val == "null" { String::new() } else { val } }))
    }

    fn settings_put(&self, serial: &str, ns: &str, key: &str, val: &str) -> Result<serde_json::Value, String> {
        let adb = self.adb_path()?;
        let quoted = format!("'{}'", val.replace('\'', "'\\''"));
        let cmd = format!("settings put {ns} {key} {quoted}");
        let out = adb_run_quiet(&adb, serial, &["shell", &cmd])?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(serde_json::json!({ "ok": true }))
    }

    fn settings_delete(&self, serial: &str, ns: &str, key: &str) -> Result<serde_json::Value, String> {
        let adb = self.adb_path()?;
        let out = adb_run_quiet(&adb, serial, &["shell", "settings", "delete", ns, key])?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(serde_json::json!({ "ok": true }))
    }

    fn avd_list(&self) -> Result<serde_json::Value, String> {
        let sdk = avd::find_sdk()?;
        let avds = avd::list_avds(&sdk)?;
        let devs = avd::list_devices(&sdk).unwrap_or_default();
        let list: Vec<serde_json::Value> = avds
            .into_iter()
            .map(|a| {
                let hit = devs.iter().find(|d| d.avd == a.name && d.state == "device");
                serde_json::json!({
                    "name": a.name,
                    "api": a.api,
                    "tag": a.tag,
                    "abi": a.abi,
                    "kind": a.kind,
                    "width": a.width,
                    "height": a.height,
                    "running": hit.is_some(),
                    "serial": hit.map(|d| d.serial.clone()).unwrap_or_default(),
                })
            })
            .collect();
        Ok(serde_json::Value::Array(list))
    }

    fn avd_start(&self, name: &str, cold: bool) -> Result<serde_json::Value, String> {
        let _operation = avd::snapshots::Guard::take(name)?;
        let sdk = avd::find_sdk()?;
        {
            let mut procs = self.procs.lock().map_err(|_| "实例进程表锁异常".to_string())?;
            if let Some(c) = procs.get_mut(name) {
                if let Ok(None) = c.try_wait() {
                    return Err("该实例已经在运行".into());
                }
            }
            procs.remove(name);
        }
        check_avd_owner(&sdk, name)?;
        avd::refresh_index(&sdk, name)?;
        let mut cmd = crate::host::background(&sdk.emulator);
        cmd.args([
            "-avd", name, "-no-window", "-no-audio", "-no-boot-anim",
            "-gpu", &avd::gpu_arg(&sdk, name),
        ]);
        if let Some(dir) = avd::images::external_dir(&sdk, name)? {
            cmd.arg("-sysdir").arg(dir);
        }
        if cold || !matches!(avd::snapshot_health(&sdk, name), avd::SnapshotHealth::Ok) {
            cmd.arg("-no-snapshot-load");
        }
        if avd::selinux_permissive(&sdk, name) {
            cmd.args(["-selinux", "permissive"]);
        }
        cmd.env("ANDROID_SDK_ROOT", &sdk.root)
            .env("ANDROID_HOME", &sdk.root)
            .env("ANDROID_EMULATOR_WAIT_TIME_BEFORE_KILL", "90")
        .env("ANDROID_AVD_HOME", &sdk.avd_home)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let child = cmd.spawn().map_err(|e| format!("启动模拟器失败: {e}"))?;
        if let Ok(mut procs) = self.procs.lock() {
            procs.insert(name.to_string(), child);
        }
        Ok(serde_json::json!({ "ok": true, "note": if cold { "已冷启动" } else { "已启动" } }))
    }

    fn avd_stop(&self, name: &str) -> Result<serde_json::Value, String> {
        let _operation = avd::snapshots::Guard::take(name)?;
        let sdk = avd::find_sdk()?;
        let serial = avd::list_devices(&sdk)?.into_iter()
            .find(|d| d.avd == name && d.state == "device")
            .map(|d| d.serial).ok_or("实例尚未上线，暂无法安全停止")?;
        {
            let s = &serial;
            if let Ok(mut g) = self.streams.lock() {
                if let Some(ss) = g.remove(s) {
                    ss.stop.store(true, Ordering::Relaxed);
                }
            }
            if avd::is_wireless_serial(s) {
                avd::disconnect_remote(&sdk.adb, s);
            } else if s.starts_with("emulator-") {
                request_avd_stop(&sdk.adb, name, s)?;
            }
        }
        if let Some(child) = self.procs.lock().unwrap().remove(name) {
            let name = name.to_owned();
            std::thread::spawn(move || {
                let _hold = _operation;
                wait_for_snapshot(vec![(name,child)], Some(&sdk));
            });
        }
        Ok(serde_json::json!({ "ok": true }))
    }
}

impl RealDevice {
    /// 查询设备实际分辨率。scrcpy control 协议要这个值，不能用视频帧尺寸。
    /// `wm size` 输出形如 "Physical size: 1080x2400"。
    fn launchers(&self)->Result<Vec<(String,String)>,String>{
        let reply=ui::act(&self.adb,&self.serial,0,"apps",0,serde_json::json!({}))?;
        if !reply.ok{return Err("请启用新版感知助手，或直接传入包名".into());}
        serde_json::from_str(&reply.detail).map_err(|_|"应用列表格式无效".into())
    }

    fn resolve_app(&self,name:&str)->Result<String,String>{
        if debug::is_valid_pkg(name)||name=="android"{return Ok(name.to_owned());}
        debug::resolve_label(self.launchers()?,name)
    }

    fn screen_size(&self) -> Result<(u16, u16), String> {
        let out = ui::Budget::default().cap(1200).output(
            crate::host::background(&self.adb).args(["-s", &self.serial, "shell", "wm size"]));
        if let Ok(o) = out {
            let txt = String::from_utf8_lossy(&o);
            // 优先取 Override size，其次 Physical size
            for key in ["Override size:", "Physical size:"] {
                if let Some(pos) = txt.find(key) {
                    let rest = txt[pos + key.len()..].trim();
                    let spec = rest.split_whitespace().next().unwrap_or("");
                    if let Some((w, h)) = spec.split_once('x') {
                        if let (Ok(w), Ok(h)) = (w.trim().parse::<u16>(), h.trim().parse::<u16>()) {
                            if w > 0 && h > 0 { return Ok((w, h)); }
                        }
                    }
                }
            }
        }
        Err("无法确认屏幕分辨率，已取消手势".into())
    }
}

/// 把 adb 的安装失败码翻译成"人话 + 下一步"。
///
/// 原样返回的话，模型会反复重试同一个装不上的包（实测过：装 B站失败后它跑去设置页翻了 5 步）。
/// 这些码含义固定，直接给出结论比让它自己猜划算。
/// 解析 `wm size` 里的 `1920x1080`。
fn parse_size(v: &str) -> Option<(u32, u32)> {
    let v = v.trim();
    let (w, h) = v.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

pub(crate) fn explain_install_error(raw: &str) -> String {
    let hint: &str = if raw.contains("NO_MATCHING_ABIS") {
        "这个 apk 里的原生库架构和模拟器不匹配（常见：apk 只有 ARM 或 32 位 x86 库，而镜像是 64 位 x86_64）。\
换包没用，得换镜像或换设备；也可以找带 x86_64 库的版本"
    } else if raw.contains("INSUFFICIENT_STORAGE") {
        "设备空间不够。可以清缓存、卸载别的应用，或者把 AVD 的 data 分区调大"
    } else if raw.contains("SIGNATURE") || raw.contains("UPDATE_INCOMPATIBLE") {
        "和已装的同名应用签名冲突。先卸载旧版本再装"
    } else if raw.contains("PARSE_FAILED") || raw.contains("INVALID_APK") {
        "安装包本身有问题（可能下载不完整或不是合法 apk）。删掉重新下载"
    } else if raw.contains("OLDER_SDK") || raw.contains("NEWER_SDK") || raw.contains("SDK_DOWNGRADE") {
        "这个 apk 要求的 Android 版本和设备不匹配"
    } else if raw.contains("USER_RESTRICTED") {
        "安装被系统策略拦住了（有些镜像/企业配置会限制侧载）"
    } else if raw.contains("INSTALL_FAILED_TEST_ONLY") {
        "这是测试版 apk，adb 需要加 -t 才能装"
    } else {
        ""
    };
    if hint.is_empty() {
        raw.to_string()
    } else {
        format!("{raw}\n\n说明：{hint}")
    }
}

/// 解析本地 APK（ZIP）中央目录，统计 `lib/<abi>/*.so` 各自的数量（纯 std，不依赖额外 crate）。
/// 只读文件尾部的 EOCD 与中央目录，即使 200MB 的 APK 也只需 <1ms。
pub(crate) fn apk_abi_counts(path: &std::path::Path) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    visit_zip_entries(path, |name| {
        if let Some(rest) = name.strip_prefix("lib/") {
            if let Some((abi, file)) = rest.split_once('/') {
                if !abi.is_empty() && !file.contains('/') && file.ends_with(".so") {
                    *counts.entry(abi.to_string()).or_insert(0) += 1;
                }
            }
        }
    });
    counts
}

/// 下载识别与 ABI 分析共用有界的 ZIP 中央目录扫描，不解压文件。
fn visit_zip_entries(path: &std::path::Path, mut visit: impl FnMut(&str)) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    if len < 22 {
        return false;
    }
    let tail_len = len.min(65557) as usize;
    if f.seek(SeekFrom::Start(len - tail_len as u64)).is_err() {
        return false;
    }
    let mut tail = vec![0u8; tail_len];
    if f.read_exact(&mut tail).is_err() {
        return false;
    }
    // 从后往前找 EOCD 魔数 PK\x05\x06
    let mut eocd_pos = None;
    let mut i = tail_len.saturating_sub(22);
    loop {
        if tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_pos = Some(i);
                break;
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    let Some(ep) = eocd_pos else {
        return false;
    };
    let cd_size = u32::from_le_bytes([tail[ep + 12], tail[ep + 13], tail[ep + 14], tail[ep + 15]]) as usize;
    let cd_offset = u32::from_le_bytes([tail[ep + 16], tail[ep + 17], tail[ep + 18], tail[ep + 19]]) as u64;
    // 防异常大头占爆内存
    if cd_size == 0 || cd_size > 16 * 1024 * 1024 || cd_offset + cd_size as u64 > len {
        return false;
    }
    if f.seek(SeekFrom::Start(cd_offset)).is_err() {
        return false;
    }
    let mut cd = vec![0u8; cd_size];
    if f.read_exact(&mut cd).is_err() {
        return false;
    }
    let mut p = 0usize;
    while p + 46 <= cd.len() {
        if cd[p..p + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return false;
        }
        let nlen = u16::from_le_bytes([cd[p + 28], cd[p + 29]]) as usize;
        let elen = u16::from_le_bytes([cd[p + 30], cd[p + 31]]) as usize;
        let clen = u16::from_le_bytes([cd[p + 32], cd[p + 33]]) as usize;
        let name_start = p + 46;
        let name_end = name_start.saturating_add(nlen);
        if name_end > cd.len() {
            break;
        }
        if let Ok(name) = std::str::from_utf8(&cd[name_start..name_end]) {
            visit(name);
        }
        p = name_end.saturating_add(elen).saturating_add(clen);
    }
    p == cd.len()
}

/// 检测「残缺 x86 壳库」陷阱：
/// 许多国内通用 APK（如 B 站）在 `lib/x86/` 里只留了几个旧库（如 4 个 .so），完整库全在 `lib/armeabi-v7a/`（81 个 .so）；
/// 在带 ARM 转译（libndk_translation / libhoudini）的 x86_64 模拟器/Redroid 上，
/// Android 默认按 x86 优先安装会缺几十个 .so 直接启动闪退。此时自动改用 `--abi <arm>` 可正常跑通。
pub(crate) fn pick_install_abi(
    device_abis: &[String],
    apk_abis: &std::collections::BTreeMap<String, usize>,
) -> Option<(String, String)> {
    let has_dev = |a: &str| device_abis.iter().any(|x| x.eq_ignore_ascii_case(a));
    let best_x86 = ["x86_64", "x86"]
        .into_iter()
        .find(|a| has_dev(a) && apk_abis.get(*a).copied().unwrap_or(0) > 0)?;
    let best_arm = ["arm64-v8a", "armeabi-v7a"]
        .into_iter()
        .find(|a| has_dev(a) && apk_abis.get(*a).copied().unwrap_or(0) > 0)?;
    let x86_cnt = apk_abis.get(best_x86).copied().unwrap_or(0);
    let arm_cnt = apk_abis.get(best_arm).copied().unwrap_or(0);
    if x86_cnt > 0 && arm_cnt >= x86_cnt * 2 && arm_cnt.saturating_sub(x86_cnt) >= 4 {
        Some((
            best_arm.to_string(),
            format!(
                "检测到包内 {best_x86} 仅 {x86_cnt} 个 .so、{best_arm} 有 {arm_cnt} 个 .so，\
                 已自动按 --abi {best_arm} 安装避免残缺 x86 库闪退"
            ),
        ))
    } else {
        None
    }
}

/// 从 `cmd package resolve-activity --brief <pkg>` 输出中提取 `pkg/activity` 组件名。
fn parse_resolved_component(raw: &str) -> Option<String> {
    for line in raw.lines().rev() {
        let l = line.trim();
        if l.is_empty() || l.contains(' ') || l.contains("No activity") || l.contains("Error") {
            continue;
        }
        if let Some((p, a)) = l.split_once('/') {
            if !p.is_empty() && !a.is_empty() && p.contains('.') {
                return Some(l.to_string());
            }
        }
    }
    None
}

// 主通道和备用通道共用转换，直接移交节点，避免每次读屏再复制一整棵树。
fn into_screen(snap: ui::UiSnapshot) -> Result<runner::Screen, String> {
    let nodes = snap.nodes.into_iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(runner::Screen {
        seq: snap.seq,
        epoch: 0,
        stale: snap.stale,
        cache_age_ms: snap.cache_age_ms,
        truncated: snap.truncated,
        nodes,
    })
}

#[test]
fn helper_fields_reach_model_but_passwords_do_not(){
    let snapshot=ui::decode_snapshot("mock",1,0.,r#"{"ok":true,"nodes":[
        {"c":"SeekBar","long":true,"progress":35,"b":[0,10,100,40]},
        {"pwd":true,"edt":true,"t":"SECRET","d":"SECRET","b":[0,80,100,140]}
    ]}"#).unwrap();
    let screen=into_screen(snapshot).unwrap();
    let view=runner::format_screen(&screen.nodes);
    assert!(view.text.contains("可长按") && view.text.contains("35%") && view.items[1].password);
    assert!(!serde_json::to_string(&screen.nodes).unwrap().contains("SECRET"));
}

impl runner::Device for RealDevice {
    fn root_unavailable(&self) -> bool {
        access::probe(&self.adb, &self.serial).root == access::Root::Unavailable
    }

    fn screen(&self, fresh: bool, budget: ui::Budget) -> Result<runner::Screen, String> {
        // 只有设备侧知道是否收到了界面变化事件，Logcat 仅用于状态展示。
        ui::fetch_within(&self.adb, &self.serial, fresh, budget).and_then(into_screen)
    }

    fn screen_fallback(&self, budget: ui::Budget) -> Result<runner::Screen, String> {
        ui::dump_within(&self.adb, &self.serial, budget).and_then(into_screen)
    }

    fn screenshot(&self, budget: ui::Budget) -> Result<Vec<u8>, String> {
        ui::screenshot(&self.adb, &self.serial, budget)
    }

    fn open_app(&self, target: &str) -> Result<(), String> {
        let target = target.trim();
        if target.contains("://") {
            // URL / deep link 走 VIEW Intent；注意 am start 找不到组件时退出码仍是 0，必须检查输出文本
            let out = crate::host::background(&self.adb)
                .args([
                    "-s",
                    &self.serial,
                    "shell",
                    "am",
                    "start",
                    "-a",
                    "android.intent.action.VIEW",
                    "-d",
                    &debug::shell_quote(target),
                ])
                .output()
                .map_err(|e| format!("am start 失败: {e}"))?;
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if !out.status.success()
                || text.contains("Error:")
                || text.contains("Exception")
                || text.contains("unable to resolve")
            {
                return Err(format!("打不开 {target}：{}", text.trim()));
            }
            return Ok(());
        }

        let resolved_name=self.resolve_app(target)?;
        let target=resolved_name.as_str();
        // 包名：先用 resolve-activity 查真正的 Launcher 主 Activity 再 am start -n，
        // 避免以前 am start -a VIEW -d <pkg> 静默报 Error 但退出码=0，也比 monkey 更稳
        let resolved = crate::host::background(&self.adb)
            .args([
                "-s",
                &self.serial,
                "shell",
                "cmd",
                "package",
                "resolve-activity",
                "--brief",
                target,
            ])
            .output()
            .ok()
            .and_then(|o| parse_resolved_component(&String::from_utf8_lossy(&o.stdout)));

        if let Some(comp) = resolved {
            let out = crate::host::background(&self.adb)
                .args(["-s", &self.serial, "shell", "am", "start", "-n", &comp])
                .output()
                .map_err(|e| format!("am start 失败: {e}"))?;
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if out.status.success() && !text.contains("Error:") && !text.contains("Exception") {
                return Ok(());
            }
        }

        // 兜底走 monkey LAUNCHER 类别
        let out2 = crate::host::background(&self.adb)
            .args([
                "-s",
                &self.serial,
                "shell",
                "monkey",
                "-p",
                target,
                "-c",
                "android.intent.category.LAUNCHER",
                "1",
            ])
            .output()
            .map_err(|e| format!("monkey 失败: {e}"))?;
        let text2 = format!(
            "{}{}",
            String::from_utf8_lossy(&out2.stdout),
            String::from_utf8_lossy(&out2.stderr)
        );
        if out2.status.success()
            && text2.contains("Events injected: 1")
            && !text2.contains("No activities found")
        {
            Ok(())
        } else {
            Err(format!("打不开 {target}：{}", text2.trim()))
        }
    }

    fn open_settings(&self, page: &str) -> Result<(), String> {
        // 页面 → action 的映射放在 runner 里，和工具 schema 一起被测
        let action = runner::settings_action(page).ok_or_else(|| {
            format!(
                "不认识的设置页「{page}」。可用：settings / wifi / bluetooth / display / sound / battery / location"
            )
        })?;

        let out = crate::host::background(&self.adb)
            .args(["-s", &self.serial, "shell", "am", "start", "-a", action])
            .output()
            .map_err(|e| format!("am start 失败: {e}"))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // am start 在解析不到 Activity 时退出码仍是 0，只能看输出里的 Error
        if !out.status.success() || text.contains("Error") || text.contains("Exception") {
            return Err(format!("跳转 {page} 失败：{}", text.trim()));
        }
        Ok(())
    }

    fn act(
        &self,
        seq: u64,
        op: &str,
        node_ref: usize,
        extra: serde_json::Value,
    ) -> Result<(bool, String), String> {
        if matches!(op,"pinch"|"progress") && access::probe(&self.adb,&self.serial).version_code.is_some_and(|v|v<3) {
            return if op=="progress" {Ok((false,"bad-op".into()))} else {Err("双指缩放需要 Helper 1.2，请在感知面板更新".into())};
        }
        let r = ui::act(&self.adb, &self.serial, seq, op, node_ref, extra)?;
        Ok((r.ok, r.detail))
    }

    fn trace_touch(&self, points:&[[i64;2]], (dw,dh):(u32,u32), hold:u64, ms:u64, cancel:&AtomicBool)->Result<bool,String>{
        if std::env::var("QGENIE_INPUT").is_ok_and(|v|v.eq_ignore_ascii_case("adb")){return Ok(false);}
        let (id,tx,w,h)={
            let streams=self.streams.lock().map_err(|_|"投屏状态不可用")?;
            let Some(s)=streams.get(&self.serial).filter(|s|s.accepts(s.id)) else{return Ok(false)};
            let (Some(tx),Some(meta))=(&s.ctrl_tx,&s.meta) else{return Ok(false)};
            (s.id,tx.clone(),meta.width as u16,meta.height as u16)
        };
        if points.len()<2||dw==0||dh==0||w==0||h==0{return Err("手势或屏幕尺寸无效".into());}
        if (w as f64*dh as f64/(h as f64*dw as f64)-1.).abs()>0.03{return Ok(false);}
        let send=|action,[x,y]:[i64;2]|{
            tx.send(CtrlMsg::Touch{action,x:(x*w as i64/dw as i64) as i32,
                y:(y*h as i64/dh as i64) as i32,w,h}).map_err(|_|"投屏控制已断开".to_string())
        };
        let check=||{
            if cancel.load(Ordering::Relaxed){return Err("手势已取消".to_string());}
            if !self.streams.lock().ok().is_some_and(|g|g.get(&self.serial).is_some_and(|s|
                s.accepts(id)&&s.meta.as_ref().is_some_and(|m|(m.width as u16,m.height as u16)==(w,h)))){
                return Err("投屏已切换或尺寸改变，手势已取消".to_string());
            }
            Ok(())
        };
        let mut pos=points[0];
        check()?;
        send(0,pos)?;
        let result=(||{
            let start=std::time::Instant::now();
            let until=|deadline:u64|loop{
                check()?;
                let left=deadline.saturating_sub(start.elapsed().as_millis() as u64);
                if left==0{return Ok::<_,String>(());}
                std::thread::sleep(std::time::Duration::from_millis(left.min(16)));
            };
            until(hold)?;
            if ms>0 {
                let n=points.len() as u64-1;
                let ticks=(ms/16/n).max(1);
                for (i,pair) in points.windows(2).enumerate(){
                    for t in 1..=ticks {
                        until(hold+ms*(i as u64*ticks+t)/(n*ticks))?;
                        for k in 0..2{pos[k]=pair[0][k]+(pair[1][k]-pair[0][k])*t as i64/ticks as i64;}
                        send(2,pos)?;
                    }
                }
            }
            check()?;
            send(1,pos)
        })();
        if result.is_err(){let _=send(3,pos);}
        result.map(|_|true)
    }

    fn tap(&self, x: i32, y: i32) -> Result<(), String> {
        // 坐标域：control 通道只认**视频帧**坐标，不认设备坐标。
        //
        // 这是「control 点击毫无反应」的真正原因（spike/tap_ab.py 实测，1080×2400 设备
        // 推流到 486×1080，点桌面 Chrome 图标 663,1970）：
        //   adb input tap 663,1970            → 打开 Chrome  ✅
        //   control 发 298,886（帧坐标）        → 打开 Chrome  ✅
        //   control 发 663,1970（设备坐标）     → 停在桌面     ❌
        // 消息里的 w/h 字段不参与缩放，纯装饰。所以必须自己做这个换算，
        // 和前端手动点击（framePoint 用画布尺寸换算）走同一个坐标空间。
        //
        // QGENIE_INPUT=adb 是逃生开关：怀疑 control 通道时强制走 adb。
        let force_adb = std::env::var("QGENIE_INPUT")
            .map(|v| v.eq_ignore_ascii_case("adb"))
            .unwrap_or(false);
        if !force_adb {
            if let Ok(g) = self.streams.lock() {
                if let Some(sess) = g.get(&self.serial) {
                    if let (Some(tx), Some(meta)) = (sess.ctrl_tx.as_ref(), sess.meta.as_ref()) {
                        let (fw, fh) = (meta.width as i32, meta.height as i32);
                        let (dw, dh) = self.screen_size()?;
                        let (fx, fy) = if fw > 0 && fh > 0 && dw > 0 && dh > 0 {
                            let sx = x as i64 * fw as i64 / dw as i64;
                            let sy = y as i64 * fh as i64 / dh as i64;
                            (sx.clamp(0, fw as i64 - 1) as i32, sy.clamp(0, fh as i64 - 1) as i32)
                        } else {
                            (x, y)
                        };
                        tx.send(CtrlMsg::Touch { action: 0, x: fx, y: fy, w: fw as u16, h: fh as u16 })
                            .map_err(|_| "输入队列已关闭".to_string())?;
                        std::thread::sleep(std::time::Duration::from_millis(60));
                        tx.send(CtrlMsg::Touch { action: 1, x: fx, y: fy, w: fw as u16, h: fh as u16 })
                            .map_err(|_| "输入队列已关闭".to_string())?;
                        return Ok(());
                    }
                }
            }
        }

        // 没有推流（或显式要求）时走 adb input。实测模拟器上偶发不响应，重试一次。
        for attempt in 0..2 {
            let out = crate::host::background(&self.adb)
                .args(["-s", &self.serial, "shell", &format!("input tap {x} {y}")])
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                return Ok(());
            }
            if attempt == 0 {
                std::thread::sleep(std::time::Duration::from_millis(120));
            } else {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
        }
        Ok(())
    }

    fn scroll(&self, v: i16) -> Result<(), String> {
        // 用屏幕中心的垂直滑动模拟滚动；dy 的正负决定方向。
        // 中心点不能用硬编码的 540/1200——那只对 1080×2400 成立，
        // 换个分辨率（720p / Pixel 9 Pro）就会滑到屏幕外。
        let (w, h) = self.screen_size()?;
        let cx = w as i32 / 2;
        let span = (h as i32 / 4).max(60);
        let cy = h as i32 / 2;
        let dy = if v > 0 { -span } else { span };
        ui::Budget::default().cap(3000).output(crate::host::background(&self.adb).args([
            "-s", &self.serial, "shell", &format!("input swipe {cx} {cy} {cx} {} 250", cy + dy),
        ]))?;
        Ok(())
    }

    fn key(&self, code: &str) -> Result<(), String> {
        let out = crate::host::background(&self.adb)
            .args(["-s", &self.serial, "shell", &format!("input keyevent {code}")])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    }

    fn activity_within(&self, budget: ui::Budget) -> Result<String, String> {
        let budget = budget.cap(1500);
        for cmd in ["dumpsys activity activities", "dumpsys window displays"] {
            let out = budget.output(crate::host::background(&self.adb).args(["-s", &self.serial, "shell", cmd]))?;
            if let Some(act) = parse_resumed_activity(&String::from_utf8_lossy(&out).replace('\r', "")) {
                return Ok(act);
            }
        }
        Ok(String::new())
    }

    /// 查设备状态，给模型做「我到底做成了没有」的验证。
    ///
    /// 为什么需要：实测它下载夸克成功了（188MB 的 APK 就在 /sdcard/Download/），
    /// 但页面上「看起来没变化」，于是它report「没下成」。有了这个动作，
    /// 它能自己去看下载目录、看前台 Activity、看包是否装上，而不是靠猜。
    /// 查应用入口（启动 Activity / scheme / 网页链接）
    fn app_info(&self, pkg: &str) -> Result<String, String> {
        let package=self.resolve_app(pkg)?;
        let mut text=debug::app_info(&self.adb,&self.serial,&package)?;
        if package.starts_with("dev.qgenie.a"){
            match debug::installed_build(&self.adb,&self.serial,&package){
                Ok(v)=>text.push_str(&format!("\n已安装 APK 摘要与本地版本匹配结果：{v}")),
                Err(e)=>text.push_str(&format!("\n安装版本未核实：{e}")),
            }
        }
        Ok(text)
    }

    /// 读日志：调试闪退/异常的第一入口
    fn logs(&self, pattern: Option<&str>, level: Option<char>, limit: usize) -> Result<String, String> {
        self.logs_ex(pattern, None, level, limit, None)
    }

    fn log_window(&self,a:&serde_json::Value,since:Option<std::time::Duration>,crash:bool)->Result<String,String>{
        let pkg=a["pkg"].as_str();
        if crash{return debug::recent_crash(&self.adb,&self.serial,a["kind"].as_str().unwrap_or("all"),pkg,since);}
        debug::timed_logs(&self.adb,&self.serial,&debug::LogQuery{
            pattern:a["pattern"].as_str().map(str::to_owned),pkg:pkg.map(str::to_owned),
            level:a["level"].as_str().and_then(|s|s.chars().next()),limit:a["limit"].as_u64().unwrap_or(200)as usize,
            buffer:a["buffer"].as_str().map(str::to_owned)
        },since)
    }
    fn logs_ex(
        &self,
        pattern: Option<&str>,
        pkg: Option<&str>,
        level: Option<char>,
        limit: usize,
        buffer: Option<&str>,
    ) -> Result<String, String> {
        debug::logcat(
            &self.adb,
            &self.serial,
            &debug::LogQuery {
                pattern: pattern.map(|p| p.to_string()),
                pkg: pkg.map(|p| p.to_string()),
                level,
                limit,
                buffer: buffer.map(|b| b.to_string()),
            },
        )
    }

    /// 最近的崩溃 / ANR
    fn crash(&self) -> Result<String, String> {
        debug::crash(&self.adb, &self.serial)
    }

    fn crash_ex(&self, kind: &str) -> Result<String, String> {
        debug::crash_ex(&self.adb, &self.serial, kind)
    }

    fn inspect_apk(&self, local: &std::path::Path) -> Result<String, String> {
        debug::inspect_apk(&self.adb, &self.serial, &self.sdk_root, local)
    }

    fn device_fs(
        &self,
        action: &str,
        device_path: &str,
        workspace_rel: Option<&str>,
        content: Option<&str>,
        dest_path: Option<&str>,
    ) -> Result<String, String> {
        debug::device_fs(
            &self.adb,
            &self.serial,
            action,
            device_path,
            workspace_rel,
            content,
            dest_path,
        )
    }

    fn device_shell(&self, cmd: &str, as_root: bool) -> Result<(i32, String), String> {
        self.shell_with_timeout(cmd,as_root,30)
    }

    fn shell_with_timeout(&self,cmd:&str,as_root:bool,seconds:u64)->Result<(i32,String),String>{
        debug::device_shell(&self.adb, &self.serial, cmd, as_root,seconds)
    }

    fn emu_ctl(&self, cmd: &str) -> Result<String, String> {
        debug::emu_ctl(&self.adb, &self.serial, cmd)
    }

    /// 把宿主上的 apk 装进设备。
    /// 用 `install -r`：已装过就覆盖升级，不会因为「已存在」失败；
    /// 安装前自动检测「残缺 x86 壳库 vs 完整 ARM 库」，避免装完启动秒闪退。
    fn install_apk(&self, local: &str) -> Result<String, String> {
        self.install_timed(local, &mut install::Timing::default())
    }

    fn install_timed(&self, local: &str, timing: &mut install::Timing) -> Result<String, String> {
        let mut msg=install::install(&self.adb, &self.serial, local, timing)?;
        if let Some((pkg,version))=debug::apk_identity(&self.sdk_root,local){
            msg.push_str(&format!("\n安装包：{pkg} 版本 {version}，未自动启动。"));
        }
        Ok(msg)
    }

    fn probe(&self, kind: &str, arg: &str, budget: ui::Budget) -> Result<String, String> {
        let run = |cmd: &str| -> Result<String, String> {
            let out = budget.output(crate::host::background(&self.adb).args(["-s", &self.serial, "shell", cmd]))?;
            Ok(String::from_utf8_lossy(&out).replace('\r', ""))
        };
        match kind {
            "installed" | "gone" => {
                if !debug::is_valid_pkg(arg) {
                    return Err("请提供完整包名".into());
                }
                let text = run(&format!("pm list packages {arg}"))?;
                runner::package_state(kind, arg, &text)
            }
            "activity" => self.activity_within(budget),
            "file" => {
                // 挡住 shell 注入字符；允许普通路径与单层通配符 *（如 Download/*.apk）
                if arg
                    .chars()
                    .any(|c| matches!(c, '\'' | '"' | ';' | '|' | '&' | '$' | '`' | '\n' | '\r'))
                {
                    return Err("文件路径包含非法字符".into());
                }
                // 模型可能给 "Download/x.apk"、"Download/*.apk"、"Download/" 或完整路径
                let path = if arg.starts_with('/') {
                    arg.to_string()
                } else {
                    format!("/sdcard/{}", arg)
                };
                if path.ends_with('/') || path.contains('*') {
                    // 目录或通配：找最新修改的非临时文件，返回 "文件名:字节数"，
                    // 两次采样文件名与字节数都一致才算写完。
                    let glob = if path.ends_with('/') {
                        format!("{path}*")
                    } else {
                        path
                    };
                    let cmd = format!(
                        "for f in $(ls -t {glob} 2>/dev/null); do [ -f \"$f\" ] || continue; \
                         case \"$f\" in *.crdownload|*.part|*.tmp|*.download|*.!ut) continue;; esac; \
                         sz=$(stat -c '%s' \"$f\" 2>/dev/null); echo \"${{f##*/}}:$sz\"; break; done"
                    );
                    let t = run(&cmd)?;
                    let line = t.trim();
                    let ok = line
                        .split_once(':')
                        .map(|(nm, sz)| !nm.is_empty() && !sz.is_empty() && sz.chars().all(|c| c.is_ascii_digit()))
                        .unwrap_or(false);
                    Ok(if ok { line.to_string() } else { "-".into() })
                } else {
                    let t = run(&format!("stat -c '%s' '{}' 2>/dev/null || echo -", path))?;
                    let n = t.trim();
                    let numeric = !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
                    Ok(if numeric { n.to_string() } else { "-".into() })
                }
            }
            other => Err(format!("不支持的探针 {other}")),
        }
    }

    fn query(&self, what: &str, pkg: &str) -> Result<String, String> {
        let run = |cmd: &str| -> Result<String, String> {
            let out = crate::host::background(&self.adb)
                .args(["-s", &self.serial, "shell", cmd])
                .output()
                .map_err(|e| e.to_string())?;
            Ok(String::from_utf8_lossy(&out.stdout).replace('\r', ""))
        };
        match what {
            "downloads" => {
                // 按修改时间倒序，取最近 10 条。有文件就是下载成功了。
                let txt = run("ls -lt /sdcard/Download/ 2>/dev/null | head -11")?;
                let body = txt.trim();
                if body.is_empty() || !body.contains(char::is_alphabetic) {
                    return Ok("下载目录是空的（或者读不到）。".into());
                }
                Ok(format!("下载目录最近的文件：\n{body}"))
            }
            "activity" => {
                let a = self.current_activity().unwrap_or_default();
                if a.is_empty() {
                    Ok("读不到前台 Activity（可能停在系统弹窗或锁屏）。".into())
                } else {
                    Ok(format!("当前前台：{a}"))
                }
            }
            "apps" => {
                /* 列已安装应用（包名）。`pkg` 只当过滤词。
                   和 installed 的分工：installed 回答「这一个装了没有」，
                   apps 回答「都有哪些」——模型不知道模拟器里有什么时用这个，
                   省掉「猜包名 → 打不开 → 再猜」的循环。 */
                let q = pkg.trim().to_lowercase();
                /* 没给过滤词时只列第三方应用。
                   全量 `pm list packages` 在这台镜像是 248 个（系统应用占绝大多数），
                   一次塞进上下文要上千 token，而且模型真正要找的「装没装某个 App」
                   几乎都在第三方里。要看系统应用就给 pkg 关键词。 */
                let (scope, txt) = if q.is_empty() {
                    ("第三方应用", run("pm list packages -3 2>/dev/null")?)
                } else {
                    ("全部应用", run("pm list packages 2>/dev/null")?)
                };
                let labels:std::collections::HashMap<String,String>=self.launchers().unwrap_or_default().into_iter().map(|(label,pkg)|(pkg,label)).collect();
                let mut list: Vec<String> = txt
                    .lines()
                    .filter_map(|l| l.trim().strip_prefix("package:").map(|s| s.to_string()))
                    .map(|p| labels.get(&p).map(|s|format!("{s} · {p}")).unwrap_or(p))
                    .filter(|p| q.is_empty() || p.to_lowercase().contains(&q))
                    .collect();
                list.sort();
                list.dedup();
                if list.is_empty() {
                    return Ok(if q.is_empty() {
                        format!(
                            "这台设备没装{scope}（只有系统应用）。要找系统应用请给 pkg 关键词，比如 pkg=settings"
                        )
                    } else {
                        format!("没有匹配「{q}」的包。")
                    });
                }
                // 上限 60 条：即便带过滤词命中的也通常没这么多
                const LIMIT: usize = 60;
                let total = list.len();
                let body = list.iter().take(LIMIT).cloned().collect::<Vec<_>>().join("\n");
                if total > LIMIT {
                    Ok(format!("{scope} {total} 个（只列前 {LIMIT} 个，用 pkg 过滤更准）：\n{body}"))
                } else {
                    Ok(format!("{scope} {total} 个：\n{body}"))
                }
            }
            "installed" => {
                let p = pkg.trim();
                if p.is_empty() {
                    return Err("installed 需要 pkg 参数".into());
                }
                let txt=run("pm list packages")?;
                let lower=p.to_lowercase();
                let hits: Vec<&str> = txt
                    .lines().filter(|s|s.to_lowercase().contains(&lower))
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect();
                if hits.is_empty() {
                    Ok(format!("没有找到包含「{p}」的已安装包。"))
                } else {
                    Ok(format!("找到这些已安装的包：\n{}", hits.join("\n")))
                }
            }
            "clipboard" => {
                // 不同 Android 版本命令不同，尽力而为
                let txt = run("cmd clipboard get 2>/dev/null || service call clipboard 2 s16 '' 2>/dev/null")?;
                let t = txt.trim();
                if t.is_empty() {
                    Ok("剪贴板是空的（或者这个系统不允许读）。".into())
                } else {
                    Ok(format!("剪贴板内容：{}\n{}", &t[..t.len().min(300)], ""))
                }
            }
            other => Err(format!(
                "不支持的 what「{other}」。可用：apps / downloads / activity / installed / clipboard"
            )),
        }
    }
}

/// 起一个 Agent 任务。立即返回，实际执行在后台线程。
#[tauri::command]
async fn agent_run(
    app: AppHandle,
    state: State<'_, AppState>,
    avd: String,
    serial: String,
    goal: String,
    apk_base: Option<String>,
    apk_image: Option<String>,
    web_client: Option<bool>,
    // 随消息一起发过来的本地文件路径（前端拖进来的）
    files: Option<Vec<String>>,
) -> Result<u64, String> {
    // avd 是会话的键（对话跟着「哪台模拟器」走），serial 是这次实际跑在哪个端口。
    // 两者都要：前者决定读写哪份历史，后者决定 adb 打给谁。
    let _operation = avd::snapshots::Guard::take(&avd)?;
    let agent = state.agent_rt(&avd);
    if agent.is_running() {
        return Err("这个实例已经有一个任务在跑，先打断它".into());
    }
    let desktop=web_client!=Some(true);
    providers::validate_request(&goal,desktop,apk_base.as_deref(),apk_image.as_deref(),files.as_ref().is_some_and(|f|!f.is_empty()))?;
    let cfg = agent::load();
    let m = cfg
        .active()
        .ok_or("没有配置当前模型，请先在设置里添加并选中一个")?;
    if m.api_key.trim().is_empty() {
        return Err("当前模型没有 API Key".into());
    }
    let sdk = checked_device(&state, &avd, &serial)?;
    let (adb, sdk_root) = (sdk.adb, sdk.root);

    // 兜底归档：正常情况下上一轮在它跑完那一刻就归档好了（Runtime::settle_turn），
    // 这里一般是空操作。真正会用到的是「重启后从日志恢复出一轮没跑完的」——
    // 那一轮没有日志句柄，settle_turn 不会碰它，只能在这里补归。
    agent.archive_current();

    /* 随消息带来的文件：先复制进工作区（工具只认工作区里的相对路径），
       再拼一段"这些文件是什么、该用哪个工具"给模型。
       会话里存的 goal 保持用户原话——气泡里不该出现这段说明。 */
    let mut goal_for_model = goal.clone();
    let files = files.unwrap_or_default();
    // 气泡里要显示"发了哪些文件"，只留名字（路径是本机的，存进历史没意义）
    let mut sent_names: Vec<String> = Vec::new();
    if !files.is_empty() {
        let mut lines = String::new();
        for f in &files {
            match crate::host::import_file(f) {
                Ok((name, size)) => {
                    sent_names.push(name.clone());
                    lines.push_str(&format!(
                        "- {name}（{}）→ {}\n",
                        crate::host::human_size(size),
                        crate::host::file_hint(&name)
                    ));
                }
                Err(e) => {
                    lines.push_str(&format!("- {} 没导进来：{e}\n", f));
                }
            }
        }
        if !lines.is_empty() {
            goal_for_model.push_str(
                "\n\n【用户随这条消息发来的文件（已经放进工作区）】\n",
            );
            goal_for_model.push_str(&lines);
        }
    }

    let task_id = state.agent_epoch.fetch_add(1, Ordering::Relaxed);
    let cancel = Arc::new(AtomicBool::new(false));
    // 重置会话（只重置这个实例自己的）。此时当前轮已经清空，直接填新目标。
    {
        let mut s = agent.session.lock().unwrap();
        s.task_id = task_id;
        s.prompt_preview = None;
        s.device_serial = serial.clone();
        *agent.cancel.lock().unwrap() = Some(cancel.clone());
        s.goal = goal.clone();
        s.files = sent_names.clone();
        // key 必须写上：Session::default() 里它是空串，而前端
        // renderAgentSession 用 `if (!v.key) 全清并 return` 判空。
        // 少了这一行，指令一发出去会话就被当成「没有会话」整块清空。
        s.key = avd.clone();
        s.running = true;
        s.steps.clear();
        s.approval = None;
        s.finished = None;
        s.final_result = None;
        s.attachments.clear();
        s.total_ms = 0;
        s.live_thinking.clear();
        s.live_reply.clear();
        s.live_thinking_ms = 0;
        s.live_phase.clear();
        s.live_stream_id = 0;
    }
    // 开这一轮的会话日志。写不了（磁盘满、路径没权限）也不阻断任务——
    // 编辑历史固然重要，但不能因为记不下来就不让用户用。
    // 这一行同时写下了 turn_start，所以日志里每一轮都能独立解释「用户当时要干什么」。
    *agent.log.lock().unwrap() = store::SessionLog::open(&avd, &serial, &goal);

    *agent.approval_result.lock().unwrap() = None;
    *agent.ui.lock().unwrap() = Some(app.clone());
    agent.bump();

    let opts = runner::ModelOpts {
        base_url: m.base_url.clone(),
        model: m.model.clone(),
        api_key: m.api_key.clone(),
        protocol: llm::normalize_protocol(&m.protocol, &m.base_url),
        reasoning_effort: llm::normalize_reasoning_effort(&m.reasoning_effort),
    };
    // 四档权限 → 自动放行的最高风险等级。
    //   view      只放行 read（只读查询自动放行，操控/改动均需确认）
    //   workspace 放行到 navigate，device_mutate（含宿主机 run）及以上都拦（默认档）
    //   full      放行到 device_mutate，仅拦 destructive / outbound
    //   auto      放行全部风险等级，仍检查授权点击和安全限制
    let auto_below = match cfg.permission.as_str() {
        "view" => "read",
        "full" => "device_mutate",
        "auto" => "all",
        _ => "navigate",
    }
    .to_string();

    let run_opts = runner::RunOpts {
        // 轮次上限包含最后一次只读总结；重复操作由 runner 按调用和结果独立识别。
        max_steps: 40,
        long_task_limit: 200,
        desktop,
        providers:providers::enabled(desktop),
        reference_image:apk_image,
        initial_workspace:apk_base,
        model_id:m.id.clone(),
        automatic_output:m.max_output==0,
        auto_approve_below: auto_below,
        step_timeout_secs: cfg.effective_step_timeout().max(5),
        max_output: m.output_limit(),
        compact_percent: m.compact_percent,
        ctx_budget: m.ctx_budget as usize,
        detected_context: m.detected_context.map(|v| v as usize),
        persona: crate::agent::instance_notes(&avd),
        context_note: build_context_note(&avd,true),
        tree_fresh: cfg.tree_fresh,
        debug_mode: cfg.mode == "debug",
        dev_mode: cfg.dev_mode,
        epoch: task_id,
    };

    let streams = state.streams.clone();
    // 把已结束的历史轮次带进本轮上下文（P2）。
    // 必须在 spawn 之前拷出来：进线程后 session 锁不该再被长期持有。
    let prior = agent.snapshot().turns;
    // 在释放实例操作锁前取得设备租约，避免和快照恢复交错。
    let main_lease = crate::plugin_agent::ARBITER.acquire_main_agent(&serial);
    std::thread::spawn(move || agent.guard_worker(task_id, || {
        let _main_lease = main_lease;
        let mut run_opts = run_opts;
        if !cancel.load(Ordering::Relaxed) {
            let caps = access::probe(&adb, &serial);
            let note = caps.note(ui::health(&adb, &serial).map(|(ok, _)| ok));
            if !note.is_empty() {
                run_opts.context_note.push('\n');
                run_opts.context_note.push_str(&note);
            }
        }
        let dev = RealDevice { adb, sdk_root, serial, streams };
        runner::run(&agent, &dev, &opts, &run_opts, &goal_for_model, &prior, cancel);
    }));
    Ok(task_id)
}

/// 打断当前任务。按实例，避免打断别的实例的任务。
#[tauri::command]
async fn agent_cancel(state: State<'_, AppState>, avd: String, task_id: u64) -> Result<(), String> {
    let agent = state.agent_rt(&avd);
    let _task = agent.task(task_id)?;
    if let Some(c) = agent.cancel.lock().unwrap().as_ref() {
        c.store(true, Ordering::Relaxed);
    }
    /* 不要往 approval_result 里塞 Some(false)。
       审批等待循环本身就每 120ms 看一眼 cancel，会自己退出；
       而这里塞进去的值会一直留到**下一次**审批，让那张卡还没弹出来就被判成拒绝。 */
    Ok(())
}

/// 审批：allow=true 允许，false 拒绝。
#[tauri::command]
async fn agent_approve(
    state: State<'_, AppState>,
    avd: String,
    allow: bool,
    nonce: String,
    task_id: u64,
) -> Result<(), String> {
    state.agent_rt(&avd).submit_approval(task_id, &nonce, allow)
}

/// 保留当前对话，新建会话或恢复指定历史会话。
#[tauri::command]
async fn agent_clear(state: State<'_, AppState>, avd: String, task_id: u64, archive: Option<String>) -> Result<Option<String>, String> {
    let _operation = avd::snapshots::Guard::take(&avd)?;
    let agent = state.agent_rt(&avd);
    if agent.task(task_id)?.running {
        return Err("请等待任务结束或先打断，再切换会话".into());
    }
    agent.bump();
    *agent.log.lock().unwrap() = None;
    let (mut next,saved)=store::switch_session(&avd,archive.as_deref())?;
    let history=store::load_context(&avd).unwrap_or_else(||runner::seed_history_from_turns(&next.turns));
    let workspace=runner::extensions::restore(&avd,Some(&next));
    next.task_id=state.agent_epoch.fetch_add(1,Ordering::Relaxed);
    agent.restore_context(history);
    *agent.workspace.lock().unwrap()=workspace;
    *agent.approval_result.lock().unwrap() = None;
    *agent.cancel.lock().unwrap() = None;
    if let Ok(mut g)=PLUGIN_NOTES.lock(){g.retain(|n|n.avd!=avd);}
    agent.restore(next);
    Ok(saved)
}

/// 只读取已经存在的运行时，不打开历史、不创建新会话。
#[tauri::command]
fn agent_statuses(state: State<'_, AppState>) -> Vec<runner::AgentStatus> {
    state.agent.lock().unwrap().values().filter_map(|rt| rt.status()).collect()
}

/// 取当前会话状态（前端每 800ms 拉一次）。
// Developer inspection is desktop-only. Personal instructions never enter the step log.
#[tauri::command]
fn agent_prompt_preview(state: State<'_, AppState>, avd: String, task_id:u64) -> Result<String,String> {
    let agent=state.agent_rt(&avd);
    let s=agent.task(task_id)?;
    s.prompt_preview.as_deref().map(str::to_owned).ok_or_else(||"本任务没有可查看的提示词".into())
}

#[tauri::command]
async fn agent_state(
    state: State<'_, AppState>,
    avd: String,
) -> Result<serde_json::Value, String> {
    let agent = state.agent_rt(&avd);
    // 兜底补落盘：万一某个改状态的路径漏了 bump，轮询这一下也会把终态步骤补进日志。
    // 幂等且通常无事可做，代价是一次空的扫描。
    agent.flush_steps();
    // 先取版本，避免把旧快照标成新版本而漏掉最后一次刷新。
    let rev = agent.revision.load(Ordering::Relaxed);
    let s = agent.snapshot();
    let mut v = serde_json::to_value(&s).map_err(|e| e.to_string())?;
    v["usage"] = token_trace::session_usage(
        s.turns.iter().map(|t| t.detail.as_slice()).chain(std::iter::once(s.steps.as_slice())),
    );
    v["workspace"]=serde_json::json!(&*agent.workspace.lock().unwrap());
    if let Some(o) = v.as_object_mut() {
        o.insert("revision".into(), serde_json::json!(rev));
    }
    Ok(v)
}

#[tauri::command]
fn agent_workspace(state:State<'_,AppState>,avd:String,task_id:u64,project:Option<String>)->Result<Option<runner::extensions::Workspace>,String>{
    let _operation=avd::snapshots::Guard::take(&avd)?;
    let agent=state.agent_rt(&avd);
    if agent.task(task_id)?.running{return Err("请等待任务结束后再切换工作区".into())}
    if project.is_some()&&!plugin::workshop_enabled(){return Err("请先启用应用工坊".into())}
    let next=project.as_deref().map(providers::legacy_workspace).transpose()?;
    agent.bind_workspace(next.clone())?;
    agent.bump();
    Ok(next)
}

/// 归档只读，不创建实例运行时，也不把旧上下文合入当前会话。
#[tauri::command]
async fn agent_archives(avd: String) -> Result<Vec<store::ArchiveEntry>, String> {
    store::list_archives(&avd)
}

#[tauri::command]
async fn agent_archive_turns(avd: String, archive: String) -> Result<serde_json::Value, String> {
    let turns = store::archived_turns(&avd, &archive)?;
    serde_json::to_value(turns.as_ref()).map_err(|e| e.to_string())
}

/// 某一历史轮的步骤明细。用户展开那一轮的「操作过程」时才拉。
///
/// 为什么不让 `agent_state` 一起带：它是 800ms 一次的轮询，历史明细会让载荷
/// 随使用时间线性膨胀（实测 13 轮 332 步 = 73.8 KB，50 轮约 285 KB），
/// 而默认收起状态下这些数据一次都用不上。
#[tauri::command]
async fn agent_turn_detail(
    state: State<'_, AppState>,
    avd: String,
    index: usize,
    archive: Option<String>,
) -> Result<Vec<runner::Step>, String> {
    if let Some(id) = archive {
        return store::archived_turns(&avd, &id)?
            .get(index)
            .map(|turn| turn.detail.clone())
            .ok_or_else(|| "归档中没有这一轮".into());
    }
    let agent = state.agent_rt(&avd);
    // 锁只在这个块里活着：std 的 MutexGuard 不是 Send，别让它跨到 future 上
    let steps = {
        let s = agent
            .session
            .lock()
            .map_err(|_| "会话状态锁失败".to_string())?;
        s.turns
            .get(index)
            .map(|t| t.detail.clone())
            .ok_or_else(|| format!("没有第 {} 轮", index + 1))?
    };
    Ok(steps)
}

/// 回放某一轮时按需取某一步的控件树快照。
///
/// 当前轮的内存步骤直接带 `nodes`；历史轮从 JSONL 折回来时只带 `nodes_ref`，
/// 节点本体在 `sessions/<avd>/nodes/` 下。这个命令把两种情况统一成一个入口，
/// 界面不用知道"这一步是刚跑的还是从盘上读的"。
#[tauri::command]
async fn agent_step_nodes(
    state: State<'_, AppState>,
    avd: String,
    turn: usize,
    step: usize,
    archive: Option<String>,
) -> Result<Vec<serde_json::Value>, String> {
    if let Some(id) = archive {
        let turns = store::archived_turns(&avd, &id)?;
        let reference = turns.get(turn)
            .and_then(|t| t.detail.get(step))
            .and_then(|s| s.nodes_ref.as_deref())
            .ok_or("这一步没有控件树快照")?;
        return store::read_nodes(&avd, reference);
    }
    let agent = state.agent_rt(&avd);
    let (nodes, reference) = {
        let s = agent
            .session
            .lock()
            .map_err(|_| "会话状态锁失败".to_string())?;
        let t = s
            .turns
            .get(turn)
            .ok_or_else(|| format!("没有第 {} 轮", turn + 1))?;
        let st = t
            .detail
            .get(step)
            .ok_or_else(|| format!("第 {} 轮没有第 {} 步", turn + 1, step + 1))?;
        (st.nodes.clone(), st.nodes_ref.clone())
    };
    if let Some(n) = nodes {
        if !n.is_empty() {
            return Ok(n);
        }
    }
    let reference = reference.ok_or("这一步没有控件树快照（动作/校验步通常没有）")?;
    crate::store::read_nodes(&avd, &reference)
}

#[tauri::command]
async fn avd_snapshots(
    state: State<'_, AppState>, name: String, serial: String, action: String, target: String,
) -> Result<Vec<avd::snapshots::Entry>, String> {
    let sdk = state.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    let restore = action == "load";
    let device = serial.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        avd::snapshots::manage(&sdk, &name, &device, &action, &target)
    }).await.map_err(|e| e.to_string())?;
    if restore && result.is_ok() {
        if let Some(sdk)=state.sdk.lock().unwrap().as_ref(){access::forget(&sdk.adb,&serial);}
        ui::close_forwards(Some(&serial));
        stop_session(&state, &serial);
        state.ui.stop(&serial);
    }
    result
}

/// 列 AVD。`emulator -list-avds` 是 40ms 的子进程，同步命令会占主线程，故 async。
#[tauri::command]
async fn list_avds(state: State<'_, AppState>) -> Result<Vec<avd::AvdInfo>, String> {
    let g = state.sdk.lock().unwrap();
    let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
    avd::list_avds(sdk)
}

/// 列设备。现在走内存快照（常驻 track-devices），只在线程就绪前兜底一次，仍用 async 稳妥。
#[tauri::command]
async fn list_devices(state: State<'_, AppState>) -> Result<Vec<avd::DeviceInfo>, String> {
    let g = state.sdk.lock().unwrap();
    let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
    avd::list_devices(sdk)
}

/// 启动实例。
/// 同样改成 async：`spawn` 本身很快，但要先把 emulator.exe 拉起来（冷启动时
/// 进程创建 + 加载 DLL 会有数百毫秒抖动），放在主线程上会让窗口"顿一下"。
#[tauri::command]
async fn start_avd(
    state: State<'_, AppState>,
    name: String,
    cold: Option<bool>,
) -> Result<String, String> {
    let mut note = String::new();

    let _operation = avd::snapshots::Guard::take(&name)?;
    /* 先确认它没在跑，再动快照。
       顺序反过来的话，对一个正在运行的实例点启动会先把它的快照删掉，
       然后才返回「该实例已经在运行」——快照白丢一次。 */
    {
        let mut procs = state.procs.lock().unwrap();
        if let Some(c) = procs.get_mut(&name) {
            if let Ok(None) = c.try_wait() {
                return Err("该实例已经在运行".into());
            }
        }
        procs.remove(&name);
    }

    let (emu, root, avd_home, gpu, permissive, cold_boot, snapshot_missing, image_dir) = {
        let g = state.sdk.lock().unwrap();
        let sdk = g.as_ref().ok_or("未找到 Android SDK")?;

        check_avd_owner(sdk, &name)?;
        avd::refresh_index(sdk, &name)?;
        let image_dir = avd::images::external_dir(sdk, &name)?;
        /* 启动前先看一眼快照：
           - 写坏的就地丢掉并强制冷启动；
           - 无快照（新建实例首次启动）或 config.ini 写了 fastboot.forceColdBoot=yes
             同样会走完整冷启动（常见 30–60 秒，期间 adb 一直 offline），
             必须把冷启动状态与说明传给前端，避免 22 秒时被自愈误判为卡死而强杀。 */
        let mut cold_boot = cold.unwrap_or(false);
        let mut snapshot_missing = false;
        let health = avd::snapshot_health(sdk, &name);
        cast_log::event("snapshot_check", serde_json::json!({"avd":name,"health":format!("{health:?}"),
            "dirty":avd::snapshot_dir(sdk,&name).join("ram.img.dirty").exists()}));
        match health {
            avd::SnapshotHealth::Corrupt => {
                avd::drop_snapshot(sdk, &name);
                cold_boot = true;
                note = "快照未通过完整性检查，已丢弃并改为冷启动".into();
            }
            avd::SnapshotHealth::Missing => {
                cold_boot = true;
                snapshot_missing = true;
                if note.is_empty() {
                    note = "首次冷启动（无快照，通常需 30–60 秒）".into();
                }
            }
            avd::SnapshotHealth::Ok => {
                if !cold_boot && avd::force_cold_boot(sdk, &name) {
                    cold_boot = true;
                    note = "配置变更后冷启动（通常需 30–60 秒）".into();
                }
            }
        }
        if cold_boot && note.is_empty() {
            note = "冷启动".into();
        }

        // GPU 与 SELinux 都从这台 AVD 自己的配置里取。
        // 以前这里写死 `-gpu host`，命令行参数会覆盖 config.ini，
        // 导致「兼容性测试」预设选的 swiftshader 从未生效。
        (
            sdk.emulator.clone(),
            sdk.root.clone(),
            sdk.avd_home.clone(),
            avd::gpu_arg(sdk, &name),
            avd::selinux_permissive(sdk, &name),
            cold_boot,
            snapshot_missing,
            image_dir,
        )
    };

    let mut cmd = crate::host::background(&emu);
    cmd.arg("-avd")
        .arg(&name)
        .arg("-no-window")
        .arg("-no-audio")
        .arg("-no-boot-anim")
        .arg("-gpu")
        .arg(&gpu);
    if let Some(dir) = image_dir { cmd.arg("-sysdir").arg(dir); }
    if cold_boot {
        // 不加载 quick boot 快照，从 userdata 正常启动
        cmd.arg("-no-snapshot-load");
    }
    if permissive {
        cmd.arg("-selinux").arg("permissive");
    }
    /* 让模拟器自己走宿主机代理（仅 HTTP/HTTPS；emulator -http-proxy 不支持 socks）。
       注意给的是宿主地址（127.0.0.1:7897），设备内部才需要换成 10.0.2.2。 */
    if let Some((proxy, _)) = crate::host::active_proxy() {
        let low = proxy.to_ascii_lowercase();
        if low.starts_with("http://") || low.starts_with("https://") || !low.contains("://") {
            let trimmed = proxy.trim_end_matches('/');
            if !trimmed.is_empty() {
                cmd.arg("-http-proxy").arg(trimmed);
            }
        }
    }
    /* 残留锁：强杀（taskkill）之后进程没了但锁还在，
       emulator 会直接 FATAL 退出："Running multiple emulators with the same AVD"。
       表现是"点启动没反应、设备一直 offline"，而且看不到任何错误。

       但**不能盲清**：用户可能自己在别处起了一台，锁是活的。
       那种情况下清锁会诱导双开（两个实例共用 userdata，会把数据写坏）。
       所以先看锁里的 pid 还在不在：活着就明确拒绝，死了才清。 */
    let avd_dir = std::path::Path::new(&avd_home).join(format!("{name}.avd"));
    // 兜底：若实例首次启动（无快照且从未跑过初始化/预装），也补写待执行标记
    if snapshot_missing && !avd_dir.join(preinstall::DONE_MARKER).exists() {
        preinstall::mark_pending(&avd_dir);
    }
    if snapshot_missing && !avd_dir.join(preinstall::FIRST_BOOT_DONE_MARKER).exists() {
        preinstall::mark_first_boot_pending(&avd_dir);
    }
    // 首次启动前若配置了语言/时区，直接通过模拟器启动参数在 init 阶段预置，
    // 尽可能一次开机直接到位，减少二次重载框架概率。
    if preinstall::is_first_boot_pending(&avd_dir) {
        let fb = preinstall::effective_first_boot_opts(&avd_dir);
        if fb.language != "keep" {
            cmd.arg("-prop")
                .arg(format!("persist.sys.locale={}", fb.language));
        }
        if fb.timezone != "keep" {
            cmd.arg("-timezone").arg(&fb.timezone);
        }
    }
    let pid_file = avd_dir.join("hardware-qemu.ini.lock").join("pid");
    if let Ok(txt) = std::fs::read_to_string(&pid_file) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            if pid_alive(pid) {
                return Err(format!(
                    "这个实例已经在跑了（PID {pid}，不是本程序启动的）。先把它关掉再点启动"
                ));
            }
        }
    }
    for lock in ["multiinstance.lock", "hardware-qemu.ini.lock"] {
        let lp = avd_dir.join(lock);
        if lp.is_dir() {
            // hardware-qemu.ini.lock 是个目录（里面放 pid），不能按文件删
            let _ = std::fs::remove_dir_all(&lp);
        } else if lp.exists() {
            let _ = std::fs::remove_file(&lp);
        }
    }

    /* 日志落盘：以前是 Stdio::null()，模拟器一句 FATAL 就退出，
       界面只看到"点了没反应"——排查时完全没线索（我自己就因此绕了一大圈）。
       现在写到临时目录，起不来时把最后几行原样带出去。 */
    let log_dir = crate::paths::logs();
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join(format!("emulator-{name}.log"));
    let log_file = std::fs::File::create(&log_path).ok();
    let mut cmd2 = cmd
        .env("ANDROID_EMULATOR_WAIT_TIME_BEFORE_KILL", "90")
        .env("ANDROID_AVD_HOME", &avd_home)
        .env("ANDROID_HOME", &root)
        .env("ANDROID_SDK_ROOT", &root);
    match log_file {
        Some(f) => {
            let f2 = f.try_clone().ok();
            cmd2 = cmd2.stdout(Stdio::from(f));
            if let Some(f2) = f2 {
                cmd2 = cmd2.stderr(Stdio::from(f2));
            }
        }
        None => {
            cmd2 = cmd2.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    let mut child = cmd2.spawn().map_err(|e| format!("启动失败: {e}"))?;

    // 模拟器因为锁/配置问题会在一秒内就退出；给一点时间好把原因抓出来
    std::thread::sleep(std::time::Duration::from_millis(1200));
    if let Ok(Some(status)) = child.try_wait() {
        let tail = tail_lines(&log_path, 6);
        let _ = std::fs::remove_file(&log_path);
        return Err(format!(
            "模拟器启动后立刻退出了（{status}）{}",
            if tail.is_empty() {
                String::new()
            } else {
                format!("：\n{tail}")
            }
        ));
    }

    state.procs.lock().unwrap().insert(name, child);
    Ok(note)
}

/// adb shell，拿 stdout 文本。
fn adb_sh(adb: &str, serial: &str, cmd: &str) -> String {
    match crate::host::background(adb)
        .args(["-s", serial, "shell", cmd])
        .output()
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

/// 当前在线（state=device）的机器。
fn online_serials(adb: &str) -> Vec<String> {
    let Ok(out) = crate::host::background(adb).arg("devices").output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let serial = it.next()?;
            let state = it.next()?;
            (state == "device").then(|| serial.to_string())
        })
        .collect()
}

/// 把当前的宿主代理同步到一台设备（或清除）。
///
/// 为什么需要：设备只在**开机**时设一次代理。用户中途开关代理，设备是不知道的——
/// 表现就是"软件里开了代理、调试信息也显示走了代理，但设备里的浏览器还是上不去"。
fn sync_device_proxy(adb: &str, serial: &str) -> String {
    // 10.0.2.2 只存在于本地 QEMU 模拟器里；绝不能写到远程云手机或真机上，否则会弄断对方网络
    if !serial.starts_with("emulator-") {
        return "远程设备跳过宿主代理同步".to_string();
    }
    let want = crate::host::active_proxy().and_then(|(p, _)| crate::host::device_proxy_addr(&p));
    let cur = adb_sh(adb, serial, "settings get global http_proxy");
    match want {
        Some(addr) => {
            if cur.trim() != addr {
                adb_sh(adb, serial, &format!("settings put global http_proxy {addr}"));
            }
            format!("已设置 {addr}")
        }
        None => {
            // 没有可用代理就清掉：否则设备一直往一个死端口发请求，比直连还糟
            if cur.trim() != "null" && !cur.trim().is_empty() && cur.trim() != ":0" {
                adb_sh(adb, serial, "settings put global http_proxy :0");
                "已清除（直连）".to_string()
            } else {
                "未设置（直连）".to_string()
            }
        }
    }
}

/// 盯着代理状态变化，自动同步到所有在线设备。
///
/// 用户开关代理很随意，不该要求他重启模拟器。这里 5 秒看一眼，
/// 只在状态**变化**时才下发，平时几乎零开销。
fn spawn_proxy_watch(adb: String) {
    std::thread::spawn(move || {
        let mut last: Option<String> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let want = crate::host::active_proxy()
                .and_then(|(p, _)| crate::host::device_proxy_addr(&p))
                .unwrap_or_default();
            if last.as_deref() == Some(want.as_str()) {
                continue;
            }
            let serials = online_serials(&adb);
            if serials.is_empty() {
                continue;
            }
            for serial in serials {
                let _ = sync_device_proxy(&adb, &serial);
            }
            last = Some(want);
        }
    });
}

fn check_avd_owner(sdk: &avd::SdkPaths, name: &str) -> Result<(), String> {
    let path = std::path::Path::new(&sdk.avd_home).join(format!("{name}.avd")).join("hardware-qemu.ini.lock").join("pid");
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("无法读取实例锁，请稍后重试".into()),
    };
    let pid = text.trim().parse::<u32>().map_err(|_| "实例锁尚未就绪，请稍后重试")?;
    if pid_alive(pid) {
        return Err(format!("实例正在运行或保存快照（PID {pid}），请稍后重试"));
    }
    Ok(())
}

// 模拟器自身有 90 秒保存窗口。普通退出超时只记录，不强杀仍在写盘的进程。
fn wait_for_snapshot(mut children: Vec<(String, Child)>, sdk: Option<&avd::SdkPaths>) {
    let started = std::time::Instant::now();
    while !children.is_empty() {
        children.retain_mut(|(name, child)| {
            let result = match child.try_wait() {
                Ok(None) if started.elapsed().as_secs() < 95 => return true,
                Ok(None) => "still_running",
                Ok(Some(status)) if status.success() => "exited",
                Ok(Some(_)) => "abnormal_exit",
                Err(_) => "unknown",
            };
            let health = sdk.map(|sdk| format!("{:?}", avd::snapshot_health(sdk, name)));
            cast_log::event("snapshot_exit", serde_json::json!({
                "avd":name, "result":result, "health":health, "wait_ms":started.elapsed().as_millis()
            }));
            false
        });
        if !children.is_empty() { std::thread::sleep(std::time::Duration::from_millis(200)); }
    }
}

/// 这个 pid 还活着吗（Windows 上用 tasklist 查，避免引入额外依赖）。
fn pid_alive(pid: u32) -> bool {
    let Ok(out) = crate::host::background("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
    else {
        return false;
    };
    // 没有匹配时输出的是提示文字，不是 CSV 行
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\"")[..])
}

/// 取文件末尾几行，用于把崩溃原因带回界面。
fn tail_lines(path: &std::path::Path, n: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 开局注入的常驻上下文：插件注记 + 工作区里已有的文件。
/// （每台设备的人格设定改为直接替换系统提示词开头的人格段，不再作为补充段重复拼在末尾。）
fn build_context_note(avd: &str,consume:bool) -> String {
    let mut out = String::new();
    out.push_str(&plugin_notes_block(avd,consume));
    let mcp_note = crate::mcp::context_summary();
    if !mcp_note.is_empty() {
        out.push_str(&mcp_note);
        out.push('\n');
    }
    let skill_note = crate::skills::context_index();
    if !skill_note.is_empty() {
        out.push_str(&skill_note);
        out.push('\n');
    }
    if let Ok(wdir) = crate::host::work_dir() {
        let ws_uri = wdir.to_string_lossy().replace('\\', "/");
        out.push_str(&format!("【电脑工作区】{ws_uri}\n"));
    }
    let idx = crate::host::workspace_index();
    if !idx.is_empty() {
        out.push_str("【工作区已有文件（同名文件会被替换）】\n");
        out.push_str(&idx);
        out.push('\n');
    }
    out
}

/// 看看"开局到底注入了什么"。调试面板和排查都用得上——
/// 注入了什么内容，不该只能靠猜。
#[tauri::command]
fn context_note_preview(avd: String) -> Result<String, String> {
    Ok(build_context_note(&avd,false))
}

#[tauri::command]
fn instance_notes_get(avd: String) -> Result<String, String> {
    Ok(crate::agent::instance_notes(&avd)
        .unwrap_or_else(|| runner::DEFAULT_PERSONA.to_string()))
}

#[tauri::command]
fn instance_notes_set(avd: String, text: String) -> Result<String, String> {
    crate::agent::set_instance_notes(&avd, &text)
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 解析前端传来的本地文件路径或 `file:///` / `workspace://` 链接，并做目录穿越防护。
fn resolve_open_target(raw: &str) -> Result<std::path::PathBuf, String> {
    let mut s = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '<' || c == '>').trim().to_string();
    if s.is_empty() {
        return Err("路径不能为空".into());
    }
    // 去掉行号锚点（如 #L10-L20）
    if let Some((base, frag)) = s.rsplit_once('#') {
        if frag.starts_with('L') || frag.starts_with('l') || frag.chars().all(|c| c.is_ascii_digit() || c == '-') {
            s = base.to_string();
        }
    }
    let mut workspace_rel = false;
    let low = s.to_ascii_lowercase();
    if low.starts_with("workspace://") {
        s = percent_decode_path(&s["workspace://".len()..]).trim_start_matches('/').to_string();
        workspace_rel = true;
    } else if low.starts_with("file://") {
        let rest = &s["file://".len()..];
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode_path(rest);
        // Windows `file:///C:/foo` -> 去掉盘符前多余的斜杠
        let trimmed = decoded.trim_start_matches('/');
        let has_win_drive = trimmed.len() >= 2
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':';
        if has_win_drive {
            s = trimmed.to_string();
        } else if cfg!(windows) {
            // `file:///spill/r1c1.log` 这类不带盘符的路径按工作区相对路径解析
            s = trimmed.to_string();
            workspace_rel = true;
        } else {
            s = decoded;
        }
    }

    if s.chars().any(|c| c.is_control()) {
        return Err("路径包含非法控制字符".into());
    }

    if workspace_rel {
        return crate::host::path_in_work(&s);
    }

    #[cfg(windows)]
    let normalized = s.replace('/', "\\");
    #[cfg(not(windows))]
    let normalized = s.clone();

    let p = std::path::PathBuf::from(&normalized);
    if p.is_absolute() {
        if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return Err("路径不能包含上级目录跳转（..）".into());
        }
        return Ok(p);
    }

    // 非绝对路径尝试按工作区相对路径兜底（例如 spill/r1c1_logs.log 或 app.apk）
    crate::host::path_in_work(&s)
}

/// 在系统文件管理器中打开目录，或在文件管理器中定位并选中指定文件。
///
/// 支持本机绝对路径、`file:///` URI 以及工作区相对路径（如 `spill/xxx.log`）；
/// 必须已存在且拒绝 `..` 穿越，防止命令注入。
#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let p = resolve_open_target(&path)?;
    if !p.exists() {
        return Err(format!("路径不存在：{}", p.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // explorer.exe /select,"C:\path\file" 必须用反斜杠，且不能带 \\?\ 前缀
        let clean = p.to_string_lossy().replace('/', "\\");
        let clean = clean.strip_prefix(r"\\?\").unwrap_or(&clean).to_string();
        let mut cmd = std::process::Command::new("explorer.exe");
        if p.is_file() {
            cmd.raw_arg(format!("/select,\"{}\"", clean));
        } else {
            cmd.arg(&clean);
        }
        cmd.spawn().map_err(|e| format!("打开文件管理器失败: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        let _ = &p;
    }
    Ok(())
}

/* ================= 开机自启 =================
   走 HKCU\...\Run，不装服务、不要管理员权限，卸载时用户自己能删。
   用 reg.exe 而不是引第三方 crate：这里只有一读一写一删，够用且没有新依赖。 */

#[cfg(windows)]
fn reg(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    match crate::host::background("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

const AUTOSTART_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[tauri::command]
fn autostart_get() -> bool {
    #[cfg(windows)]
    {
        reg(&["query", AUTOSTART_KEY, "/v", "Qgenie"])
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[tauri::command]
fn autostart_set(enabled: bool) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let ok = if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("取程序路径失败: {e}"))?;
            reg(&[
                "add", AUTOSTART_KEY, "/v", "Qgenie", "/t", "REG_SZ",
                "/d", &format!("\"{}\"", exe.to_string_lossy()), "/f",
            ])
        } else {
            // 本来就没有这一项时 reg delete 会失败，但结果一样是「没自启」，不算错
            reg(&["delete", AUTOSTART_KEY, "/v", "Qgenie", "/f"]) || !autostart_get()
        };
        if ok { Ok(autostart_get()) } else { Err("写注册表失败（reg 返回非零）".into()) }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err("只有 Windows 支持开机自启".into())
    }
}

/* ================= 系统代理透传 =================
   模拟器里的应用要走宿主正在用的代理（公司网、本地 clash 之类），
   做法是把宿主系统代理写进设备的 global http_proxy。
   注意：设备里的 127.0.0.1 是它自己，宿主的回环必须写成 10.0.2.2。 */

#[cfg(windows)]
fn reg_query_value(key: &str, name: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = crate::host::background("reg")
        .args(["query", key, "/v", name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    text.lines()
        .find(|l| l.contains(name))
        .map(|l| l.split_whitespace().skip(2).collect::<Vec<_>>().join(" "))
}

/// 读宿主系统代理（IE/系统设置里那个）。
/// ProxyServer 可能是 "127.0.0.1:7890"，也可能是 "http=...;https=..."，这里统一取一个 host:port。
#[tauri::command]
fn system_proxy() -> serde_json::Value {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    #[cfg(windows)]
    {
        let enabled = reg_query_value(key, "ProxyEnable")
            .map(|v| v.trim() == "0x1")
            .unwrap_or(false);
        let server = reg_query_value(key, "ProxyServer").unwrap_or_default();
        let mut endpoint = server.clone();
        if server.contains('=') {
            // 分协议写法，优先 http=，没有就取第一个能用的
            let mut picked = String::new();
            for part in server.split(';') {
                if let Some((k, v)) = part.split_once('=') {
                    if picked.is_empty() || k.eq_ignore_ascii_case("http") {
                        picked = v.to_string();
                    }
                }
            }
            endpoint = picked;
        }
        let device = if enabled { proxy_for_device(&endpoint) } else { String::new() };
        let endpoint = if enabled { endpoint } else { String::new() };
        return serde_json::json!({
            "enabled": enabled,
            "server": server,
            "endpoint": endpoint,
            "device": device,
        });
    }
    #[cfg(not(windows))]
    {
        serde_json::json!({ "enabled": false, "server": "", "endpoint": "", "device": "" })
    }
}

/// 宿主回环换成模拟器看得见的 10.0.2.2
fn proxy_for_device(endpoint: &str) -> String {
    let e = endpoint.trim();
    if e.is_empty() {
        return String::new();
    }
    let (host, port) = match e.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => (e, ""),
    };
    let h = host
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let host = if h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1" {
        "10.0.2.2"
    } else {
        h
    };
    if port.is_empty() {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// 开/关设备的全局代理。开着但系统没代理时直接报错，别静默什么都不做。
#[tauri::command]
async fn device_proxy_set(
    state: State<'_, AppState>,
    serial: String,
    enable: bool,
) -> Result<String, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
        sdk.adb.clone()
    };
    // 返回值是「设备侧最终生效的代理地址」，开着的时候给前端回显用
    let mut applied = String::new();
    let cmd = if enable {
        let sys = system_proxy();
        let dev = sys.get("device").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if dev.is_empty() {
            return Err("系统没有开启代理，先在 Windows 设置里配好再打开这个开关".into());
        }
        applied = dev.clone();
        format!("settings put global http_proxy {dev}")
    } else {
        "settings put global http_proxy :0".to_string()
    };
    // adb 是子进程，放后台线程，别堵 UI
    let out = std::thread::spawn(move || {
        crate::host::background(&adb)
            .args(["-s", &serial, "shell", &cmd])
            .output()
    })
    .join()
    .map_err(|_| "adb 线程异常".to_string())?
    .map_err(|e| format!("执行 adb 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "adb 返回失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(applied)
}

fn proxy_config_snapshot() -> serde_json::Value {
    let cfg = crate::host::proxy_cfg();
    let sys = crate::host::system_proxy();
    let sys_endpoint = sys
        .as_ref()
        .map(|(p, _)| crate::host::mask_proxy_url(p))
        .unwrap_or_default();
    let active = crate::host::active_proxy();
    let active_display = active
        .as_ref()
        .map(|(p, _)| crate::host::mask_proxy_url(p))
        .unwrap_or_default();
    let device_addr = active
        .as_ref()
        .and_then(|(p, _)| crate::host::device_proxy_addr(p))
        .unwrap_or_default();
    let custom_device = if cfg.mode == crate::host::ProxyMode::Custom {
        crate::host::normalize_proxy_url(&cfg.url)
            .ok()
            .and_then(|u| crate::host::device_proxy_addr(&u))
            .unwrap_or_default()
    } else {
        String::new()
    };
    serde_json::json!({
        "mode": cfg.mode,
        "model_direct": cfg.model_direct,
        "url": cfg.url,
        "username": cfg.username,
        "has_password": !cfg.password.is_empty(),
        "system_enabled": sys.is_some(),
        "system_endpoint": sys_endpoint,
        "active_proxy": active_display,
        "device_proxy": if !device_addr.is_empty() { device_addr } else { custom_device },
        "proxy_alive": active.is_some(),
    })
}

/// 读取当前代理配置与实时探活状态（绝不回传明文密码）。
#[tauri::command]
async fn proxy_config_get() -> serde_json::Value {
    std::thread::spawn(proxy_config_snapshot)
        .join()
        .unwrap_or_else(|_| serde_json::json!({ "mode": "auto" }))
}

#[tauri::command]
fn proxy_model_set(direct: bool) -> Result<(), String> {
    crate::host::set_model_direct(direct)
}

/// 保存代理配置（自动 / 关闭 / 自定义），并立即同步到所有在线模拟器设备。
#[tauri::command]
async fn proxy_config_set(
    state: State<'_, AppState>,
    mode: String,
    url: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> Result<serde_json::Value, String> {
    let parsed_mode = crate::host::ProxyMode::from_str_opt(&mode)?;
    crate::host::set_proxy_cfg(
        parsed_mode,
        url.unwrap_or_default(),
        username.unwrap_or_default(),
        password,
    )?;
    let adb = state
        .sdk
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.adb.clone());
    let snap = std::thread::spawn(move || {
        if let Some(adb) = adb {
            for serial in online_serials(&adb) {
                let _ = sync_device_proxy(&adb, &serial);
            }
        }
        proxy_config_snapshot()
    })
    .join()
    .map_err(|_| "同步代理线程异常".to_string())?;
    Ok(snap)
}

/// 测试代理连通性（放后台线程执行 TCP 探活 + 经代理的 HTTPS 探针，不阻塞界面）。
#[tauri::command]
async fn proxy_test(
    mode: String,
    url: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> Result<crate::host::ProxyTestResult, String> {
    let parsed_mode = crate::host::ProxyMode::from_str_opt(&mode)?;
    let u = url.unwrap_or_default();
    let user = username.unwrap_or_default();
    std::thread::spawn(move || {
        crate::host::test_proxy(parsed_mode, &u, &user, password.as_deref())
    })
    .join()
    .map_err(|_| "代理测试线程异常".to_string())?
}

/// 插件清单与启用状态。这一版只识别，不执行——插件代码一个字节都不会跑。
#[tauri::command]
fn plugins_list() -> serde_json::Value {
    let (dir, items) = crate::plugin::scan();
    serde_json::json!({ "dir": dir, "items": items })
}

#[tauri::command]
fn plugin_set_enabled(id: String, enabled: bool) -> Result<bool, String> {
    let on = crate::plugin::set_enabled(&id, enabled)?;
    /* 启停运行时跟着开关走。启动失败不把「启用」判成失败——
       清单是好的，可能只是这台机器没装 Node，那是环境问题不是配置问题。
       原因记在 LAUNCH_ERR 里，插件列表会显示出来。 */
    if !on {
        crate::plugin_agent::ARBITER.clear_debug(Some(&id));
        crate::runtime::stop(&id);
    } else {
        start_runtime_for(&id);
    }
    Ok(on)
}

/// 授权页要展示的东西：插件申请了哪些能力、哪些已经批准、分别是什么意思。
/// 文案来自 `tool.rs` 的 CAPS，界面不再维护第二份标题。
#[tauri::command]
fn plugin_approval_preview(id: String) -> Result<crate::plugin::ApprovalPreview, String> {
    crate::plugin::approval_preview(&id)
}

/// 存一批批准。只收清单声明过的能力（后端再校验一遍，不信前端）。
///
/// 存完要重启运行中的插件：Grants 是 spawn 时传进去的，
/// 不重启的话撤销授权后它手里还是旧的那份，用户以为收回了、其实还能调。
#[tauri::command]
fn plugin_approve(
    id: String,
    caps: Vec<String>,
    scopes: Option<std::collections::BTreeMap<String, Vec<String>>>,
) -> Result<crate::plugin::ApprovalPreview, String> {
    let pre = crate::plugin::approve(&id, &caps, scopes.unwrap_or_default())?;
    crate::plugin_agent::ARBITER.clear_debug(Some(&id));
    let (_, items) = crate::plugin::scan();
    if let Some(p) = items.iter().find(|p| p.id == id) {
        if p.enabled && p.has_runtime {
            crate::runtime::stop(&id);
            start_runtime_for(&id);
        }
    }
    Ok(pre)
}

/// P6-4：插件页的内存提示。数字是实测的 sidecar WorkingSet 合计，
/// 不是"每个按 42MB 估"——Node 版本、插件依赖都会让单个进程明显偏离基线。
#[tauri::command]
fn plugin_runtime_memory() -> serde_json::Value {
    let (count, bytes) = crate::runtime::sidecar_memory();
    let mb = (bytes / 1048576) as u64;
    serde_json::json!({
        "count": count,
        "mb": mb,
        "warning": crate::plugin::memory_warning(count, mb),
    })
}

/// P5-2：某个插件最近调用了哪些能力、频率如何、哪些声明了没用。
/// 返回里没有参数——记录层只存方法名 / 能力 / 结果码。
#[tauri::command]
fn plugin_calls(id: String) -> Result<serde_json::Value, String> {
    crate::plugin::call_report(&id)
}

#[tauri::command]
fn plugin_calls_clear(id: String) {
    crate::runtime::clear_call_log(&id);
}

/// 详情页「打开日志」用。返回 log.txt 的绝对路径；
/// 文件不存在时 open_path 会报错，界面会把原因显示出来，不静默。
#[tauri::command]
fn plugin_log_path(id: String) -> Result<String, String> {
    let d = crate::plugin::data_dir(&id)?;
    Ok(d.join("log.txt").to_string_lossy().to_string())
}

/// 详情页的日志区。只取最后 80 行：再多也读不完，而且会拖慢打开详情。
#[tauri::command]
fn plugin_log(id: String) -> Result<String, String> {
    crate::plugin::log_tail(&id, 80)
}

/// 界面那条老通道（v1 的 PLUG_API）不经过 RPC 闸门，调用记录只能由宿主 JS 补记。
/// 后端只校验能力 id 存在——不扫插件目录：这条会被高频调用（主题调色），
/// 每次都 scan 一遍所有清单和数据大小，等于让"统计"拖慢"功能"。
/// 伪造统计的风险很低：调用方是宿主自己的 JS，插件页面碰不到。
#[tauri::command]
fn plugin_note_call(
    id: String,
    method: String,
    cap: String,
    ok: bool,
    code: String,
) -> Result<(), String> {
    if !cap.is_empty() && crate::tool::Cap::by_id(&cap).is_none() {
        return Err(format!("没有这条能力：{cap}"));
    }
    crate::runtime::note_call(&id, &method, &cap, ok, &code);
    Ok(())
}

/// 按插件当前的清单和配置把运行时拉起来。没有运行时、或清单有问题，就什么都不做。
fn start_runtime_for(id: &str) {
    let (_, items) = crate::plugin::scan();
    let Some(p) = items.iter().find(|p| p.id == id) else {
        return;
    };
    /* 禁用状态不启进程。这条以前漏了：plugin_reload 对禁用的插件也会拉运行时，
       用户看到的是"开关关着，任务管理器里却有 node"。 */
    if !p.enabled {
        return;
    }
    if !p.has_runtime || p.runtime_entry.is_empty() {
        return;
    }
    let dir = std::path::PathBuf::from(&p.dir);
    // 用"该有的值"而不是"存过的值"：没填过的项也要带着默认值进去
    let cfg = serde_json::Value::Object(crate::plugin::config_effective(id));
    /* 闸门拿的是**声明 ∩ 批准**，不是 p.capabilities。
       直接给声明等于"插件写一行清单就自动拿到权限"，授权页就白做了。
       没批准的能力不进 Grants，调用会在 RPC 边界被拒，插件照常运行。 */
    let (granted, scopes) = crate::plugin::granted_caps(id);
    let scopes = scopes.into_iter().collect();
    if let Err(e) = crate::runtime::start(&id, &dir, &p.runtime_entry, &granted, scopes, cfg) {
        eprintln!("[plugin {id}] 运行时没起来：{e}");
    }
}

/// 插件界面调自己的运行时。走同一个能力闸门——界面不能绕过声明，
/// 它拿到的权限和插件进程里调是一样的。
/// 放到后台阻塞线程池执行，避免 overlay 高频采样卡住主窗口消息循环。
#[tauri::command]
async fn plugin_rt_call(
    id: String,
    method: String,
    params: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let p = params.unwrap_or_else(|| serde_json::json!({}));
    tauri::async_runtime::spawn_blocking(move || {
        // 终端要等设备侧 30 秒的执行期限结束，避免界面先报超时，用户重复执行。
        let secs = if id == "com.qgenie.adb-terminal" && method == "terminal.run" { 38 } else { 15 };
        crate::runtime::call_plugin(&id, &method, p, std::time::Duration::from_secs(secs))
    })
    .await
    .map_err(|e| format!("插件调用线程异常: {e}"))?
}

/// 重载一个插件：重新读清单、重起运行时。
///
/// 作者改完代码点这个就生效，不用卸载重装。工具表也要重扫——
/// 加了新工具却还按旧表跑，是"我明明写了怎么模型不用"的常见原因。
#[tauri::command]
fn plugin_reload(id: String) -> Result<(), String> {
    crate::plugin::refresh();
    crate::runtime::stop(&id);
    start_runtime_for(&id);
    Ok(())
}

#[tauri::command]
fn plugin_config(id: String) -> Result<serde_json::Value, String> {
    crate::plugin::config_view_by_id(&id)
}

/// 存配置。存完要重启运行时——配置是在 spawn 时读进去的，
/// 不重启的话插件手里还是旧值，"改了没反应"比报错更难查。
#[tauri::command]
fn plugin_config_set(id: String, values: serde_json::Value) -> Result<(), String> {
    crate::plugin::set_config(&id, &values)?;
    if crate::runtime::running().contains(&id) {
        crate::runtime::stop(&id);
        start_runtime_for(&id);
    }
    Ok(())
}

/// 从目录安装插件。返回装进来的 id。
#[tauri::command]
fn plugin_install(src: String) -> Result<String, String> {
    crate::plugin::install_from(&src)
}

/// 卸载。`keep_data` 为真时只删代码，数据目录留着，重装同 id 就接上。
#[tauri::command]
fn plugin_uninstall(id: String, keep_data: bool) -> Result<(), String> {
    // 进程先停下来再删目录：Windows 上删一个正在被 node 读着的目录会失败
    crate::runtime::stop(&id);
    // 调用记录跟着插件走：留着的话，重装同 id 会看到上一任的历史
    crate::runtime::clear_call_log(&id);
    crate::plugin_agent::ARBITER.clear_debug(Some(&id));
    crate::plugin::uninstall(&id, keep_data)
}

/// 每个插件在宿主侧注册了什么。禁用后这里必须变空——泄漏就是从这里看出来的。
#[tauri::command]
fn plugin_rt_ledger() -> serde_json::Value {
    serde_json::json!(crate::runtime::ledger_all())
}

/// 当前有哪些插件的运行时在跑。排查「开关是开的但进程没起来」时直接看这个。
#[tauri::command]
fn plugin_rt_running() -> Vec<String> {
    crate::runtime::running()
}

/// 把插件数据导出到用户选的目录。返回落地的路径。
#[tauri::command]
fn plugin_export(id: String, dest: String) -> Result<String, String> {
    crate::plugin::export_data(&id, &dest)
}

/// 清空某个插件的数据（不可恢复），返回清掉了多少字节。
#[tauri::command]
fn plugin_clear_data(id: String) -> Result<u64, String> {
    crate::plugin::clear_data(&id)
}

/// 生成一份模板插件。用户点按钮才写，不做任何自动创建。
#[tauri::command]
fn plugin_create_template(id: String, name: String, kind: Option<String>) -> Result<String, String> {
    crate::plugin::create_template(&id, &name, kind.as_deref().unwrap_or("blank"))
}

/// 界面把插件工具的结果送回来。`ok=false` 时 `text` 是错误原因。
///
/// 必须带 avd：agent 跑在某台实例上，而用户完全可能在看另一台。
/// 只按"当前选中"去找 Runtime，切台之后结果就会送错人。
#[tauri::command]
fn plugin_tool_reply(
    state: State<'_, AppState>,
    epoch:u64, plugin:String,
    avd: String,
    call_id: u64,
    ok: bool,
    text: String,
) -> bool {
    let Some(rt)=state.agent.lock().unwrap().get(&avd).cloned() else{return false;};
    if !crate::plugin::enabled_ids().contains(&plugin){return false;}
    rt.accept_plugin_reply(epoch,&plugin,call_id, if ok { Ok(text) } else { Err(text) })
}

/// 插件 Agent 客观活动与额度账本（供舞台胶囊与插件详情抽屉展示，不含原始 Prompt）。
#[tauri::command]
fn plugin_activity_list(id: Option<String>) -> serde_json::Value {
    let f = id.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty());
    crate::plugin_agent::ARBITER.activity_view(f)
}

/// 仅桌面宿主可以开启和读取临时调试，不注册到 WebUI 或插件 SDK。
#[tauri::command]
fn plugin_activity_debug(id: String, enabled: Option<bool>, entry: Option<u64>) -> Result<serde_json::Value,String> {
    let arbiter = &crate::plugin_agent::ARBITER;
    if !agent::load().dev_mode || !crate::plugin::local_agent(&id) {
        arbiter.clear_debug(Some(&id));
        return Err("仅开发者模式下已启用并授权的本地插件可调试".into());
    }
    arbiter.debug_view(&id, enabled, entry)
}

/// 控制插件 Agent：急停 / 暂停自主行动 / 恢复 / 改每日配额 / 清账本。
#[tauri::command]
fn plugin_agent_control(
    id: String,
    action: String,
    daily_run_limit: Option<u32>,
    daily_token_limit: Option<u64>,
    step_limit: Option<usize>,
    time_limit_secs: Option<u64>,
    browse: Option<crate::plugin_agent::BrowseAccess>,
) -> Result<serde_json::Value, String> {
    crate::plugin_agent::ARBITER.control_plugin(
        &id,
        action.trim(),
        daily_run_limit,
        daily_token_limit,
        step_limit,
        time_limit_secs,
        browse,
    )
}

/// 查询某台设备的闲置时长与当前占用者。
#[tauri::command]
fn plugin_device_idle(serial: Option<String>) -> serde_json::Value {
    crate::plugin_agent::ARBITER.idle_status(serial.as_deref().unwrap_or(""))
}

/// 前端检测到用户触碰舞台或按键时上报 P0 人类介入信号，瞬间让位。
#[tauri::command]
fn plugin_user_input(serial: Option<String>) -> serde_json::Value {
    let s = serial.as_deref().unwrap_or("");
    external::takeover(s);
    let preempted = crate::plugin_agent::ARBITER.record_user_input(s);
    serde_json::json!({
        "ok": true,
        "preempted": preempted.map(|(id, name)| serde_json::json!({ "plugin_id": id, "plugin_name": name })),
    })
}

/// 工具能力清单。描述是唯一真相源，判定还没接上——
/// 这里先只把「有哪些能力、各自什么风险档、哪些工具用到」导出去，
/// 授权页和将来的插件宿主都读这一份，别再手抄一遍。
#[tauri::command]
fn capabilities_get() -> serde_json::Value {
    crate::tool::capabilities_json()
}

#[tauri::command]
fn open_download_dir() -> Result<String, String> {
    let dir = crate::host::work_dir()?;
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    }
    Ok(dir.to_string_lossy().to_string())
}

/* ================= MCP 扩展服务管理命令 ================= */

#[tauri::command]
async fn mcp_list() -> Result<mcp::McpListResp, String> {
    tauri::async_runtime::spawn_blocking(mcp::list_servers)
        .await
        .map_err(|e| format!("读取 MCP 列表失败: {e}"))
}

#[tauri::command]
async fn mcp_save(server: mcp::McpServerConfig) -> Result<mcp::McpServerView, String> {
    tauri::async_runtime::spawn_blocking(move || mcp::save_server(server))
        .await
        .map_err(|e| format!("保存 MCP 服务失败: {e}"))?
}

#[tauri::command]
async fn mcp_delete(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || mcp::delete_server(&id))
        .await
        .map_err(|e| format!("删除 MCP 服务失败: {e}"))?
}

#[tauri::command]
async fn mcp_set_enabled(id: String, enabled: bool) -> Result<mcp::McpServerView, String> {
    tauri::async_runtime::spawn_blocking(move || mcp::set_enabled(&id, enabled))
        .await
        .map_err(|e| format!("切换 MCP 服务状态失败: {e}"))?
}

#[tauri::command]
async fn mcp_reconnect(id: String) -> Result<mcp::McpServerView, String> {
    tauri::async_runtime::spawn_blocking(move || mcp::reconnect_server(&id))
        .await
        .map_err(|e| format!("重连 MCP 服务失败: {e}"))?
}

#[tauri::command]
async fn mcp_import_json(raw: String) -> Result<mcp::McpImportResp, String> {
    tauri::async_runtime::spawn_blocking(move || mcp::import_json(&raw))
        .await
        .map_err(|e| format!("导入 MCP JSON 失败: {e}"))?
}

#[tauri::command]
fn mcp_open_config() -> Result<String, String> {
    let dir = mcp::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    }
    Ok(mcp::config_path().to_string_lossy().to_string())
}

/* ================= 按需技能（SKILL.md）管理命令 ================= */

#[tauri::command]
fn skills_list() -> skills::SkillsListResp {
    skills::list_skills()
}

#[tauri::command]
fn skill_read(id: String) -> Result<skills::SkillDetail, String> {
    skills::read_skill_detail(&id)
}

#[tauri::command]
fn skill_save(
    id: String,
    name: String,
    description: String,
    body: String,
) -> Result<skills::SkillView, String> {
    skills::save_skill(&id, &name, &description, &body)
}

#[tauri::command]
fn skill_delete(id: String) -> Result<(), String> {
    skills::delete_skill(&id)
}

#[tauri::command]
fn skill_set_enabled(id: String, enabled: bool) -> Result<skills::SkillView, String> {
    skills::set_enabled(&id, enabled)
}

#[tauri::command]
fn skills_open_dir() -> Result<String, String> {
    let dir = skills::ensure_dir();
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    }
    Ok(dir.to_string_lossy().to_string())
}

/// 强杀一个卡死的实例（第三层自愈用）。
///
/// 和 `stop_avd` 的区别：**不等优雅退出**。这里的场景是 guest 已经卡死
/// （设备 offline、单核空转），它不可能再正常保存快照了，等 30 秒只是浪费。
/// 顺便把坏快照删掉，下一次启动才能干净。
#[tauri::command]
async fn kill_stuck(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let _operation = avd::snapshots::Guard::take(&name)?;
    let child = state.procs.lock().unwrap().remove(&name);
    if let Some(c) = child {
        let _ = crate::host::background("taskkill")
            .args(["/PID", &c.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output();
    }
    if let Ok(g) = state.sdk.lock() {
        if let Some(sdk) = g.as_ref() {
            check_avd_owner(sdk, &name)?;
            if let avd::SnapshotHealth::Corrupt = avd::snapshot_health(sdk, &name) {
                avd::drop_snapshot(sdk, &name);
            }
        }
    }
    Ok(())
}

/// 停止实例。
///
/// 必须是 `async`：Tauri 2 里**同步命令跑在主线程上**，而这个函数要等 3 个子进程
/// （pkill / emu kill）+ 500ms sleep，主线程一堵，整个窗口就是"未响应"。
/// 改成 async 后由 Tauri 派到异步运行时，UI 线程不受影响。
/// 还在跑的实例名（顺手清掉已经退出的）。
///
/// 关窗口时用它判断要不要拦一下：模拟器是独立进程，关掉界面不会带走它们，
/// 用户下次打开会发现几台 qemu 还在后台吃内存。
fn live_instances(state: &AppState) -> Vec<String> {
    let mut g = state.procs.lock().unwrap();
    g.retain(|_, c| matches!(c.try_wait(), Ok(None)));
    let mut v: Vec<String> = g.keys().cloned().collect();
    drop(g);
    if let Some(sdk) = state.sdk.lock().unwrap().as_ref() {
        v.extend(avd::online_local_names(sdk));
    }
    v.sort();
    v.dedup();
    v
}

fn exit_targets(mut live: Vec<String>, requested: &[String]) -> Vec<String> {
    live.retain(|name| requested.contains(name));
    live
}

#[test]
fn exit_only_stops_explicitly_confirmed_instances() {
    let live = vec![String::from("njupt"), String::from("new")];
    assert!(exit_targets(live.clone(), &[]).is_empty());
    assert_eq!(exit_targets(live, &["njupt".into(), "offline".into()]), ["njupt"]);
}

/// 真正退出。只接收用户明确选择停止的实例。
///
/// 走 `app.exit` 而不是 `window.close()`：后者会再触发一次 CloseRequested，
/// 又要绕一遍「最小化到托盘 / 还有实例在跑」的判断，容易变成关不掉。
#[tauri::command]
fn quit_app(app: AppHandle, stop_instances: Vec<String>) {
    let st = app.state::<AppState>();
    let targets = if stop_instances.is_empty() { Vec::new() }
        else { exit_targets(live_instances(&st), &stop_instances) };
    *st.stop_on_exit.lock().unwrap() = targets;
    if let Some(tray) = app.remove_tray_by_id("qgenie-tray") {
        drop(tray);
    }
    app.exit(0);
}

fn tray_cfg_path() -> std::path::PathBuf {
    crate::paths::config().join("tray.json")
}

fn load_close_to_tray_from(path: &std::path::Path) -> bool {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return true;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(txt.trim_start_matches('\u{feff}').trim())
    else {
        return true;
    };
    v.get("close_to_tray")
        .and_then(|x| x.as_bool())
        .unwrap_or(true)
}

fn save_close_to_tray_to(path: &std::path::Path, enabled: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let body = serde_json::json!({ "close_to_tray": enabled }).to_string();
    std::fs::write(path, body).map_err(|e| format!("保存托盘配置失败: {e}"))
}

#[tauri::command]
fn close_to_tray_get(state: State<'_, AppState>) -> bool {
    state.close_to_tray.load(Ordering::Relaxed)
}

#[tauri::command]
fn close_to_tray_set(state: State<'_, AppState>, enabled: bool) -> Result<bool, String> {
    save_close_to_tray_to(&tray_cfg_path(), enabled)?;
    state.close_to_tray.store(enabled, Ordering::Relaxed);
    Ok(enabled)
}

/// 从系统托盘恢复主窗口并通知前端解除最小化省电暂停。
fn show_main_from_tray(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        let st = app.state::<AppState>();
        if st.win_minimized.swap(false, Ordering::Relaxed) {
            let _ = w.emit("win-minimized", false);
        }
    }
}

/// 托盘右键「退出 Qgenie」：无运行实例时直接退出，有实例在跑时拉起主窗并弹出退出确认。
fn request_real_quit(app: &AppHandle) {
    let st = app.state::<AppState>();
    let live = live_instances(&st);
    if live.is_empty() {
        if let Some(sp) = app.get_webview_window("splash") {
            let _ = sp.close();
        }
        quit_app(app.clone(), Vec::new());
        return;
    }
    show_main_from_tray(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.emit("close-requested", live);
    }
}

/// 初始化原生系统托盘：左键点击快速恢复主窗，右键提供「显示 Qgenie / 退出 Qgenie」。
fn setup_system_tray(app: &tauri::App) -> Result<(), String> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show_item = MenuItem::with_id(app, "tray_show", "显示 Qgenie", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let sep = PredefinedMenuItem::separator(app).map_err(|e| e.to_string())?;
    let quit_item = MenuItem::with_id(app, "tray_quit", "退出 Qgenie", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let menu = Menu::with_items(app, &[&show_item, &sep, &quit_item]).map_err(|e| e.to_string())?;

    let mut builder = TrayIconBuilder::with_id("qgenie-tray")
        .tooltip("Qgenie")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "tray_show" => show_main_from_tray(app),
            "tray_quit" => request_real_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_from_tray(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app).map_err(|e| e.to_string())?;
    Ok(())
}

/// 当前画面参数（长边 / 帧率上限 / 码率 / H.264 档次）
#[tauri::command]
fn stream_opts_get() -> serde_json::Value {
    let o = scrcpy::opts();
    serde_json::json!({
        "max_size": o.max_size,
        "max_fps": o.max_fps,
        "bitrate": o.bitrate,
        "readonly": o.readonly,
        "show_touches": o.show_touches,
        "audio": o.audio,
        "uhid": o.uhid,
        "no_anim": o.no_anim,
        "low_latency": o.low_latency,
        "h264_profile": o.h264_profile,
        "stay_awake": o.stay_awake,
        "turn_screen_off": o.turn_screen_off,
        "power_off_on_close": o.power_off_on_close,
    })
}

/// 改画面参数。生效要重连投屏——由主窗口收到 `stream-opts-changed` 后做，
/// 因为流的生命周期在前端（attach/detach 那一套，含回落逻辑）。
#[tauri::command]
fn stream_opts_set(
    max_size: u32,
    max_fps: u32,
    bitrate: u32,
    readonly: bool,
    show_touches: bool,
    audio: bool,
    uhid: bool,
    no_anim: bool,
    low_latency: bool,
    h264_profile: Option<String>,
    stay_awake: Option<bool>,
    turn_screen_off: Option<bool>,
    power_off_on_close: Option<bool>,
) -> Result<serde_json::Value, String> {
    let cur = scrcpy::opts();
    let profile = match h264_profile.as_deref() {
        Some(s) => scrcpy::H264Profile::from_str_opt(s)?,
        None => scrcpy::H264Profile::Auto,
    };
    let o = scrcpy::set_opts(scrcpy::VideoOpts {
        max_size,
        max_fps,
        bitrate,
        readonly,
        show_touches,
        audio,
        uhid,
        no_anim,
        low_latency,
        h264_profile: profile,
        stay_awake: stay_awake.unwrap_or(cur.stay_awake),
        turn_screen_off: turn_screen_off.unwrap_or(cur.turn_screen_off),
        power_off_on_close: power_off_on_close.unwrap_or(cur.power_off_on_close),
    })?;
    Ok(serde_json::json!({
        "max_size": o.max_size,
        "max_fps": o.max_fps,
        "bitrate": o.bitrate,
        "readonly": o.readonly,
        "show_touches": o.show_touches,
        "audio": o.audio,
        "uhid": o.uhid,
        "no_anim": o.no_anim,
        "low_latency": o.low_latency,
        "h264_profile": o.h264_profile,
        "stay_awake": o.stay_awake,
        "turn_screen_off": o.turn_screen_off,
        "power_off_on_close": o.power_off_on_close,
    }))
}

/// 实时帧率。设置窗口每秒拉一次，比走 `usage` 轻——那个还要 adb df 一遍。
#[tauri::command]
fn stream_stats(state: State<'_, AppState>) -> serde_json::Value {
    serde_json::json!({ "fps": state.last_fps.load(Ordering::Relaxed) })
}

fn request_avd_stop(adb: &str, name: &str, serial: &str) -> Result<(), String> {
    // 端口可能已被另一个实例复用，关机前再向模拟器确认一次。
    let owner = adb_run_quiet(adb, serial, &["emu", "avd", "name"])?;
    if !owner.status.success() || String::from_utf8_lossy(&owner.stdout).lines().next().map(str::trim) != Some(name) {
        return Err("实例绑定已变化或设备尚未上线，暂无法安全停止".into());
    }
    let out = adb_run_quiet(adb, serial, &["emu", "kill"])?;
    let accepted = out.status.success() && !out.stdout.starts_with(b"KO");
    cast_log::event("snapshot_stop", serde_json::json!({"avd":name, "accepted":accepted}));
    if !accepted { return Err("模拟器未接受关机请求，请稍后重试".into()); }
    Ok(())
}

#[tauri::command]
async fn stop_avd(
    state: State<'_, AppState>,
    name: String,
    serial: Option<String>,
) -> Result<(), String> {
    let _operation = avd::snapshots::Guard::take(&name)?;
    let sdk = state.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    let remote = avd::find_remote(&name).map(|r| r.addr);
    let target = name.clone();
    let (sdk, serial) = tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
        let s = match remote.as_ref().or(serial.as_ref()).filter(|s| !s.is_empty()) {
            Some(s) => s.clone(),
            None => avd::list_devices(&sdk)?.into_iter()
                .find(|d| d.avd == target && d.state == "device" && d.kind == "emulator")
                .map(|d| d.serial).ok_or("实例尚未上线，暂无法安全停止")?,
        };
        if remote.is_some() || avd::is_wireless_serial(&s) {
            avd::disconnect_remote(&sdk.adb, &s);
        } else if s.starts_with("emulator-") {
            request_avd_stop(&sdk.adb, &target, &s)?;
        }
        Ok((sdk, s))
    }).await.map_err(|e| e.to_string())??;
    stop_session(&state, &serial);
    if let Some(child) = state.procs.lock().unwrap().remove(&name) {
        std::thread::spawn(move || {
            let _hold = _operation;
            wait_for_snapshot(vec![(name, child)], Some(&sdk));
        });
    }
    Ok(())
}

// 只在建立连接或开始任务时校验绑定。高频输入直接比对已验证连接的代号。
fn checked_device(state: &AppState, key: &str, serial: &str) -> Result<avd::SdkPaths, String> {
    checked_connection(state, key, serial).map(|(sdk, _)| sdk)
}

fn checked_connection(state: &AppState, key: &str, serial: &str) -> Result<(avd::SdkPaths, bool), String> {
    let sdk = state.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    let local = avd::list_devices(&sdk)?.iter().find(|d| device_matches(d, key, serial))
        .map(|d| d.kind == "emulator").ok_or("设备已断开或实例绑定已变化，请重新选择设备")?;
    Ok((sdk, local))
}

fn device_matches(d: &avd::DeviceInfo, key: &str, serial: &str) -> bool {
    let owner = if d.session_key.is_empty() { &d.avd } else { &d.session_key };
    !key.is_empty() && !serial.is_empty() && d.state == "device" && d.serial == serial && owner == key
}

/// scrcpy 主通道：H.264 推流，前端用 WebCodecs 解码到 canvas。
///
/// 单次连接受舞台剩余时限约束。远程与本地使用相同的取消和资源释放流程。
#[tauri::command]
async fn start_stream(
    app: AppHandle, state: State<'_, AppState>, serial: String, avd: String,
    stream_id: u64, timeout_ms: Option<u64>,
) -> Result<u64, String> {
    let trace = cast_log::Trace { avd: avd.clone(), id: stream_id, start: std::time::Instant::now() };
    let end = trace.start + std::time::Duration::from_millis(timeout_ms.unwrap_or(30000).min(30000));
    let (sdk, local) = checked_connection(&state, &avd, &serial).map_err(|e| {
        trace.mark("binding_failed", serde_json::json!({"error":e}));
        if e.contains("设备已断开") { format!("[offline] {e}") } else { e }
    })?;
    let adb = sdk.adb;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut streams = state.streams.lock().unwrap();
        if let Some(s) = streams.get(&serial) {
            if s.id > stream_id {
                return Err("过期的连接请求".into());
            }
            if s.owner == avd && s.accepts(s.id) && s.stream.is_some() && (s.ctrl_tx.is_some() != scrcpy::is_readonly()) {
                return Ok(s.id);
            }
        }
        if let Some(old) = streams.insert(serial.clone(), StreamSession::new(stream_id, avd, stop.clone())) {
            old.stop.store(true, Ordering::Relaxed);
            ws_stream::bus().clear_serial(&format!("{serial}@{}", old.id));
        }
    }

    let result = {
        let (app,adb,serial,stop)=(app.clone(),adb.clone(),serial.clone(),stop.clone());
        tokio::task::spawn_blocking(move || {
            trace.mark("adb_online", serde_json::json!({"local":local}));
            let result = scrcpy::start(app,adb,serial,stream_id,stop,local,end,&trace);
            if let Err(e) = &result {
                trace.mark("connect_failed", serde_json::json!({"error":e}));
            }
            result
        })
            .await.unwrap_or_else(|e| Err(e.to_string()))
    };
    let (video, ctrl) = match result {
        Ok(v) => v,
        Err(e) => {
            stop_matching_stream(&state, &serial, Some(stream_id));
            return Err(e);
        }
    };
    if stop.load(Ordering::Relaxed) { return Err("已取消".into()); }

    // 投屏连接后预建独立转发，不占用首轮读屏时间，也不触发设备构树。
    {
        let (adb, serial) = (adb.clone(), serial.clone());
        std::thread::spawn(move || { let _ = ui::ensure_forward(&adb, &serial); });
    }

    let Some(ctrl) = ctrl else {
        let mut g=state.streams.lock().unwrap();
        let s=g.get_mut(&serial).filter(|s|s.accepts(stream_id)).ok_or("投屏已结束")?;
        s.stream=Some(video);
        return Ok(stream_id);
    };
    /* control 通道是双向的：我们往里写指令，设备把剪贴板从同一条连接送回来。
       所以要再克隆一个句柄单独做读线程——读写分属两个线程，互不阻塞。 */
    if let Ok(mut rd) = ctrl.try_clone() {
        let app2 = app.clone();
        let stop2 = stop.clone();
        let my_serial = serial.clone();
        std::thread::spawn(move || {
            rd.set_read_timeout(Some(std::time::Duration::from_millis(400))).ok();
            let mut head = [0u8; 1];
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                /* 用 read 而不是 read_exact：读超时在 Windows 上的 ErrorKind 并不统一
                   （有时是 TimedOut，有时带着 WSAETIMEDOUT 落进 Other），
                   用 read_exact 一旦判定超时还会丢掉已读的半个头，直接错位。
                   这里只有「读到 0 字节」才认为对端关了。 */
                match rd.read(&mut head) {
                    Ok(0) => {

                        break;
                    }
                    Ok(n) => {
                        let _ = n;
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => continue,
                }
                if head[0] == 1 {
                    // type=1 是 SET_CLIPBOARD 的确认：后面跟 8 字节序号，没有内容。
                    // 早先这里直接 break，导致确认包之后真正的剪贴板内容永远读不到。
                    let mut seq = [0u8; 8];
                    if rd.read_exact(&mut seq).is_err() {
                        break;
                    }
                    continue;
                }
                if head[0] != 0 {
                    // 未知类型：长度未知，继续读只会错位，退出等下次重连
                    break;
                }
                let mut len = [0u8; 4];
                if rd.read_exact(&mut len).is_err() {
                    break;
                }
                let n = u32::from_be_bytes(len) as usize;
                if n > 1024 * 1024 {
                    break;
                }
                let mut body = vec![0u8; n];
                if n > 0 && rd.read_exact(&mut body).is_err() {
                    break;
                }
                let text = String::from_utf8_lossy(&body).to_string();
                let Some(st) = app2.try_state::<crate::AppState>() else { break };
                {
                    let mut g = st.streams.lock().unwrap();
                    let Some(sess) = g.get_mut(&my_serial).filter(|s| s.accepts(stream_id)) else { break };
                    sess.clip_seq += 1;
                    sess.clip_text = text.clone();
                }
                emit_both(&app2, "sc-clipboard", serde_json::json!({
                    "serial": my_serial, "streamId": stream_id, "text": text
                }));
            }
        });
    }

    // control 通道：留一份句柄用于 shutdown，主体搬进常驻写线程
    let ctrl_keep = ctrl.try_clone().map_err(|e| format!("复制 control 句柄失败: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel::<CtrlMsg>();
    std::thread::spawn(move || {
        let mut ctrl = ctrl;
        let mut pending: Option<CtrlMsg> = None;
        loop {
            let first = match pending.take() {
                Some(m) => m,
                None => match rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
            };
            let (m, next) = coalesce_ctrl_moves(first, &rx);
            pending = next;
            let r = match m {
                CtrlMsg::Touch { action, x, y, w, h } => {
                    scrcpy::send_touch(&mut ctrl, action, x, y, w, h)
                }
                CtrlMsg::Scroll { x, y, w, h, v } => scrcpy::send_scroll(&mut ctrl, x, y, w, h, v),
                CtrlMsg::Key { action, code, repeat, meta } => {
                    scrcpy::send_keycode(&mut ctrl, action, code, repeat, meta)
                }
                CtrlMsg::Text(t) => scrcpy::send_text(&mut ctrl, &t),
                CtrlMsg::Clipboard { seq, text, paste } => {
                    scrcpy::send_clipboard(&mut ctrl, seq, &text, paste)
                }
                CtrlMsg::UhidCreate { id } => scrcpy::uhid_create(&mut ctrl, id, "Qgenie Virtual Keyboard"),
                CtrlMsg::UhidInput { id, report } => scrcpy::uhid_input(&mut ctrl, id, &report),
                CtrlMsg::UhidDestroy { id } => scrcpy::uhid_destroy(&mut ctrl, id),
                CtrlMsg::DisplayPower { on } => scrcpy::send_display_power(&mut ctrl, on),
            };
            scrcpy::trace_mark("T");
            if r.is_err() {
                break;
            }
        }
    });

    // 真机开启「投屏时熄灭手机屏幕」时，稍等首帧编码起稳后下发 SET_DISPLAY_POWER(false)
    let o = scrcpy::opts();
    if !serial.starts_with("emulator-") && !o.readonly && o.turn_screen_off {
        let tx_off = tx.clone();
        let stop_off = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(260));
            if !stop_off.load(Ordering::Relaxed) {
                let _ = tx_off.send(CtrlMsg::DisplayPower { on: false });
            }
        });
    }

    {
        let mut g = state.streams.lock().unwrap();
        let Some(s) = g.get_mut(&serial).filter(|s| s.accepts(stream_id)) else {
            return Err("投屏已结束".into());
        };
        s.stream = Some(video);
        s.ctrl = Some(ctrl_keep);
        s.ctrl_tx = Some(tx);
    }
    Ok(stream_id)
}

/* ---------- 调试：日志 / 崩溃 / 设备信息 / 现场快照 ---------- */

fn adb_of(state: &State<'_, AppState>) -> Result<String, String> {
    let g = state.sdk.lock().unwrap();
    let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
    Ok(sdk.adb.clone())
}

/// 合并队列里连续积压的触摸 MOVE（action == 2），只发最新坐标，防止设备短卡后拖尾。
/// DOWN(0)、UP(1) 及其他控制消息绝不合并、绝不乱序，遇到后作为 `pending` 原样留给下一轮立即发送。
fn coalesce_ctrl_moves(
    first: CtrlMsg,
    rx: &std::sync::mpsc::Receiver<CtrlMsg>,
) -> (CtrlMsg, Option<CtrlMsg>) {
    if !matches!(first, CtrlMsg::Touch { action: 2, .. }) {
        return (first, None);
    }
    let mut cur = first;
    loop {
        match rx.try_recv() {
            Ok(next @ CtrlMsg::Touch { action: 2, .. }) => cur = next,
            Ok(other) => return (cur, Some(other)),
            Err(_) => return (cur, None),
        }
    }
}

/// 读 logcat。参数都可选；给 pkg 就只看那个应用的日志。
#[tauri::command]
fn debug_logs(
    state: State<'_, AppState>,
    serial: String,
    pattern: Option<String>,
    pkg: Option<String>,
    level: Option<String>,
    limit: Option<usize>,
) -> Result<String, String> {
    let adb = adb_of(&state)?;
    debug::logcat(
        &adb,
        &serial,
        &debug::LogQuery {
            pattern,
            pkg,
            level: level.and_then(|l| l.chars().next()),
            limit: limit.unwrap_or(200),
            buffer: None,
        },
    )
}

/// 启动指定设备的实时流式 logcat（开发者抽屉用）。
#[tauri::command]
fn debug_logcat_start(state: State<'_, AppState>, serial: String) -> Result<u64, String> {
    let adb = adb_of(&state)?;
    debug::logcat_stream_start(&adb, &serial)
}

/// 增量拉取实时 logcat 缓冲行（纯内存，不 fork 子进程）。
#[tauri::command]
fn debug_logcat_poll(
    serial: String,
    since_seq: u64,
    limit: Option<usize>,
) -> debug::LogcatPoll {
    debug::logcat_stream_poll(&serial, since_seq, limit.unwrap_or(400))
}

/// 停止指定设备的实时 logcat 流。
#[tauri::command]
fn debug_logcat_stop(serial: String) -> Result<(), String> {
    debug::logcat_stream_stop(&serial);
    Ok(())
}

/// 清空设备端 logcat 缓冲区（`adb logcat -c`）。
#[tauri::command]
async fn debug_logs_clear(state: State<'_, AppState>, serial: String) -> Result<(), String> {
    let adb = adb_of(&state)?;
    std::thread::spawn(move || debug::clear_logs(&adb, &serial))
        .join()
        .map_err(|_| "清空 logcat 线程异常".to_string())?
}

/// 查询包名当前对应的全部进程 PID，供实时 Logcat 抽屉「仅当前应用」过滤使用。
#[tauri::command]
async fn debug_pkg_pids(
    state: State<'_, AppState>,
    serial: String,
    pkg: String,
) -> Result<Vec<String>, String> {
    let adb = adb_of(&state)?;
    std::thread::spawn(move || debug::pkg_pids(&adb, &serial, &pkg))
        .join()
        .map_err(|_| "查询应用 PID 线程异常".to_string())
}

/// 最近的崩溃 / ANR 摘要。
#[tauri::command]
fn debug_crash(state: State<'_, AppState>, serial: String) -> Result<String, String> {
    let adb = adb_of(&state)?;
    debug::crash(&adb, &serial)
}

/// 设备画像（型号/系统/ABI/屏幕/电量/存储）。
/// 从 `dumpsys activity activities` 或 `dumpsys window displays` 输出中提取当前前台 `包名/Activity`。
///
/// 兼容 Android 7–16 及云手机/定制 ROM 的全部常见字段格式：
/// `topResumedActivity=` / `mResumedActivity:` / `ResumedActivity:` / `mFocusedActivity:` / `mCurrentFocus=` / `mFocusedApp=`。
fn parse_resumed_activity(txt: &str) -> Option<String> {
    const KEYS: &[&str] = &[
        "topResumedActivity=",
        "mResumedActivity:",
        "ResumedActivity:",
        "mFocusedActivity:",
        "mCurrentFocus=",
        "mFocusedApp=",
    ];
    for key in KEYS {
        for line in txt.lines() {
            let Some(pos) = line.find(key) else {
                continue;
            };
            let rest = &line[pos + key.len()..];
            let scope = rest
                .find('{')
                .map(|i| &rest[i + 1..])
                .unwrap_or(rest);
            let scope = scope
                .find('}')
                .map(|i| &scope[..i])
                .unwrap_or(scope);
            for raw_tok in scope.split_whitespace() {
                let tok = raw_tok.trim_matches(|c| matches!(c, '{' | '}' | ',' | ';'));
                if let Some((pkg, act)) = tok.split_once('/') {
                    if !pkg.is_empty()
                        && !act.is_empty()
                        && pkg.contains('.')
                        && !pkg.eq_ignore_ascii_case("null")
                    {
                        return Some(tok.to_string());
                    }
                }
            }
        }
    }
    None
}

/// 当前前台 Activity。排查"卡在哪个页面"用，比让 agent 再读一次屏快。
#[tauri::command]
async fn debug_activity(state: State<'_, AppState>, serial: String) -> Result<String, String> {
    let adb = adb_of(&state)?;
    std::thread::spawn(move || {
        let mut c1 = crate::host::background(&adb);
        c1.args(["-s", &serial, "shell", "dumpsys activity activities"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c1.creation_flags(0x0800_0000);
        }
        let out = c1.output().map_err(|e| format!("执行失败: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let txt = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        if let Some(act) = parse_resumed_activity(&txt) {
            return Ok(act);
        }
        let mut c2 = crate::host::background(&adb);
        c2.args(["-s", &serial, "shell", "dumpsys window displays"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c2.creation_flags(0x0800_0000);
        }
        if let Ok(wout) = c2.output() {
            let wtxt = String::from_utf8_lossy(&wout.stdout).replace('\r', "");
            if let Some(act) = parse_resumed_activity(&wtxt) {
                return Ok(act);
            }
        }
        Ok("（读不到前台 Activity，可能没有界面在跑）".to_string())
    })
    .join()
    .map_err(|_| "查询前台 Activity 线程异常".to_string())?
}

fn adb_run_quiet(adb: &str, serial: &str, args: &[&str]) -> Result<std::process::Output, String> {
    let mut cmd = crate::host::background(adb);
    cmd.arg("-s").arg(serial).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.output().map_err(|e| format!("执行失败: {e}"))
}

fn validate_pkg_arg(pkg: &str) -> Result<String, String> {
    let p = pkg.trim().to_string();
    if p.is_empty() {
        return Err("给个包名，例如 com.android.settings".into());
    }
    if !debug::is_valid_pkg(&p) {
        return Err("包名格式不合法（只能包含字母数字和 . _ -，且需含点号）".into());
    }
    Ok(p)
}

/// 强制停止一个应用。包名先做字符校验——这里是拼进 adb shell 的，
/// 不校验就等于开了个注入口子。
#[tauri::command]
fn device_kill_app(state: State<'_, AppState>, serial: String, pkg: String) -> Result<String, String> {
    let pkg = validate_pkg_arg(&pkg)?;
    let adb = adb_of(&state)?;
    let out = adb_run_quiet(&adb, &serial, &["shell", "am", "force-stop", &pkg])?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(format!("已强制停止 {pkg}"))
}

/// 清除应用本地数据与登录状态（`pm clear <pkg>`）。
#[tauri::command]
async fn device_clear_app_data(
    state: State<'_, AppState>,
    serial: String,
    pkg: String,
) -> Result<String, String> {
    let pkg = validate_pkg_arg(&pkg)?;
    let adb = adb_of(&state)?;
    std::thread::spawn(move || {
        let out = adb_run_quiet(&adb, &serial, &["shell", "pm", "clear", &pkg])?;
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        let stderr = String::from_utf8_lossy(&out.stderr).replace('\r', "");
        if !out.status.success() || !stdout.to_ascii_lowercase().contains("success") {
            let reason = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                "pm clear 未返回 Success".to_string()
            };
            return Err(format!("清除 {pkg} 数据失败: {reason}"));
        }
        Ok(format!("已清除 {pkg} 数据"))
    })
    .join()
    .map_err(|_| "清除应用数据线程异常".to_string())?
}

/// 强杀并冷重启当前应用（`am force-stop` + 解析主入口 `am start`，解析不到时回落 `monkey`）。
#[tauri::command]
async fn device_restart_app(
    state: State<'_, AppState>,
    serial: String,
    pkg: String,
) -> Result<String, String> {
    let pkg = validate_pkg_arg(&pkg)?;
    let adb = adb_of(&state)?;
    std::thread::spawn(move || {
        let stop = adb_run_quiet(&adb, &serial, &["shell", "am", "force-stop", &pkg])?;
        if !stop.status.success() {
            return Err(format!(
                "强杀 {pkg} 失败: {}",
                String::from_utf8_lossy(&stop.stderr).trim()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(180));

        // 优先用 package resolve-activity 找主 LAUNCHER 入口并 am start
        let mut launched = false;
        if let Ok(res) = adb_run_quiet(
            &adb,
            &serial,
            &["shell", "cmd", "package", "resolve-activity", "--brief", &pkg],
        ) {
            let txt = String::from_utf8_lossy(&res.stdout).replace('\r', "");
            if let Some(comp) = parse_resolved_component(&txt) {
                if let Ok(st) = adb_run_quiet(&adb, &serial, &["shell", "am", "start", "-n", &comp])
                {
                    let out_s = String::from_utf8_lossy(&st.stdout);
                    if st.status.success() && !out_s.contains("Error:") {
                        launched = true;
                    }
                }
            }
        }
        if !launched {
            let mk = adb_run_quiet(
                &adb,
                &serial,
                &[
                    "shell",
                    "monkey",
                    "-p",
                    &pkg,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
            )?;
            let out_s = String::from_utf8_lossy(&mk.stdout);
            if !mk.status.success() || out_s.contains("No activities found") {
                let err_s = String::from_utf8_lossy(&mk.stderr);
                return Err(format!(
                    "已强杀 {pkg}，但未能自动拉起（可能无桌面启动入口）：{}",
                    err_s.trim()
                ));
            }
        }
        Ok(format!("已重启 {pkg}"))
    })
    .join()
    .map_err(|_| "重启应用线程异常".to_string())?
}

#[tauri::command]
fn debug_info(state: State<'_, AppState>, serial: String) -> Result<String, String> {
    let adb = adb_of(&state)?;
    debug::info(&adb, &serial)
}

/// 查应用入口（启动页 / scheme / 网页链接）。调试面板和 agent 共用。
#[tauri::command]
fn debug_app_info(state: State<'_, AppState>, serial: String, pkg: String) -> Result<String, String> {
    let adb = adb_of(&state)?;
    debug::app_info(&adb, &serial, &pkg)
}

/// 现场快照：截图 + 日志 + 页面 + 设备信息，落成 md + png，返回可直接贴的 Markdown。
#[tauri::command]
fn debug_snapshot(state: State<'_, AppState>, serial: String) -> Result<String, String> {
    let adb = adb_of(&state)?;
    let dir = {
        paths::data().join("screenshots")
    };
    debug::snapshot(&adb, &serial, &dir)
}

/// 拖进来的文件：apk 直接装，其它推到 Download 然后让设备上的应用打开。
///
/// 打开这一步必须走 MediaStore 的 content:// URI——
/// 直接 file:// 在 Android 7+ 会因为 StrictMode 被接收方拒掉。
/// 所以顺序是：push → 广播触发媒体扫描 → 查出 _id → VIEW content://media/external/file/<id>。
fn mime_of(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "3gp" => "video/3gpp",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "xml" => "text/xml",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

#[tauri::command]
async fn drop_file(
    state: State<'_, AppState>,
    serial: String,
    avd: String,
    path: String,
) -> Result<serde_json::Value, String> {
    let adb = checked_device(&state, &avd, &serial)?.adb;
    let src = std::path::Path::new(&path);
    if !src.is_file() {
        return Err("拖进来的不是文件".into());
    }
    let fname = src
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("文件名无法解析")?
        .to_string();
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let run = |args: Vec<String>| -> Result<String, String> {
        let out = crate::host::background(&adb)
            .args(["-s", &serial])
            .args(&args)
            .output()
            .map_err(|e| format!("adb 调用失败: {e}"))?;
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    };

    // ---- apk：直接装 ----
    if ext == "apk" {
        let out = run(vec!["install".into(), "-r".into(), path.clone()])?;
        if out.contains("Success") {
            return Ok(serde_json::json!({ "action": "install", "name": fname, "detail": "已安装" }));
        }
        return Err(out.trim().to_string());
    }

    // ---- 其它：推到 Download，重名就加后缀 ----
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    let mut target = fname.clone();
    for i in 1..50 {
        let probe = run(vec![
            "shell".into(),
            format!("[ -e \"/sdcard/Download/{target}\" ] && echo yes || echo no"),
        ])?;
        if !probe.contains("yes") {
            break;
        }
        target = if ext.is_empty() {
            format!("{stem}-{i}")
        } else {
            format!("{stem}-{i}.{ext}")
        };
    }

    let dest = format!("/sdcard/Download/{target}");
    let out = run(vec!["push".into(), path.clone(), dest.clone()])?;
    if !out.contains("pushed") {
        return Err(format!("推送失败: {}", out.trim()));
    }

    // 触发媒体扫描，让相册/文件列表能看到
    let _ = run(vec![
        "shell".into(),
        format!(
            "am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d \"file://{dest}\" >/dev/null"
        ),
    ]);

    // 查出 MediaStore 的 _id，拼成 content:// URI
    let safe = target.replace('\'', "");
    let mut id = String::new();
    for _ in 0..6 {
        std::thread::sleep(std::time::Duration::from_millis(350));
        let q = run(vec![
            "shell".into(),
            format!(
                "content query --uri content://media/external/file --projection _id --where \"_display_name='{safe}'\""
            ),
        ])?;
        if let Some(pos) = q.find("_id=") {
            let rest = &q[pos + 4..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                id = digits;
                break;
            }
        }
    }

    let mime = mime_of(&ext);
    if !id.is_empty() && mime != "application/octet-stream" {
        let _ = run(vec![
            "shell".into(),
            format!(
                "am start -a android.intent.action.VIEW -d content://media/external/file/{id} -t {mime} >/dev/null"
            ),
        ]);
        return Ok(serde_json::json!({
            "action": "open", "name": target, "detail": format!("已推到 {dest} 并打开")
        }));
    }

    // 没有对应应用：打开系统的「文件」应用，至少让用户能自己点
    let _ = run(vec![
        "shell".into(),
        "am start -n com.google.android.documentsui/com.android.documentsui.LauncherActivity >/dev/null"
            .into(),
    ]);
    Ok(serde_json::json!({
        "action": "push", "name": target, "detail": format!("已推到 {dest}")
    }))
}

/// 校验设备侧 `/dev/uhid` 检测命令输出。
/// Docker/Redroid 或精简内核常见 `/dev/uhid` 节点存在但 `open` 返回 ENODEV/EACCES，
/// 如果不先探测就发 `UhidCreate`，scrcpy-server 的 Controller 会直接抛 IOException 崩溃并导致投屏无限重连。
fn parse_uhid_probe(stdout: &str, stderr: &str) -> Result<(), String> {
    if stdout.contains("__UHID_OK__") {
        return Ok(());
    }
    let reason = format!("{stdout} {stderr}").trim().to_string();
    if reason.is_empty() {
        Err("设备不支持 /dev/uhid，已回退到普通键盘注入".into())
    } else {
        Err(format!("设备不支持 /dev/uhid（{reason}），已回退到普通键盘注入"))
    }
}

fn device_supports_uhid(adb: &str, serial: &str) -> Result<(), String> {
    let out = crate::host::background(adb)
        .args([
            "-s",
            serial,
            "shell",
            "sh -c 'test -c /dev/uhid && exec 3<>/dev/uhid && echo __UHID_OK__'",
        ])
        .output()
        .map_err(|e| format!("检测 /dev/uhid 失败: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_uhid_probe(&stdout, &stderr)
}

/// 建一个 UHID 虚拟键盘。
/// 注意：
/// 1) 先在设备上探测 `/dev/uhid` 是否真能打开（Redroid 等容器设备会报 ENODEV/EACCES，
///    直接发 UhidCreate 会把 scrcpy-server 整个打崩）；
/// 2) 设备侧注册后要等一会儿 InputReader 才会挂上，太早发按键会丢——
///    实测要 ~1 秒以上，这里让前端创建后稍等再用。
#[tauri::command]
async fn uhid_start(state: State<'_, AppState>, serial: String, stream_id: u64) -> Result<u16, String> {
    let adb = {
        let g = state.sdk.lock().unwrap();
        let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
        sdk.adb.clone()
    };
    let ser_check = serial.clone();
    std::thread::spawn(move || device_supports_uhid(&adb, &ser_check))
        .join()
        .map_err(|_| "UHID 探测线程异常".to_string())??;

    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut g = state.streams.lock().unwrap();
    let s = g.get_mut(&serial).filter(|s| s.accepts(stream_id)).ok_or("该实例没有推流会话")?;
    let tx = s.ctrl_tx.as_ref().ok_or("control 通道未建立")?;
    tx.send(CtrlMsg::UhidCreate { id })
        .map_err(|_| "control 写线程已退出".to_string())?;
    s.uhid_id = id;
    Ok(id)
}

/// 用虚拟键盘敲一个键：mods 是 HID 修饰位（Ctrl=1 Shift=2 Alt=4 Meta=8），usage 是 HID 键码。
#[tauri::command]
fn uhid_key(
    state: State<'_, AppState>,
    serial: String,
    stream_id: u64,
    mods: u8,
    usage: u8,
) -> Result<(), String> {
    let (tx, id) = {
        let g = state.streams.lock().unwrap();
        let s = g.get(&serial).filter(|s| s.accepts(stream_id)).ok_or("投屏已切换")?;
        if s.uhid_id == 0 {
            return Err("虚拟键盘还没创建".into());
        }
        (s.ctrl_tx.clone().ok_or("control 通道未建立")?, s.uhid_id)
    };
    external::takeover(&serial);
    crate::plugin_agent::ARBITER.record_user_input(&serial);
    let down = [mods, 0, usage, 0, 0, 0, 0, 0];
    let up = [0; 8];
    tx.send(CtrlMsg::UhidInput { id, report: down })
        .map_err(|_| "control 写线程已退出".to_string())?;
    std::thread::sleep(std::time::Duration::from_millis(14));
    tx.send(CtrlMsg::UhidInput { id, report: up })
        .map_err(|_| "control 写线程已退出".to_string())
}

/// 销毁虚拟键盘（断开投屏前调用，别在设备上留一堆幽灵键盘）
#[tauri::command]
fn uhid_stop(state: State<'_, AppState>, serial: String, stream_id: u64) -> Result<(), String> {
    let mut g = state.streams.lock().unwrap();
    let s = match g.get_mut(&serial).filter(|s| s.accepts(stream_id)) {
        Some(s) => s,
        None => return Ok(()),
    };
    if s.uhid_id == 0 {
        return Ok(());
    }
    let id = s.uhid_id;
    s.uhid_id = 0;
    if let Some(tx) = s.ctrl_tx.as_ref() {
        let _ = tx.send(CtrlMsg::UhidDestroy { id });
    }
    Ok(())
}

// 只取原连接的发送端，后续操作（尤其按键抬起前的等待）不持有所有设备的锁。
fn input_sender(
    state: &AppState, serial: &str, stream_id: u64, user_input: bool,
) -> Result<std::sync::mpsc::Sender<CtrlMsg>, String> {
    let tx = state.streams.lock().unwrap().get(serial)
        .filter(|s| s.accepts(stream_id))
        .and_then(|s| s.ctrl_tx.clone())
        .ok_or("投屏已切换或控制通道未建立")?;
    if user_input {
        external::takeover(serial);
        crate::plugin_agent::ARBITER.record_user_input(serial);
    }
    Ok(tx)
}

/// 注入一次完整按键（自动补上抬起动作）。
#[tauri::command]
fn sc_key(
    state: State<'_, AppState>,
    serial: String,
    stream_id: u64,
    code: u32,
    meta: Option<u32>,
    shift: Option<bool>,
) -> Result<(), String> {
    let mut m = meta.unwrap_or(0);
    if shift.unwrap_or(false) {
        m |= scrcpy::META_SHIFT;
    }
    let tx = input_sender(&state, &serial, stream_id, true)?;
    tx.send(CtrlMsg::Key { action: 0, code, repeat: 0, meta: m })
        .map_err(|_| "control 写线程已退出".to_string())?;
    std::thread::sleep(std::time::Duration::from_millis(12));
    tx.send(CtrlMsg::Key { action: 1, code, repeat: 0, meta: m })
        .map_err(|_| "control 写线程已退出".to_string())
}

/// 注入文本（仅 ASCII 可靠）。
#[tauri::command]
fn sc_text(state: State<'_, AppState>, serial: String, stream_id: u64, text: String) -> Result<(), String> {
    let tx = input_sender(&state, &serial, stream_id, true)?;
    tx.send(CtrlMsg::Text(text))
        .map_err(|_| "control 写线程已退出".to_string())
}

/// 写设备剪贴板；paste=true 时让设备立刻粘贴一次。
#[tauri::command]
fn sc_clipboard(
    state: State<'_, AppState>,
    serial: String,
    stream_id: u64,
    text: String,
    paste: Option<bool>,
) -> Result<(), String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tx = input_sender(&state, &serial, stream_id, true)?;
    tx.send(CtrlMsg::Clipboard { seq, text, paste: paste.unwrap_or(false) })
        .map_err(|_| "control 写线程已退出".to_string())
}

/// 触摸：action 0=DOWN 1=UP 2=MOVE 3=CANCEL，坐标基于视频帧尺寸。
/// **必须带 serial**：否则多实例时输入会送到错误的那台设备上。
#[tauri::command]
fn touch(
    state: State<'_, AppState>,
    serial: String,
    stream_id: u64,
    action: u8,
    x: i32,
    y: i32,
    w: u16,
    h: u16,
) -> Result<(), String> {
    let tx = input_sender(&state, &serial, stream_id, action < 2)?;
    tx.send(CtrlMsg::Touch { action, x, y, w, h })
        .map_err(|_| "control 写线程已退出".to_string())
}

#[tauri::command]
fn scroll(
    state: State<'_, AppState>,
    serial: String,
    stream_id: u64,
    x: i32,
    y: i32,
    w: u16,
    h: u16,
    v: i16,
) -> Result<(), String> {
    let tx = input_sender(&state, &serial, stream_id, true)?;
    tx.send(CtrlMsg::Scroll { x, y, w, h, v })
        .map_err(|_| "control 写线程已退出".to_string())
}

/// 前端轮询取包。带 serial 才能从对应实例的队列里取。
#[tauri::command]
fn poll_packets(state: State<'_, AppState>, serial: String, max: usize) -> Vec<scrcpy::ScPacket> {
    let mut g = state.streams.lock().unwrap();
    let s = match g.get_mut(&serial) {
        Some(s) => s,
        None => return vec![],
    };
    let n = max.min(s.queue.len());
    s.queue.drain(0..n).collect()
}

/// 取音频包。和视频用同一套轮询模型：事件无历史，队列才不丢包。
#[tauri::command]
fn poll_audio(state: State<'_, AppState>, serial: String, max: usize) -> Vec<scrcpy::ScPacket> {
    let mut g = state.streams.lock().unwrap();
    let s = match g.get_mut(&serial) {
        Some(s) => s,
        None => return vec![],
    };
    let n = max.min(s.aqueue.len());
    s.aqueue.drain(0..n).collect()
}

#[tauri::command]
fn sc_acodec(state: State<'_, AppState>, serial: String) -> String {
    let g = state.streams.lock().unwrap();
    g.get(&serial).map(|s| s.acodec.clone()).unwrap_or_default()
}

#[tauri::command]
fn sc_meta(state: State<'_, AppState>, serial: String) -> Option<scrcpy::StreamMeta> {
    let g = state.streams.lock().unwrap();
    g.get(&serial).and_then(|s| s.meta.clone())
}

#[tauri::command]
fn stop_stream(state: State<'_, AppState>, serial: String, stream_id: u64) {
    stop_matching_stream(&state, &serial, Some(stream_id));
}

/// 设备断开、快照恢复等操作按设备收尾。来自界面的请求必须同时匹配连接代号。
fn stop_session(state: &AppState, serial: &str) {
    stop_matching_stream(state, serial, None);
    stop_matching_preview(state, serial, None);
}

fn stop_matching_stream(state: &AppState, serial: &str, expected: Option<u64>) {
    let mut g = match state.streams.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if let Some(s) = g.get_mut(serial) {
        if expected.is_some_and(|id| id != s.id) { return; }
        s.stop.store(true, Ordering::Relaxed);
        ws_stream::bus().clear_serial(&format!("{serial}@{}", s.id));
        s.dead = true;
        // 先关队列入口，让写线程自然退出，再拆 socket
        s.ctrl_tx = None;
        if let Some(st) = s.stream.take() {
            scrcpy::shutdown(&st);
        }
        if let Some(mut c) = s.ctrl.take() {
            // 真机收尾：未勾选「断开自动锁屏」但之前是熄屏投屏时主动亮回手机屏幕；
            // 勾选了「断开自动锁屏」时再补发一次熄屏作为双保险。
            if !serial.starts_with("emulator-") {
                let o = scrcpy::opts();
                if !o.readonly {
                    if o.power_off_on_close {
                        let _ = scrcpy::send_display_power(&mut c, false);
                    } else if o.turn_screen_off {
                        let _ = scrcpy::send_display_power(&mut c, true);
                    }
                }
            }
            scrcpy::shutdown(&c);
        }
    }
    g.remove(serial);
}

/* ---------- screencap 兜底通道 ---------- */

#[tauri::command]
async fn start_preview(
    app: AppHandle, state: State<'_, AppState>, serial: String, avd: String, stream_id: u64,
) -> Result<(), String> {
    let adb = checked_device(&state, &avd, &serial)?.adb;
    let stop = Arc::new(AtomicBool::new(false));
    let slot = Preview { id: stream_id, stop: stop.clone(), latest: None };
    let mut previews = state.preview.lock().unwrap();
    if previews.get(&serial).is_some_and(|p| p.id > stream_id) {
        return Err("过期的截图请求".into());
    }
    if let Some(old) = previews.insert(serial.clone(), slot) {
        old.stop.store(true, Ordering::Relaxed);
    }
    screen::spawn(app, adb, serial, stream_id, stop);
    Ok(())
}

fn stop_matching_preview(state: &AppState, serial: &str, expected: Option<u64>) {
    let mut slots = state.preview.lock().unwrap();
    if expected.is_some_and(|id| slots.get(serial).map(|s| s.id) != Some(id)) { return; }
    if let Some(old) = slots.remove(serial) {
        old.stop.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
fn stop_preview(state: State<'_, AppState>, serial: String, stream_id: u64) {
    stop_matching_preview(&state, &serial, Some(stream_id));
}

#[tauri::command]
fn grab_frame(state: State<'_, AppState>, serial: String, stream_id: u64) -> Option<screen::Frame> {
    let g = state.preview.lock().unwrap();
    g.get(&serial).filter(|s| s.id == stream_id)?.latest.clone()
}

/// 只在用户主动点击时抓取一张图。使用与 Agent 相同的超时、PNG 校验与设备绑定检查。
#[tauri::command]
async fn preview_once(state: State<'_, AppState>, serial: String, avd: String) -> Result<String,String> {
    use base64::Engine as _;
    let adb = checked_device(&state, &avd, &serial)?.adb;
    tokio::task::spawn_blocking(move || {
        let png = ui::screenshot(&adb, &serial, ui::Budget::new(&AtomicBool::new(false)))?;
        Ok(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)))
    }).await.map_err(|e|e.to_string())?
}

/// 开机之后把桌面「叫醒」一次。
///
/// 为什么需要：设备启动时，桌面进程经常比用户存储解锁更早起来，此时它读不到
/// `/data/user/0/<launcher>/databases/launcher_*.db`——logcat 里是
/// `mkdir failed: errno 126 (Required key not available)`，也就是加密密钥还没就绪。
/// 于是它建了一个空工作区、只画壁纸；等用户解锁之后它也不会重新读库，
/// 结果每次启动都是一片空桌面。
///
/// 实测：空桌面时 uiautomator 只剩 4 个节点、没有任何图标，而库里其实有 8 条记录；
/// 重启一次桌面（force-stop + HOME）之后 61 个节点全部恢复。
///
/// 所以这里等 `sys.boot_completed` 和 `sys.user.0.ce_available` 都就绪再动手，
/// 避免把还没起来的桌面又打一顿；整个过程在后台线程里跑，不阻塞界面。
/// 只在「由本进程启动的实例」上调用（见前端 refresh），认领已在跑的实例不打扰它。
#[tauri::command]
fn settle_home(
    app: AppHandle,
    state: State<'_, AppState>,
    serial: String,
    avd: Option<String>,
) -> Result<(), String> {
    let sdk = {
        let g = state.sdk.lock().unwrap();
        g.clone().ok_or("未找到 Android SDK")?
    };
    let adb = sdk.adb.clone();

    fn sh(adb: &str, serial: &str, cmd: &str) -> String {
        crate::host::background(adb)
            .args(["-s", serial, "shell", cmd])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
        let mut booted_at: Option<std::time::Instant> = None;
        loop {
            if std::time::Instant::now() > deadline {
                return;
            }
            if booted_at.is_none() && sh(&adb, &serial, "getprop sys.boot_completed") == "1" {
                booted_at = Some(std::time::Instant::now());
            }
            if let Some(t0) = booted_at {
                let ce = sh(&adb, &serial, "getprop sys.user.0.ce_available");
                // 属性就绪就动手；有些镜像没有这个属性（一直为空），20 秒后也别死等
                if ce == "true" || ce == "1" || t0.elapsed() > std::time::Duration::from_secs(20) {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let Some(_) = booted_at else { return };

        /* 设备内的系统代理。用 10.0.2.2（模拟器给宿主 loopback 的别名），
           因为设备里的 127.0.0.1 是设备自己。
           没有代理时显式清成 :0，免得沿用上一次残留的设置，让人以为"网不通"。 */
        match crate::host::active_proxy().and_then(|(p, _)| crate::host::device_proxy_addr(&p)) {
            Some(addr) => {
                sh(&adb, &serial, &format!("settings put global http_proxy {addr}"));
            }
            None => {
                let _ = sh(&adb, &serial, "settings put global http_proxy :0");
            }
        }

        // 解析实例名与 AVD 目录，供首次启动系统设置与预装 APK 使用
        let avd_name = avd
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| avd::avd_of_serial(&sdk, &serial));
        let avd_dir = if !avd_name.trim().is_empty() && !sdk.avd_home.is_empty() {
            Some(std::path::PathBuf::from(&sdk.avd_home).join(format!("{avd_name}.avd")))
        } else {
            None
        };

        // 1) 新建实例首次开机：应用系统设置（语言、时区、飞行模式、常亮无锁屏、精简 Google 预装应用）
        if let Some(dir) = avd_dir.as_deref() {
            if preinstall::is_first_boot_pending(dir) {
                let is_gapi = avd::is_google_apis_avd(&sdk, &avd_name);
                let app_ev = app.clone();
                let name_ev = avd_name.clone();
                let restarted = preinstall::run_first_boot_setup(
                    &adb,
                    &serial,
                    &avd_name,
                    dir,
                    is_gapi,
                    move |text, done| {
                        emit_both(
                            &app_ev,
                            "preinstall-progress",
                            serde_json::json!({ "avd": name_ev, "text": text, "done": done }),
                        );
                    },
                );
                // 若语言切换触发了 stop; start 重载框架，主动拆掉旧推流会话并通知前端重连，
                // 避免旧 scrcpy-server 持有失效的 Binder 句柄（DeadSystemException）导致画面冻死。
                if restarted {
                    if let Some(st) = app.try_state::<AppState>() {
                        let id = st.streams.lock().unwrap().get(&serial).map(|s| s.id);
                        if let Some(id) = id {
                            stop_matching_stream(&st, &serial, Some(id));
                            emit_both(&app, "sc-lost", serde_json::json!({"serial":serial,"streamId":id}));
                        }
                    }
                }
            }
        }

        // 2) 给首屏一点时间画完再重启桌面，同时让刚生效的语言与精简后的图标立即刷新
        std::thread::sleep(std::time::Duration::from_millis(800));
        sh(
            &adb,
            &serial,
            "am force-stop com.google.android.apps.nexuslauncher; am force-stop com.android.launcher3",
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        sh(&adb, &serial, "input keyevent KEYCODE_HOME");

        // 3) 首次预装。助手仅在新建时勾选后安装并启用。
        if let Some(dir) = avd_dir.as_deref() {
            if preinstall::is_pending(dir) {
                let app_ev = app.clone();
                let name_ev = avd_name.clone();
                preinstall::run_first_boot_install(&adb, &serial, &avd_name, dir, move |text, done| {
                    emit_both(
                        &app_ev,
                        "preinstall-progress",
                        serde_json::json!({ "avd": name_ev, "text": text, "done": done }),
                    );
                });
            }
        }
    });
    Ok(())
}

/// 任意 adb shell。**只在 debug 构建可用**：
/// 这是把设备上的 shell 完全交出去，正式构建里不该存在这个入口。
#[tauri::command]
fn adb_shell(state: State<'_, AppState>, serial: String, cmd: String) -> Result<String, String> {
    if !cfg!(debug_assertions) {
        return Err("adb_shell 只在调试构建可用".into());
    }
    let g = state.sdk.lock().unwrap();
    let sdk = g.as_ref().ok_or("未找到 Android SDK")?;
    let out = crate::host::background(&sdk.adb)
        .args(["-s", &serial, "shell", &cmd])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

#[tauri::command]
fn debug_log(state: State<'_, AppState>, msg: String) {
    if msg.starts_with("boot") {
        state.frontend_ready.store(true, Ordering::Relaxed);
    }
    cast_log::frontend(&msg);
}

/// 总是关闭本程序的服务。仅在明确选择停止时处理指定的本地模拟器。
fn cleanup_children(app: &AppHandle) {
    let st = match app.try_state::<AppState>() {
        Some(s) => s,
        None => return,
    };

    // 关掉所有实例的推流会话（多实例：逐个关）
    if let Ok(mut g) = st.streams.lock() {
        for (_, s) in g.iter_mut() {
            s.stop.store(true, Ordering::Relaxed);
            s.dead = true;
            s.ctrl_tx = None;
            if let Some(st) = s.stream.take() {
                scrcpy::shutdown(&st);
            }
            if let Some(c) = s.ctrl.take() {
                scrcpy::shutdown(&c);
            }
        }
        g.clear();
    }
    ui::close_forwards(None);
    // 常驻 adb track-devices 与实时 logcat 也要收尾，否则每次重启都留孤儿 adb 进程
    crate::host::stop_services();
    debug::stop_all_logcats();

    let targets = std::mem::take(&mut *st.stop_on_exit.lock().unwrap());
    if targets.is_empty() {
        return; // 丢弃 Child 句柄不会终止模拟器。
    }

    let sdk = st.sdk.lock().unwrap().clone();
    let adb = sdk.as_ref().map(|s|s.adb.clone());

    let pairs: Vec<(String, Child)> = st.procs.lock().unwrap().drain()
        .filter(|(name,_)| targets.contains(name)).collect();

    /* 1) 请求优雅关闭（adb emu kill 会触发模拟器自己保存快照并退出）。
       这里刻意不调 avd::list_devices：它会重新拉起 track-devices 的后台线程，
       避免在退出阶段重启设备监听。改成直接问设备自己叫什么，
       顺便能确认这台设备确实是我们的实例，不会误杀用户另开的模拟器。 */
    if let Some(adb) = adb.as_deref() {
        let listed = crate::host::background(adb)
            .arg("devices")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        for line in listed.lines() {
            let serial = match line.split_whitespace().next() {
                Some(s) if s.starts_with("emulator-") => s.to_string(),
                _ => continue,
            };
            if !line.contains("device") {
                continue;
            }
            let name = crate::host::background(adb)
                .args(["-s", &serial, "emu", "avd", "name"])
                .output()
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string()
                })
                .unwrap_or_default();
            if name.is_empty() || !targets.contains(&name) {
                continue;
            }
            let _ = crate::host::background(adb)
                .args(["-s", &serial, "emu", "kill"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .output();
        }
    }

    wait_for_snapshot(pairs, sdk.as_ref());
}

/// 前端 3 秒内没有上报启动成功时，重载一次；仍失败则把窗口换成可读的错误说明，
/// 避免用户只看到一片白。
const ERROR_PAGE_JS: &str = r#"
document.body.innerHTML = '<div style="font:14px/1.7 system-ui,sans-serif;color:#E8EAED;background:#101114;padding:40px;height:100vh;box-sizing:border-box">'
 + '<h2 style="font-size:16px;font-weight:500;margin:0 0 12px">界面没能加载</h2>'
 + '<p style="color:#9BA1AB;margin:0 0 10px">WebView2 的本地配置目录可能已损坏（反复强制结束进程会造成这种情况）。</p>'
 + '<p style="color:#6B7280;font-size:12px;margin:0 0 20px">关闭应用，检查 data/webview 是否可写后重新打开。</p>'
 + '<button onclick="location.reload()" style="height:32px;padding:0 16px;background:#8B7CF6;color:#fff;border:none;border-radius:6px;cursor:pointer;font-size:13px">重试</button>'
 + '</div>';
"#;

fn spawn_render_guard(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(3000));
        let ready = || app.state::<AppState>().frontend_ready.load(Ordering::Relaxed);
        if ready() {
            return;
        }
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.eval("location.reload()");
        }
        std::thread::sleep(std::time::Duration::from_millis(5000));
        if ready() {
            return;
        }
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.eval(ERROR_PAGE_JS);
        }
        reveal_main_window(&app);
    });
}

/// 插件页面用的 CSP。
///
/// 故意**一个 'self' 都不给**：插件跑在 `sandbox="allow-scripts"` 的 iframe 里，
/// 没有 `allow-same-origin`，它的来源是「不透明来源」（opaque origin），
/// CSP 里的 'self' 永远匹配不上——写了也没用，反而会让人以为能加载外部文件。
/// 所以这一版插件是**单文件 HTML**：样式和脚本全部内联。
///
/// `connect-src 'none'` 是真正的边界：插件就算绕过宿主 API，也没法 fetch 出去，
/// 拿不到把屏幕内容外传的通道。
/// `img-src` 只放行 `data:` 和插件自己的 host——远程图片（`https://…`）仍然被挡，
/// 所以拿图片做外联和跟踪这条路是堵死的。
pub(crate) const PLUGIN_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; \
style-src 'unsafe-inline'; \
img-src 'self' data: http://qgenieplug.localhost; \
font-src 'self' data: http://qgenieplug.localhost; \
connect-src 'none'; base-uri 'none'; form-action 'none'";

/// 主窗口几何状态（落盘到 `data/config/window.json`）。
/// 只有保存并恢复窗口尺寸与最大化状态，舞台和侧栏重启后才不会因为窗口退回 1440×900 而被挤偏。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct WinGeom {
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    has_pos: bool,
    #[serde(default)]
    maximized: bool,
}

fn win_geom_path() -> std::path::PathBuf {
    crate::paths::config().join("window.json")
}

fn load_win_geom_from(path: &std::path::Path) -> Option<WinGeom> {
    let txt = std::fs::read_to_string(path).ok()?;
    let g: WinGeom = serde_json::from_str(txt.trim_start_matches('\u{feff}').trim()).ok()?;
    if g.width < 800 || g.height < 500 || g.width > 16384 || g.height > 16384 {
        if !g.maximized {
            return None;
        }
    }
    Some(g)
}

fn save_win_geom_to(path: &std::path::Path, g: &WinGeom) {
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let Ok(s) = serde_json::to_string_pretty(g) else { return };
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp.{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp_os);
    if std::fs::write(&tmp, s).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

static WIN_GEOM_CACHE: std::sync::OnceLock<std::sync::Mutex<(WinGeom, std::time::Instant)>> =
    std::sync::OnceLock::new();

fn record_win_geom(window: &tauri::Window, force_flush: bool) {
    if window.label() != "main" {
        return;
    }
    // 主窗未正式现身前（visible:false + restore_win_geom 期间）不记录，
    // 防止启动初始尺寸/位置把用户保存的 window.json 覆盖漂移。
    if !window.state::<AppState>().main_revealed.load(Ordering::Relaxed)
        || !window.is_visible().unwrap_or(false)
    {
        return;
    }
    if window.is_minimized().unwrap_or(false) {
        return;
    }
    let maximized = window.is_maximized().unwrap_or(false);
    let cell = WIN_GEOM_CACHE.get_or_init(|| {
        let init = load_win_geom_from(&win_geom_path()).unwrap_or_default();
        std::sync::Mutex::new((init, std::time::Instant::now() - std::time::Duration::from_secs(5)))
    });
    let Ok(mut guard) = cell.lock() else { return };
    let mut next = guard.0.clone();
    next.maximized = maximized;
    if !maximized {
        if let Ok(sz) = window.inner_size() {
            if sz.width >= 900 && sz.height >= 550 {
                next.width = sz.width;
                next.height = sz.height;
            }
        }
        if let Ok(pos) = window.outer_position() {
            // Windows 最小化/过渡态可能上报 -32000 异常坐标，直接过滤
            if pos.x > -16000 && pos.y > -16000 {
                next.x = pos.x;
                next.y = pos.y;
                next.has_pos = true;
            }
        }
    }
    let changed = next != guard.0;
    let mode_flipped = next.maximized != guard.0.maximized;
    guard.0 = next.clone();
    let due = guard.1.elapsed() >= std::time::Duration::from_millis(400);
    if (changed && (due || mode_flipped)) || (force_flush && (next.width >= 900 || next.maximized)) {
        guard.1 = std::time::Instant::now();
        save_win_geom_to(&win_geom_path(), &next);
    }
}

fn apply_saved_win_pos(window: &tauri::WebviewWindow, g: &WinGeom) -> bool {
    if !g.has_pos {
        return false;
    }
    // 确认恢复坐标至少落在某块当前在线显示器内，防止拔掉副屏后窗口飞到屏幕外
    let on_screen = window
        .available_monitors()
        .map(|ms| {
            ms.iter().any(|m| {
                let mp = m.position();
                let ms = m.size();
                let right = mp.x + ms.width as i32;
                let bottom = mp.y + ms.height as i32;
                g.x + 80 > mp.x && g.x < right - 80 && g.y + 40 > mp.y && g.y < bottom - 40
            })
        })
        .unwrap_or(false);
    if on_screen {
        let _ = window.set_position(tauri::PhysicalPosition::new(g.x, g.y));
        return true;
    }
    false
}

/// 在主窗隐藏期间恢复上次尺寸与坐标；返回是否需要最大化（延迟到现身时执行，避免提前露窗）。
fn restore_win_geom(window: &tauri::WebviewWindow) -> bool {
    let Some(g) = load_win_geom_from(&win_geom_path()) else {
        let _ = window.center();
        return false;
    };
    if g.width >= 900 && g.height >= 550 {
        let _ = window.set_size(tauri::PhysicalSize::new(g.width, g.height));
    }
    if !apply_saved_win_pos(window, &g) {
        let _ = window.center();
    }
    g.maximized
}

/// 界面完全就绪后一次性现身主窗口并关闭无边框启动图标窗（幂等）。
fn reveal_main_window(app: &AppHandle) {
    let st = app.state::<AppState>();
    st.frontend_ready.store(true, Ordering::Relaxed);
    if st.main_revealed.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        if st.pending_maximize.load(Ordering::Relaxed) {
            let _ = w.maximize();
            let _ = w.show();
        } else {
            if let Some(g) = load_win_geom_from(&win_geom_path()) {
                let _ = apply_saved_win_pos(&w, &g);
            }
            let _ = w.show();
        }
        let _ = w.set_focus();
    }
    if let Some(sp) = app.get_webview_window("splash") {
        let _ = sp.close();
    }
}

/// 前端全部初始化完成后调用：关闭启动图标窗并在最终坐标一次性显示主窗口（零偏移）。
#[tauri::command]
fn app_ready(app: AppHandle) {
    reveal_main_window(&app);
}

/// 统一 WebUI RPC 分发器：直接复用主进程的全部 Tauri 命令逻辑（兼容 camelCase 与 snake_case 入参）。
fn arg_opt<T: serde::de::DeserializeOwned>(
    args: &serde_json::Value,
    k1: &str,
    k2: &str,
) -> Option<T> {
    let v = args.get(k1).or_else(|| if k2.is_empty() { None } else { args.get(k2) })?;
    if v.is_null() {
        return None;
    }
    serde_json::from_value(v.clone()).ok()
}

fn arg_req<T: serde::de::DeserializeOwned>(
    args: &serde_json::Value,
    k1: &str,
    k2: &str,
) -> Result<T, String> {
    let v = args
        .get(k1)
        .or_else(|| if k2.is_empty() { None } else { args.get(k2) })
        .ok_or_else(|| format!("缺少参数：{k1}"))?;
    serde_json::from_value(v.clone()).map_err(|e| format!("参数 {k1} 格式错误: {e}"))
}

fn to_val<T: serde::Serialize>(v: T) -> Result<serde_json::Value, String> {
    serde_json::to_value(v).map_err(|e| format!("序列化返回值失败: {e}"))
}

pub(crate) fn dispatch_web_rpc(
    app: &AppHandle,
    cmd: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let st = app.state::<AppState>();
    use tauri::async_runtime::block_on as run_async;

    match cmd {
        // ---- 桌面窗口专属命令（WebUI 模式优雅降级） ----
        "app_ready" | "window_theme" | "set_title" => Ok(serde_json::Value::Null),
        "window_is_minimized" | "autostart_get" => Ok(serde_json::json!(false)),
        "autostart_set" => Ok(serde_json::json!(false)),
        "quit_app" => Err("WebUI 模式不支持远程关闭宿主机 Qgenie 主程序".into()),
        "open_path" | "open_download_dir" | "preinstall_open_dir" | "webui_open_browser" | "mcp_open_config" | "skills_open_dir" => {
            Err("远程 WebUI 模式无法直接弹出宿主机窗口，请在网页端操作".into())
        }
        "pick_file" | "pick_folder" => Err("WebUI 模式请使用浏览器上传功能".into()),
        "dbg_eval" | "adb_shell" => Err("出于安全考虑，WebUI 禁止直接执行任意脚本或裸 shell".into()),

        // ---- 基础环境与 WebUI 配置 ----
        "debug_log" => {
            debug_log(st, arg_opt(&args, "msg", "").unwrap_or_default());
            Ok(serde_json::Value::Null)
        }
        "env_info" => {
            let mut v = env_info(st);
            if let Some(obj) = v.as_object_mut() {
                obj.insert("webMode".into(), serde_json::json!(true));
            }
            Ok(v)
        }
        "probe_env" => to_val(run_async(probe_env(st))?),
        "webui_status" => to_val(webui_status()),
        "webui_config_set" => to_val(webui_config_set(
            app.clone(),
            arg_req(&args, "enabled", "")?,
            arg_req(&args, "bindMode", "bind_mode")?,
            arg_req(&args, "port", "")?,
            arg_opt(&args, "token", "").unwrap_or_default(),
            arg_opt(&args, "mcpEnabled", "mcp_enabled"),
            arg_opt(&args, "externalEnabled", "external_enabled"),
            arg_opt(&args, "externalAllowShell", "external_allow_shell"),
            arg_opt(&args, "externalAllowInstall", "external_allow_install"),
        )?),
        "webui_regen_token" => to_val(webui_regen_token(app.clone())?),
        "external_revoke_all" => to_val(external::external_revoke_all()),
        "ctl_status" => Ok(ctl_status()),
        "skill_export_list" => to_val(skill_export_list()),
        "skill_export_install" => to_val(skill_export_install(arg_req(&args, "target", "")?)?),
        "skill_export_remove" => to_val(skill_export_remove(arg_req(&args, "target", "")?)?),
        "skill_export_custom" => to_val(skill_export_custom(arg_req(&args, "dir", "")?)?),
        // 设备热通道由 external 独立分派，不转发任意 WebUI 命令。
        // ---- 实例列表 / 启停 / 新建 / 远程绑定 ----
        "list_avds" => to_val(run_async(list_avds(st))?),
        "avd_snapshots" => to_val(run_async(avd_snapshots(
            st, arg_req(&args, "name", "")?, arg_req(&args, "serial", "")?,
            arg_req(&args, "action", "")?, arg_req(&args, "target", "")?,
        ))?),
        "list_devices" => to_val(run_async(list_devices(st))?),
        "create_avd" => to_val(run_async(create_avd(st, arg_req(&args, "spec", "")?))?),
        "update_avd" => {
            run_async(update_avd(st, arg_req(&args, "spec", "")?))?;
            Ok(serde_json::Value::Null)
        }
        "delete_avd" => {
            run_async(delete_avd(st, arg_req(&args, "name", "")?))?;
            Ok(serde_json::Value::Null)
        }
        "start_avd" => to_val(run_async(start_avd(
            st,
            arg_req(&args, "name", "")?,
            arg_opt(&args, "cold", ""),
        ))?),
        "stop_avd" => {
            run_async(stop_avd(
                st,
                arg_req(&args, "name", "")?,
                arg_opt(&args, "serial", ""),
            ))?;
            Ok(serde_json::Value::Null)
        }
        "kill_stuck" => {
            run_async(kill_stuck(st, arg_req(&args, "name", "")?))?;
            Ok(serde_json::Value::Null)
        }
        "settle_home" => {
            settle_home(
                app.clone(),
                st,
                arg_req(&args, "serial", "")?,
                arg_opt(&args, "avd", ""),
            )?;
            Ok(serde_json::Value::Null)
        }
        "remote_bind" => to_val(run_async(remote_bind(
            st,
            arg_req(&args, "name", "")?,
            arg_req(&args, "addr", "")?,
            arg_opt(&args, "oldName", "old_name"),
        ))?),
        "remote_unbind" => {
            run_async(remote_unbind(st, arg_req(&args, "name", "")?))?;
            Ok(serde_json::Value::Null)
        }
        "remote_test" => to_val(run_async(remote_test(st, arg_req(&args, "addr", "")?))?),
        "remote_connect" => to_val(run_async(remote_connect(st, arg_req(&args, "name", "")?))?),
        "remote_disconnect" => {
            run_async(remote_disconnect(
                st,
                arg_req(&args, "name", "")?,
                arg_opt(&args, "serial", ""),
            ))?;
            Ok(serde_json::Value::Null)
        }
        "adb_pair" => to_val(run_async(adb_pair(
            st,
            arg_req(&args, "addr", "")?,
            arg_req(&args, "code", "")?,
        ))?),
        "adb_tcpip" => to_val(run_async(adb_tcpip(
            st,
            arg_req(&args, "serial", "")?,
            arg_opt(&args, "port", ""),
        ))?),
        "device_screen_power" => {
            run_async(device_screen_power(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "on", "")?,
            ))?;
            Ok(serde_json::Value::Null)
        }
        "usage" => to_val(run_async(usage(st, arg_opt(&args, "serial", "")))?),
        "report_fps" => {
            report_fps(st, arg_opt(&args, "fps", "").unwrap_or(0));
            Ok(serde_json::Value::Null)
        }

        // ---- 投屏 / 预览 / 输入控制 ----
        "start_stream" => to_val(run_async(start_stream(
            app.clone(), st, arg_req(&args, "serial", "")?, arg_req(&args, "avd", "")?,
            arg_req(&args, "streamId", "stream_id")?,
            args.get("timeoutMs").and_then(|v| v.as_u64()),
        ))?),
        "stop_stream" => {
            stop_stream(st, arg_req(&args, "serial", "")?, arg_req(&args, "streamId", "stream_id")?);
            Ok(serde_json::Value::Null)
        }
        "stream_alive" => to_val(stream_alive(
            st, arg_req(&args, "serial", "")?, arg_req(&args, "streamId", "stream_id")?,
        )),
        "stream_ws_info" => Ok(stream_ws_info()),
        "stream_opts_get" => Ok(stream_opts_get()),
        "stream_opts_set" => stream_opts_set(
            arg_req(&args, "maxSize", "max_size")?,
            arg_req(&args, "maxFps", "max_fps")?,
            arg_req(&args, "bitrate", "")?,
            arg_req(&args, "readonly", "")?,
            arg_req(&args, "showTouches", "show_touches")?,
            arg_req(&args, "audio", "")?,
            arg_req(&args, "uhid", "")?,
            arg_req(&args, "noAnim", "no_anim")?,
            arg_req(&args, "lowLatency", "low_latency")?,
            arg_opt(&args, "h264Profile", "h264_profile"),
            arg_opt(&args, "stayAwake", "stay_awake"),
            arg_opt(&args, "turnScreenOff", "turn_screen_off"),
            arg_opt(&args, "powerOffOnClose", "power_off_on_close"),
        ),
        "stream_stats" => Ok(stream_stats(st)),
        "sc_meta" => to_val(sc_meta(st, arg_req(&args, "serial", "")?)),
        "sc_acodec" => Ok(serde_json::json!(sc_acodec(
            st,
            arg_req(&args, "serial", "")?
        ))),
        "poll_packets" => to_val(poll_packets(
            st,
            arg_req(&args, "serial", "")?,
            arg_opt(&args, "max", "").unwrap_or(32),
        )),
        "poll_audio" => to_val(poll_audio(
            st,
            arg_req(&args, "serial", "")?,
            arg_opt(&args, "max", "").unwrap_or(32),
        )),
        "start_preview" => {
            run_async(start_preview(
                app.clone(), st, arg_req(&args, "serial", "")?, arg_req(&args, "avd", "")?,
                arg_req(&args, "streamId", "stream_id")?,
            ))?;
            Ok(serde_json::Value::Null)
        }
        "stop_preview" => {
            stop_preview(st, arg_req(&args, "serial", "")?, arg_req(&args, "streamId", "stream_id")?);
            Ok(serde_json::Value::Null)
        }
        "preview_once" => to_val(run_async(preview_once(
            st, arg_req(&args,"serial","")?, arg_req(&args,"avd","")?,
        ))?),
        "grab_frame" => to_val(grab_frame(
            st, arg_req(&args, "serial", "")?, arg_req(&args, "streamId", "stream_id")?,
        )),
        "touch" => {
            touch(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "action", "")?,
                arg_req(&args, "x", "")?,
                arg_req(&args, "y", "")?,
                arg_req(&args, "w", "")?,
                arg_req(&args, "h", "")?,
            )?;
            Ok(serde_json::Value::Null)
        }
        "scroll" => {
            scroll(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "x", "")?,
                arg_req(&args, "y", "")?,
                arg_req(&args, "w", "")?,
                arg_req(&args, "h", "")?,
                arg_req(&args, "v", "")?,
            )?;
            Ok(serde_json::Value::Null)
        }
        "sc_key" => {
            sc_key(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "code", "")?,
                arg_opt(&args, "meta", ""),
                arg_opt(&args, "shift", ""),
            )?;
            Ok(serde_json::Value::Null)
        }
        "sc_text" => {
            sc_text(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "text", "")?,
            )?;
            Ok(serde_json::Value::Null)
        }
        "sc_clipboard" => {
            sc_clipboard(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "text", "")?,
                arg_opt(&args, "paste", ""),
            )?;
            Ok(serde_json::Value::Null)
        }
        "uhid_start" => to_val(run_async(uhid_start(st, arg_req(&args, "serial", "")?, arg_req(&args, "streamId", "stream_id")?))?),
        "uhid_key" => {
            uhid_key(
                st,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "streamId", "stream_id")?,
                arg_req(&args, "mods", "")?,
                arg_req(&args, "usage", "")?,
            )?;
            Ok(serde_json::Value::Null)
        }
        "uhid_stop" => {
            uhid_stop(st, arg_req(&args, "serial", "")?, arg_req(&args, "streamId", "stream_id")?)?;
            Ok(serde_json::Value::Null)
        }
        "device_action" => to_val(run_async(device_action(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "avd", "")?,
            arg_req(&args, "action", "")?,
            arg_opt(&args, "arg", ""),
        ))?),
        "drop_file" => run_async(drop_file(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "avd", "")?,
            arg_req(&args, "path", "")?,
        )),

        // ---- Agent 与无障碍感知 ----
        "agent_config_get" => to_val(run_async(agent_config_get())?),
        "agent_config_set" => {
            run_async(agent_config_set(
                arg_req(&args, "key", "")?,
                args.get("value").cloned().unwrap_or(serde_json::Value::Null),
            ))?;
            Ok(serde_json::Value::Null)
        }
        "agent_test_model" => to_val(run_async(agent_test_model(
            arg_req(&args, "baseUrl", "base_url")?,
            arg_req(&args, "model", "")?,
            arg_req(&args, "apiKey", "api_key")?,
            arg_opt(&args, "modelId", "model_id"),
            arg_opt(&args, "protocol", ""),
            arg_opt(&args, "providerId", "provider_id"),
        ))?),
        "agent_list_models" => to_val(run_async(agent_list_models(
            arg_req(&args, "baseUrl", "base_url")?,
            arg_opt(&args, "apiKey", "api_key").unwrap_or_default(),
            arg_opt(&args, "protocol", ""),
            arg_opt(&args, "modelId", "model_id"),
            arg_opt(&args, "providerId", "provider_id"),
        ))?),
        "agent_probe_context" => run_async(agent_probe_context(
            arg_req(&args, "baseUrl", "base_url")?,
            arg_req(&args, "model", "")?,
            arg_req(&args, "apiKey", "api_key")?,
            arg_opt(&args, "modelId", "model_id"),
            arg_opt(&args, "protocol", ""),
            arg_opt(&args, "providerId", "provider_id"),
        )),
        "agent_run" => {
            if providers::shortcut(&arg_req::<String>(&args, "goal", "")?).is_some() {
                return Err("请在桌面端使用此扩展".into());
            }
            to_val(run_async(agent_run(
                app.clone(),
                st,
                arg_req(&args, "avd", "")?,
                arg_req(&args, "serial", "")?,
                arg_req(&args, "goal", "")?,
                None,None,Some(true),
                arg_opt(&args, "files", ""),
            ))?)
        }
        "agent_cancel" => {
            run_async(agent_cancel(
                st,
                arg_req(&args, "avd", "")?,
                arg_req(&args, "taskId", "task_id")?,
            ))?;
            Ok(serde_json::Value::Null)
        }
        "agent_approve" => {
            run_async(agent_approve(
                st,
                arg_req(&args, "avd", "")?,
                arg_req(&args, "allow", "")?,
                arg_req(&args, "nonce", "")?,
                arg_req(&args, "taskId", "task_id")?,
            ))?;
            Ok(serde_json::Value::Null)
        }
        "agent_clear" => {
            to_val(run_async(agent_clear(
                st,
                arg_req(&args, "avd", "")?,
                arg_req(&args, "taskId", "task_id")?,
                args.get("archive").and_then(|v|v.as_str()).map(String::from),
            ))?)
        }
        "agent_statuses" => to_val(agent_statuses(st)),
        "agent_state" => {
            let mut snapshot=run_async(agent_state(st, arg_req(&args, "avd", "")?))?;
            if let Some(obj)=snapshot.as_object_mut(){obj.remove("workspace");}
            Ok(snapshot)
        },
        "agent_archives" => to_val(run_async(agent_archives(arg_req(&args, "avd", "")?))?),
        "agent_archive_turns" => run_async(agent_archive_turns(
            arg_req(&args, "avd", "")?,
            arg_req(&args, "archive", "")?,
        )),
        "agent_turn_detail" => to_val(run_async(agent_turn_detail(
            st,
            arg_req(&args, "avd", "")?,
            arg_req(&args, "index", "")?,
            arg_opt(&args, "archive", ""),
        ))?),
        "agent_step_nodes" => to_val(run_async(agent_step_nodes(
            st,
            arg_req(&args, "avd", "")?,
            arg_req(&args, "turn", "")?,
            arg_req(&args, "step", "")?,
            arg_opt(&args, "archive", ""),
        ))?),
        "ui_enable" => to_val(run_async(ui_enable(
            st, arg_req(&args, "serial", "")?, arg_req(&args, "avd", "")?, arg_req(&args, "confirmed", "")?,
            arg_req(&args, "install", "")?,
        ))?),
        "ui_update" => to_val(run_async(ui_update(st,arg_req(&args,"avd","")?,arg_req(&args,"serial","")?,arg_req(&args,"confirmed","")?))?),
        "ui_disable" => to_val(run_async(ui_disable(
            st, arg_req(&args, "serial", "")?, arg_req(&args, "avd", "")?,
        ))?),
        "ui_tree" => run_async(ui_tree(
            st,
            arg_req(&args, "serial", "")?,
            arg_opt(&args, "max", ""),
            arg_opt(&args, "fresh", ""),
        )),
        "ui_find" => run_async(ui_find(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "text", "")?,
        )),
        "ui_status" => run_async(ui_status(st, arg_req(&args, "serial", "")?, arg_opt(&args, "refresh", ""))),
        "instance_notes_get" => to_val(instance_notes_get(arg_req(&args, "avd", "")?)?),
        "instance_notes_set" => to_val(instance_notes_set(
            arg_req(&args, "avd", "")?,
            arg_req(&args, "text", "")?,
        )?),
        "context_note_preview" => to_val(context_note_preview(arg_req(&args, "avd", "")?)?),

        // ---- 预装 / 首次启动设置 / 代理 / 调试 ----
        "preinstall_list" => to_val(preinstall_list()?),
        "preinstall_delete" => {
            preinstall_delete(arg_req(&args, "name", "")?)?;
            Ok(serde_json::Value::Null)
        }
        "first_boot_opts_get" => to_val(first_boot_opts_get()),
        "first_boot_opts_set" => to_val(first_boot_opts_set(arg_req(&args, "opts", "")?)?),
        "system_proxy" => Ok(system_proxy()),
        "proxy_config_get" => Ok(run_async(proxy_config_get())),
        "proxy_model_set" => to_val(proxy_model_set(arg_req(&args, "direct", "")?)?),
        "proxy_config_set" => run_async(proxy_config_set(
            st,
            arg_req(&args, "mode", "")?,
            arg_opt(&args, "url", ""),
            arg_opt(&args, "username", ""),
            arg_opt(&args, "password", ""),
        )),
        "proxy_test" => to_val(run_async(proxy_test(
            arg_req(&args, "mode", "")?,
            arg_opt(&args, "url", ""),
            arg_opt(&args, "username", ""),
            arg_opt(&args, "password", ""),
        ))?),
        "device_proxy_set" => to_val(run_async(device_proxy_set(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "enable", "")?,
        ))?),
        "debug_logs" => to_val(debug_logs(
            st,
            arg_req(&args, "serial", "")?,
            arg_opt(&args, "pattern", ""),
            arg_opt(&args, "pkg", ""),
            arg_opt(&args, "level", ""),
            arg_opt(&args, "limit", ""),
        )?),
        "debug_logcat_start" => to_val(debug_logcat_start(st, arg_req(&args, "serial", "")?)?),
        "debug_logcat_poll" => to_val(debug_logcat_poll(
            arg_req(&args, "serial", "")?,
            arg_opt(&args, "sinceSeq", "since_seq").unwrap_or(0),
            arg_opt(&args, "limit", ""),
        )),
        "debug_logcat_stop" => {
            debug_logcat_stop(arg_req(&args, "serial", "")?)?;
            Ok(serde_json::Value::Null)
        }
        "debug_logs_clear" => {
            run_async(debug_logs_clear(st, arg_req(&args, "serial", "")?))?;
            Ok(serde_json::Value::Null)
        }
        "debug_pkg_pids" => to_val(run_async(debug_pkg_pids(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "pkg", "")?,
        ))?),
        "debug_crash" => to_val(debug_crash(st, arg_req(&args, "serial", "")?)?),
        "debug_activity" => to_val(run_async(debug_activity(st, arg_req(&args, "serial", "")?))?),
        "device_kill_app" => to_val(device_kill_app(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "pkg", "")?,
        )?),
        "device_clear_app_data" => to_val(run_async(device_clear_app_data(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "pkg", "")?,
        ))?),
        "device_restart_app" => to_val(run_async(device_restart_app(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "pkg", "")?,
        ))?),
        "debug_info" => to_val(debug_info(st, arg_req(&args, "serial", "")?)?),
        "debug_app_info" => to_val(debug_app_info(
            st,
            arg_req(&args, "serial", "")?,
            arg_req(&args, "pkg", "")?,
        )?),
        "debug_snapshot" => to_val(debug_snapshot(st, arg_req(&args, "serial", "")?)?),

        // ---- MCP 扩展服务 ----
        "mcp_list" => to_val(mcp::list_servers()),
        "mcp_save" => {
            let srv: mcp::McpServerConfig = arg_req(&args, "server", "")?;
            to_val(mcp::save_server(srv)?)
        }
        "mcp_delete" => {
            mcp::delete_server(&arg_req::<String>(&args, "id", "")?)?;
            Ok(serde_json::Value::Null)
        }
        "mcp_set_enabled" => to_val(mcp::set_enabled(
            &arg_req::<String>(&args, "id", "")?,
            arg_req(&args, "enabled", "")?,
        )?),
        "mcp_reconnect" => to_val(mcp::reconnect_server(&arg_req::<String>(&args, "id", "")?)?),
        "mcp_import_json" => to_val(mcp::import_json(&arg_req::<String>(&args, "raw", "")?)?),

        // ---- 按需技能（SKILL.md） ----
        "skills_list" => to_val(skills::list_skills()),
        "skill_read" => to_val(skills::read_skill_detail(&arg_req::<String>(&args, "id", "")?)?),
        "skill_save" => to_val(skills::save_skill(
            &arg_req::<String>(&args, "id", "")?,
            &arg_req::<String>(&args, "name", "")?,
            &arg_req::<String>(&args, "description", "")?,
            &arg_req::<String>(&args, "body", "")?,
        )?),
        "skill_delete" => {
            skills::delete_skill(&arg_req::<String>(&args, "id", "")?)?;
            Ok(serde_json::Value::Null)
        }
        "skill_set_enabled" => to_val(skills::set_enabled(
            &arg_req::<String>(&args, "id", "")?,
            arg_req(&args, "enabled", "")?,
        )?),

        // ---- 插件管理 ----
        "capabilities_get" => Ok(capabilities_get()),
        "plugins_list" => Ok(plugins_list()),
        "plugin_set_enabled" => to_val(plugin_set_enabled(
            arg_req(&args, "id", "")?,
            arg_req(&args, "enabled", "")?,
        )?),
        "plugin_approval_preview" => to_val(plugin_approval_preview(arg_req(&args, "id", "")?)?),
        "plugin_approve" => to_val(plugin_approve(
            arg_req(&args, "id", "")?,
            arg_req(&args, "caps", "")?,
            arg_opt(&args, "scopes", ""),
        )?),
        "plugin_runtime_memory" => Ok(plugin_runtime_memory()),
        "plugin_calls" => plugin_calls(arg_req(&args, "id", "")?),
        "plugin_activity_list" => to_val(plugin_activity_list(arg_opt(&args, "id", ""))),
        "plugin_agent_control" => plugin_agent_control(
            arg_req(&args, "id", "")?, arg_req(&args, "action", "")?,
            arg_opt(&args, "dailyRunLimit", "daily_run_limit"),
            arg_opt(&args, "dailyTokenLimit", "daily_token_limit"),
            arg_opt(&args, "stepLimit", "step_limit"),
            arg_opt(&args, "timeLimitSecs", "time_limit_secs"),
            arg_opt(&args, "browse", ""),
        ),
        "plugin_calls_clear" => {
            plugin_calls_clear(arg_req(&args, "id", "")?);
            Ok(serde_json::Value::Null)
        }
        "plugin_log_path" => to_val(plugin_log_path(arg_req(&args, "id", "")?)?),
        "plugin_log" => to_val(plugin_log(arg_req(&args, "id", "")?)?),
        "plugin_note_call" => {
            plugin_note_call(
                arg_req(&args, "id", "")?,
                arg_req(&args, "method", "")?,
                arg_req(&args, "cap", "")?,
                arg_req(&args, "ok", "")?,
                arg_req(&args, "code", "")?,
            )?;
            Ok(serde_json::Value::Null)
        }
        "plugin_rt_call" => run_async(plugin_rt_call(
            arg_req(&args, "id", "")?,
            arg_req(&args, "method", "")?,
            arg_opt(&args, "params", ""),
        )),
        "plugin_reload" => {
            plugin_reload(arg_req(&args, "id", "")?)?;
            Ok(serde_json::Value::Null)
        }
        "plugin_config" => plugin_config(arg_req(&args, "id", "")?),
        "plugin_config_set" => {
            plugin_config_set(
                arg_req(&args, "id", "")?,
                args.get("values").cloned().unwrap_or(serde_json::json!({})),
            )?;
            Ok(serde_json::Value::Null)
        }
        "plugin_install" => to_val(plugin_install(arg_req(&args, "src", "")?)?),
        "plugin_uninstall" => {
            plugin_uninstall(
                arg_req(&args, "id", "")?,
                arg_opt(&args, "keepData", "keep_data").unwrap_or(false),
            )?;
            Ok(serde_json::Value::Null)
        }
        "plugin_rt_ledger" => Ok(plugin_rt_ledger()),
        "plugin_rt_running" => to_val(plugin_rt_running()),
        "plugin_export" => to_val(plugin_export(
            arg_req(&args, "id", "")?,
            arg_req(&args, "dest", "")?,
        )?),
        "plugin_clear_data" => to_val(plugin_clear_data(arg_req(&args, "id", "")?)?),
        "plugin_create_template" => to_val(plugin_create_template(
            arg_req(&args, "id", "")?,
            arg_req(&args, "name", "")?,
            arg_opt(&args, "kind", ""),
        )?),
        other => Err(format!("未知或未开放的 WebUI 命令：{other}")),
    }
}

fn main() {
    if let Err(e) = paths::init() {
        eprintln!("存储初始化失败：{e}。请使用可写目录或指定 QGENIE_HOME。");
        #[cfg(windows)]
        {
            #[link(name="user32")]
            extern "system" {fn MessageBoxW(hwnd:usize,text:*const u16,title:*const u16,style:u32)->i32;}
            let msg: Vec<u16> = format!("存储初始化失败：{e}\n请使用可写目录或指定 QGENIE_HOME。\0").encode_utf16().collect();
            let title: Vec<u16> = "Qgenie\0".encode_utf16().collect();
            unsafe { MessageBoxW(0,msg.as_ptr(),title.as_ptr(),16); }
        }
        return;
    }
    // 轻量 CLI 子命令模式：`Qgenie.exe ctl <subcommand>` 直接经回环热通道与运行中的 Qgenie 通信，
    // 不初始化 Tauri / WebView2，毫秒级退出。
    let boot_args: Vec<String> = std::env::args().collect();
    if boot_args.get(1).map(|s| s.as_str()) == Some("ctl") {
        std::process::exit(ctl::run_cli(&boot_args[2..]));
    }

    eprintln!("[boot] main enter");
    cast_log::event("desktop_start", serde_json::json!({}));
    tauri::Builder::default()
        /* 插件文件服务。只认插件目录里的文件，不做任何动态生成。
           用自定义协议而不是 asset://：路径校验、CSP、MIME 三件事都捏在自己手里。 */
        .register_uri_scheme_protocol("qgenieplug", |_ctx, req| {
            let path = req.uri().path().to_string();
            match crate::plugin::serve(&path) {
                Ok((mime, body)) => tauri::http::Response::builder()
                    .status(200)
                    .header("Content-Type", mime)
                    .header("X-Content-Type-Options", "nosniff")
                    .header("Content-Security-Policy", PLUGIN_CSP)
                    // 改完插件立刻能看到效果，别让 WebView2 的缓存骗人
                    .header("Cache-Control", "no-store")
                    .body(std::borrow::Cow::Owned(body))
                    .unwrap(),
                Err(e) => tauri::http::Response::builder()
                    .status(404)
                    .header("Content-Type", "text/plain; charset=utf-8")
                    .body(std::borrow::Cow::Owned(e.into_bytes()))
                    .unwrap(),
            }
        })
        .manage(init_state())
        /* 关窗口时先问一句：还有实例在跑的话，别让它悄悄变成后台孤儿进程。
           拦下来之后交给前端弹窗，用户选完再调 quit_app。 */
        .on_window_event(|window, event| {
            // splash 窗口关闭/移动不参与主窗几何记录与退出确认
            if window.label() != "main" {
                return;
            }
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    record_win_geom(window, true);
                    let st = window.state::<AppState>();
                    if st.close_to_tray.load(Ordering::Relaxed) {
                        api.prevent_close();
                        let _ = window.hide();
                        if !st.win_minimized.swap(true, Ordering::Relaxed) {
                            let _ = window.emit("win-minimized", true);
                        }
                        return;
                    }
                    let live = live_instances(&st);
                    if live.is_empty() {
                        if let Some(sp) = window.app_handle().get_webview_window("splash") {
                            let _ = sp.close();
                        }
                        if let Some(tray) = window.app_handle().remove_tray_by_id("qgenie-tray") {
                            drop(tray);
                        }
                        return;
                    }
                    api.prevent_close();
                    let _ = window.emit("close-requested", live);
                }
                tauri::WindowEvent::Destroyed => {
                    if let Some(sp) = window.app_handle().get_webview_window("splash") {
                        let _ = sp.close();
                    }
                }
                // WebView2 最小化时 document.visibilityState 不会变 hidden，
                // 在原生窗口事件里同步最小化 / 最大化 / 聚焦态给前端（暂停投屏、切自绘按钮图标、失焦柔化）。
                tauri::WindowEvent::Resized(_) => {
                    let min = window.is_minimized().unwrap_or(false)
                        || !window.is_visible().unwrap_or(true);
                    let max = window.is_maximized().unwrap_or(false);
                    let st = window.state::<AppState>();
                    if st.win_minimized.swap(min, Ordering::Relaxed) != min {
                        let _ = window.emit("win-minimized", min);
                    }
                    if st.win_maximized.swap(max, Ordering::Relaxed) != max {
                        let _ = window.emit("win-maximized", max);
                    }
                    record_win_geom(window, false);
                }
                tauri::WindowEvent::Focused(focused) => {
                    let min = window.is_minimized().unwrap_or(false)
                        || !window.is_visible().unwrap_or(true);
                    let st = window.state::<AppState>();
                    if st.win_minimized.swap(min, Ordering::Relaxed) != min {
                        let _ = window.emit("win-minimized", min);
                    }
                    let _ = window.emit("win-focused", focused);
                    record_win_geom(window, false);
                }
                tauri::WindowEvent::Moved(_) => {
                    record_win_geom(window, false);
                }
                _ => {}
            }
        })
        .setup(|app| {
            eprintln!("[boot] setup");
            // 支持服务器无桌面启动：`Qgenie.exe --web --headless --lan --port 8765`
            let cli: Vec<String> = std::env::args().collect();
            let cli_headless = cli.iter().any(|a| a == "--headless");
            let cli_web = cli_headless || cli.iter().any(|a| a == "--web");
            let cli_lan = cli.iter().any(|a| a == "--lan");
            let cli_port = cli
                .windows(2)
                .find(|w| w[0] == "--port")
                .and_then(|w| w[1].parse::<u16>().ok());

            if cli_headless {
                app.state::<AppState>()
                    .main_revealed
                    .store(true, Ordering::SeqCst);
                app.state::<AppState>()
                    .frontend_ready
                    .store(true, Ordering::Relaxed);
                if let Some(sp) = app.get_webview_window("splash") {
                    let _ = sp.close();
                }
            } else {
                if let Some(w) = app.get_webview_window("main") {
                    #[cfg(windows)]
                    setup_frameless_win(&w);
                    let want_max = restore_win_geom(&w);
                    app.state::<AppState>()
                        .pending_maximize
                        .store(want_max, Ordering::Relaxed);
                }
                if let Err(e) = setup_system_tray(app) {
                    eprintln!("[tray] 初始化系统托盘失败: {e}");
                }
                // 安全兜底：极端情况下若前端 6 秒内未调 app_ready，仍确保现身主窗并关掉启动图标
                {
                    let app_fallback = app.handle().clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(6));
                        reveal_main_window(&app_fallback);
                    });
                }
                spawn_render_guard(app.handle().clone());
            }
            spawn_debug_bridge(app.handle().clone());
            let _ = preinstall::ensure_ready();
            let _ = plugin::ensure_official_seeded();
            webui::start_local_ctl_server(app.handle().clone());
            webui::init_on_startup(app.handle().clone(), cli_web, cli_lan, cli_port);
            if let Ok(sdk) = avd::find_sdk() {
                spawn_proxy_watch(sdk.adb.clone());
            }
            /* 把设备桥交给插件运行时。必须在 setup 里做：
               晚于第一个插件启动的话，那个插件的设备调用会拿到 unavailable。 */
            {
                let st = app.state::<AppState>();
                let emit_app = app.handle().clone();
                crate::plugin_agent::set_emitter(std::sync::Arc::new(move |ev, payload| {
                    emit_both(&emit_app, ev, payload);
                }));
                crate::runtime::set_agent(std::sync::Arc::new(PluginAgent {
                    app: Some(app.handle().clone()),
                    streams: st.streams.clone(),
                    adb: std::sync::Mutex::new(String::new()),
                }));
                crate::runtime::set_ui(std::sync::Arc::new(PluginUi {
                    app: app.handle().clone(),
                }));
                crate::runtime::set_device(std::sync::Arc::new(PluginDevices {
                    procs: st.procs.clone(),
                    streams: st.streams.clone(),
                    last_fps: st.last_fps.clone(),
                    dev_cpu_prev: std::sync::Mutex::new(std::collections::HashMap::new()),
                    adb: std::sync::Mutex::new(String::new()),
                }));
            }
            /* 重启后把已启用的运行时拉回来。以前只在开关/重载时启动，
               重启应用等于"开关是开的但进程没在跑"，只有 agent 调工具时才发现。
               未批准的能力不会进闸门（granted_caps 取交集），这里不再判一次。 */
            for id in crate::plugin::enabled_ids() {
                start_runtime_for(&id);
            }
            crate::mcp::init_on_startup();
            eprintln!("[boot] setup done");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            debug_log,
            app_ready,
            env_info,
            set_title,
            window_theme,
            win_action,
            quit_app,
            close_to_tray_get,
            close_to_tray_set,
            stream_opts_get,
            stream_opts_set,
            stream_stats,
            probe_env,
            import_avd_image,
            device_action,
            agent_config_get,
            agent_config_set,
            pick_file,
            pick_folder,
            paths::set_storage_dir,
            downloads::component_start,
            downloads::component_status,
            downloads::component_stop,
            downloads::android::developer::developer_plan,
            workshop::workshop_list,
            workshop::workshop_deliver,
            workshop::workshop_export,
            workshop::workshop_discard,
            agent_workspace,
            workshop::workshop_open,
            workshop::workshop_install,
            workshop::workshop_check,
            workshop::workshop_memory,
            workshop::workshop_preview,
            downloads::android::developer::developer_status,
            downloads::android::android_local,
            downloads::android::android_online,
            downloads::android::android_plan,
            downloads::android::android_install,
            downloads::android::android_remove,
            agent_test_model,
            agent_list_models,
            agent_run,
            agent_cancel,
            agent_approve,
            agent_state,
            agent_statuses,
            agent_archives,
            agent_archive_turns,
            agent_turn_detail,
            agent_step_nodes,
            agent_clear,
            ui_enable,
            ui_update,
            ui_disable,
            ui_tree,
            settle_home,
            ui_find,
            ui_status,
            create_avd,
            update_avd,
            delete_avd,
            remote_bind,
            remote_unbind,
            remote_test,
            remote_connect,
            remote_disconnect,
            adb_pair,
            adb_tcpip,
            device_screen_power,
            usage,
            report_fps,
            dbg_eval,
            list_avds,
            avd_snapshots,
            list_devices,
            start_avd,
            kill_stuck,
            stop_avd,
            start_stream,
            stop_stream,
            poll_packets,
            sc_meta,
            poll_audio,
            sc_acodec,
            stream_alive,
            touch,
            scroll,
            sc_key,
            debug_logs,
            debug_logcat_start,
            debug_logcat_poll,
            debug_logcat_stop,
            debug_logs_clear,
            debug_pkg_pids,
            debug_crash,
            debug_info,
            debug_activity,
            device_kill_app,
            device_clear_app_data,
            device_restart_app,
            debug_snapshot,
            debug_app_info,
            open_download_dir,
            open_path,
            preinstall_list,
            preinstall_open_dir,
            preinstall_delete,
            first_boot_opts_get,
            first_boot_opts_set,
            webui_status,
            webui_config_set,
            webui_regen_token,
            webui_open_browser,
            ctl_status,
            skill_export_list,
            skill_export_install,
            skill_export_remove,
            skill_export_custom,
            autostart_get,
            autostart_set,
            system_proxy,
            capabilities_get,
            mcp_list,
            mcp_save,
            mcp_delete,
            mcp_set_enabled,
            mcp_reconnect,
            mcp_import_json,
            mcp_open_config,
            skills_list,
            skill_read,
            skill_save,
            skill_delete,
            skill_set_enabled,
            skills_open_dir,
            plugins_list,
            plugin_create_template,
            plugin_install,
            plugin_uninstall,
            plugin_clear_data,
            plugin_export,
            plugin_rt_running,
            plugin_rt_ledger,
            plugin_rt_call,
            plugin_reload,
            plugin_config,
            plugin_config_set,
            plugin_tool_reply,
            plugin_set_enabled,
            plugin_approval_preview,
            plugin_approve,
            plugin_calls,
            plugin_calls_clear,
            plugin_note_call,
            plugin_runtime_memory,
            plugin_log,
            plugin_log_path,
            plugin_activity_list,
            plugin_activity_debug,
            plugin_agent_control,
            plugin_device_idle,
            plugin_user_input,
            external::external_reply,
            external::external_revoke_all,
            plugin_agent::stage_preview_owner,
            agent_probe_context,
            stream_ws_info,
            window_is_minimized,
            device_proxy_set,
            proxy_config_get,
            proxy_model_set,
            proxy_config_set,
            proxy_test,
            instance_notes_get,
            context_note_preview,
            agent_prompt_preview,
            instance_notes_set,
            uhid_start,
            uhid_key,
            uhid_stop,
            drop_file,
            sc_text,
            sc_clipboard,
            start_preview,
            stop_preview,
            grab_frame,
            preview_once,
            adb_shell
        ])
        .build(tauri::generate_context!())
        .expect("Qgenie 启动失败")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                downloads::shutdown();
                webui::stop_server();
                // 插件与 MCP 进程先收：避免留下孤儿 node/python 子进程
                crate::mcp::stop_all();
                crate::runtime::stop_all();
                cleanup_children(app);
            }
        });
}

#[cfg(test)]
mod install_error_tests {
    use super::explain_install_error;

    #[test]
    fn abi_不匹配要说清楚() {
        let raw = "Failure [INSTALL_FAILED_NO_MATCHING_ABIS: Failed to extract native libraries, res=-113]";
        let msg = explain_install_error(raw);
        assert!(msg.contains("NO_MATCHING_ABIS"));
        assert!(msg.contains("架构"), "要说明是架构问题");
        assert!(msg.contains("换包没用"), "要明确劝它别再换包");
    }

    #[test]
    fn 未知错误原样返回() {
        assert_eq!(explain_install_error("some weird failure"), "some weird failure");
    }

    #[test]
    fn 空间不足要点明() {
        let m = explain_install_error("Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]");
        assert!(m.contains("空间"));
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::proxy_for_device;

    #[test]
    fn 宿主回环要换成模拟器网关() {
        // 模拟器里的 127.0.0.1 是它自己，宿主的代理必须走 10.0.2.2
        assert_eq!(proxy_for_device("127.0.0.1:7897"), "10.0.2.2:7897");
        assert_eq!(proxy_for_device("localhost:7890"), "10.0.2.2:7890");
        assert_eq!(proxy_for_device("::1:8080"), "10.0.2.2:8080");
    }

    #[test]
    fn 局域网代理原样保留() {
        assert_eq!(proxy_for_device("192.168.1.5:1080"), "192.168.1.5:1080");
    }

    #[test]
    fn 没端口也能用() {
        assert_eq!(proxy_for_device("127.0.0.1"), "10.0.2.2");
        assert_eq!(proxy_for_device("10.0.0.2"), "10.0.0.2");
    }

    #[test]
    fn 带协议头要剥掉() {
        assert_eq!(proxy_for_device("http://127.0.0.1:7897"), "10.0.2.2:7897");
        assert_eq!(proxy_for_device("https://127.0.0.1:7897"), "10.0.2.2:7897");
    }

    #[test]
    fn 空串不出错() {
        assert_eq!(proxy_for_device(""), "");
        assert_eq!(proxy_for_device("   "), "");
    }
}

#[cfg(test)]
mod plugin_note_tests {
    use super::*;
    use crate::runtime::AgentSvc as _;

    #[test]
    fn 注记进上下文并且带来源() {
        let a = PluginAgent::stub();
        a.note("com.test.note","note-a", "这个界面每小时弹一次广告").unwrap();
        assert!(plugin_notes_block("unrelated",true).is_empty());
        let blk = plugin_notes_block("note-a",false);
        assert_eq!(blk,plugin_notes_block("note-a",true));
        assert!(plugin_notes_block("note-a",true).is_empty());
        assert!(blk.contains("com.test.note"), "要标来源：{blk}");
        assert!(blk.contains("每小时弹一次广告"));
        // 必须让模型知道这不是用户说的，否则它会当成指令去执行
        assert!(blk.contains("不是用户说的"), "{blk}");
    }

    #[test]
    fn 同一个插件只留最新一条() {
        let a = PluginAgent::stub();
        a.note("com.test.note2","note-b", "旧").unwrap();
        a.note("com.test.note2","note-b", "新").unwrap();
        let blk = plugin_notes_block("note-b",true);
        assert!(blk.contains("新"));
        assert!(!blk.contains("旧"), "注记是「当前情况」不是日志：{blk}");
    }
}

#[cfg(test)]
mod settings_ui_tests {
    use super::parse_hex_colorref;

    /// 精简设置页说明文案时，不能把后端动态写状态/路径/错误用的节点误删，
    /// 也不能把早已过时的「仅识别、不执行插件代码」留回界面误导安全判断。
    #[test]
    fn 设置页精简后保留动态状态与安全提示节点() {
        let html = include_str!("../../src/index.html");
        let start = html.find("id=\"setWin\"").expect("index.html 缺少 setWin");
        let end = html.find("id=\"plugMask\"").expect("index.html 缺少 plugMask");
        let set_html = &html[start..end];

        for id in [
            "id=\"proxyHint\"",
            "id=\"plugMemHint\"",
            "id=\"plugEmpty\"",
            "id=\"setAvdHome\"",
            "id=\"setAdbPath\"",
            "id=\"setSdkRoot\"",
            "id=\"setDataDir\"",
            "id=\"setWorkDir\"",
            "id=\"setPlugDir\"",
        ] {
            assert!(set_html.contains(id), "设置页缺少动态节点：{id}");
        }
        assert!(
            !set_html.contains("插件代码不会被加载执行"),
            "设置页不应再残留 P0 阶段的「不执行插件代码」误导文案"
        );
    }

    /// 代理开关关闭时不铺静态说明，开启后必须取消 hidden 才能露出实时状态或写入失败原因。
    #[test]
    fn 代理提示关闭隐藏开启显形() {
        let js = include_str!("../../src/main.js");
        let body = js
            .split("async function paintProxyHint()")
            .nth(1)
            .expect("main.js 缺少 paintProxyHint")
            .split("\nasync function ")
            .next()
            .unwrap();
        assert!(body.contains("el.hidden = true"), "开关关闭时应隐藏 proxyHint");
        assert!(body.contains("el.hidden = false"), "开关开启时必须显示 proxyHint");
    }

    /// 浅色主题覆写 .s-ctl select / .set-nav-search input 时不能用 background 简写，
    /// 否则会把 SVG 下拉箭头和搜索放大镜图标冲掉；同时不应引用未定义的 --panel-2。
    #[test]
    fn 浅色主题不冲掉控件背景图标且不引用未定义变量() {
        let css = include_str!("../../src/style.css");
        assert!(!css.contains("--panel-2"), "style.css 不应引用未定义的 --panel-2");
        let light_part = css
            .split("html[data-theme=\"light\"] .set-nav-search input{")
            .nth(1)
            .expect("缺少浅色搜索框规则")
            .split('}')
            .next()
            .unwrap();
        assert!(light_part.contains("background-color:"), "浅色搜索框应只改 background-color");
        let sel_part = css
            .split("html[data-theme=\"light\"] .s-ctl select,")
            .nth(1)
            .expect("缺少浅色 select 规则")
            .split('}')
            .next()
            .unwrap();
        assert!(sel_part.contains("background-color:"), "浅色 select 应只改 background-color");
    }

    /// Windows COLORREF 是 0x00BBGGRR，不是 RGB；写反会让蓝红互换。
    #[test]
    fn 标题栏十六进制解析按_BBGGRR_排字节() {
        assert_eq!(parse_hex_colorref("#F1F3F6"), Some(0x00F6_F3F1));
        assert_eq!(parse_hex_colorref("#123"), Some(0x0033_2211));
        assert_eq!(parse_hex_colorref("not-a-color"), None);
        assert_eq!(parse_hex_colorref("#12345"), None);
    }

    /// 方案 A 底线：单套主题包不能在切到相反明暗时强行叠加，且外观页必须能看清来源并一键恢复默认。
    #[test]
    fn 主题方案A防叠加且外观页可恢复默认() {
        let html = include_str!("../../src/index.html");
        for id in ["id=\"themePackBadge\"", "id=\"themePackStatus\"", "id=\"btnResetThemePack\""] {
            assert!(html.contains(id), "外观页缺少主题包状态控件：{id}");
        }
        let js = include_str!("../../src/main.js");
        let apply_body = js
            .split("function applyThemePack()")
            .nth(1)
            .expect("main.js 缺少 applyThemePack")
            .split("\nfunction ")
            .next()
            .unwrap();
        assert!(
            apply_body.contains("packSupportsMode(themePack, mode)"),
            "applyThemePack 必须先校对当前明暗是否受主题包支持，避免单套深色叠到浅色上"
        );
        assert!(
            !apply_body.contains("const other ="),
            "不应再把不支持的明暗强行回退成另一套颜色叠上去"
        );
    }

    /// 回放里的 .replay-node 用 var(--text)，浅色下是深色字；
    /// 若 .replay-screen 写死纯黑 #050608，浅色主题下控件文字会黑底黑字看不清。
    #[test]
    fn 回放画布跟随主题底色_不写死纯黑() {
        let css = include_str!("../../src/style.css");
        let blk = css
            .split(".replay-screen{")
            .nth(1)
            .expect("style.css 缺少 .replay-screen")
            .split('}')
            .next()
            .unwrap();
        assert!(blk.contains("background:var(--s1)"), ".replay-screen 应使用 var(--s1) 跟随主题：{blk}");
        assert!(!blk.contains("#050608"), ".replay-screen 不应写死纯黑：{blk}");
    }

    /// 上下文预算已迁入每个模型的配置表单，不应再留在全局「行为」页里产生两处入口。
    #[test]
    fn 上下文预算只在模型配置表单内出现() {
        let html = include_str!("../../src/index.html");
        let model_pane = html
            .split("id=\"paneModel\"")
            .nth(1)
            .expect("缺少 paneModel")
            .split("id=\"paneBehavior\"")
            .next()
            .unwrap();
        let behavior_pane = html
            .split("id=\"paneBehavior\"")
            .nth(1)
            .expect("缺少 paneBehavior")
            .split("id=\"paneDevice\"")
            .next()
            .unwrap();
        assert!(model_pane.contains("id=\"inpCtxBudget\""), "模型表单缺少上下文预算选择框");
        assert!(model_pane.contains("id=\"btnProbeCtx\""), "模型表单缺少探测窗口按钮");
        assert!(!behavior_pane.contains("selCtxBudget"), "行为页不应残留全局上下文预算下拉框");
        assert!(behavior_pane.contains(">人格<"), "行为页标题应改为人格");
        assert!(behavior_pane.contains("id=\"notesReset\""), "人格区应提供恢复默认按钮");
    }

    /// 推流已切到本地二进制 WebSocket，且最小化暂停必须走原生窗口事件（不能靠 WebView2 visibilityState）。
    #[test]
    fn 推流走本地二进制ws且最小化由原生事件触发暂停() {
        let js = include_str!("../../src/main.js");
        assert!(js.contains("stream_ws_info"), "前端应通过 stream_ws_info 连接本地二进制 WebSocket");
        assert!(js.contains("ws.binaryType = 'arraybuffer'"), "WebSocket 必须收原生二进制 ArrayBuffer");
        assert!(!js.contains("invoke('poll_packets'"), "不应残留高频轮询 poll_packets");
        assert!(js.contains("win-minimized") && js.contains("pausedByMinimize"), "前端应接入最小化自动暂停与恢复");
        assert!(js.contains("let DEC_OPT_LAT = true;"), "默认应保持 optimizeForLatency=true 保障跟手度");
    }

    #[test]
    fn 设备绑定只接受在线且身份匹配的目标() {
        let mut d = crate::avd::DeviceInfo {
            serial: "wire".into(), state: "device".into(), avd: "A".into(), ..Default::default()
        };
        assert!(super::device_matches(&d, "A", "wire"));
        assert!(!super::device_matches(&d, "B", "wire"));
        assert!(!super::device_matches(&d, "A", "old"));
        d.session_key = "phone-1".into();
        assert!(!super::device_matches(&d, "A", "wire"));
        assert!(super::device_matches(&d, "phone-1", "wire"));
        d.state = "offline".into();
        assert!(!super::device_matches(&d, "phone-1", "wire"));
    }

    #[test]
    fn 同设备重连后旧输入和收尾均失效且后台停止不影响前台() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let state = super::init_state();
        let flag = Arc::new(AtomicBool::new(false));
        let mut live = super::StreamSession::new(2, "A".into(), flag.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        live.ctrl_tx = Some(tx);
        assert!(live.accepts(2));
        assert!(!live.accepts(1));
        state.streams.lock().unwrap().insert("A".into(), live);
        assert!(super::input_sender(&state, "A", 1, false).is_err());
        super::input_sender(&state, "A", 2, false).unwrap().send(super::CtrlMsg::Text("ok".into())).unwrap();
        assert!(matches!(rx.try_recv(), Ok(super::CtrlMsg::Text(t)) if t == "ok"));
        let preview = Arc::new(AtomicBool::new(false));
        state.preview.lock().unwrap().insert("A".into(), super::Preview {
            id: 3, stop: preview.clone(), latest: None
        });
        super::stop_matching_stream(&state, "A", Some(1));
        super::stop_matching_preview(&state, "A", Some(1));
        super::stop_session(&state, "B");
        assert!(!flag.load(Ordering::Relaxed) && !preview.load(Ordering::Relaxed));
        super::stop_session(&state, "A");
        assert!(flag.load(Ordering::Relaxed) && preview.load(Ordering::Relaxed));
    }

    #[test]
    fn control队列合并连续move且不丢弃down与up() {
        use super::{coalesce_ctrl_moves, CtrlMsg};
        let (tx, rx) = std::sync::mpsc::channel();
        // 连续 3 个 MOVE 后紧跟 1 个 UP：应合并成最后一个 MOVE，并保留 UP 给下一轮
        tx.send(CtrlMsg::Touch { action: 2, x: 10, y: 20, w: 600, h: 1080 }).unwrap();
        tx.send(CtrlMsg::Touch { action: 2, x: 30, y: 40, w: 600, h: 1080 }).unwrap();
        tx.send(CtrlMsg::Touch { action: 1, x: 30, y: 40, w: 600, h: 1080 }).unwrap();

        let (sent, pending) = coalesce_ctrl_moves(
            CtrlMsg::Touch { action: 2, x: 1, y: 2, w: 600, h: 1080 },
            &rx,
        );
        assert!(matches!(sent, CtrlMsg::Touch { action: 2, x: 30, y: 40, .. }));
        assert!(matches!(pending, Some(CtrlMsg::Touch { action: 1, x: 30, y: 40, .. })));

        // DOWN 不参与合并
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(CtrlMsg::Touch { action: 2, x: 9, y: 9, w: 600, h: 1080 }).unwrap();
        let (sent2, pending2) = coalesce_ctrl_moves(
            CtrlMsg::Touch { action: 0, x: 5, y: 5, w: 600, h: 1080 },
            &rx2,
        );
        assert!(matches!(sent2, CtrlMsg::Touch { action: 0, x: 5, y: 5, .. }));
        assert!(pending2.is_none());
    }

    #[test]
    fn 设置页与画面设置均提供h264档次选择且前后端一致() {
        let html = include_str!("../../src/index.html");
        let device_pane = html
            .split("id=\"paneConnection\"")
            .nth(1)
            .expect("缺少 paneConnection")
            .split("id=\"paneNetwork\"")
            .next()
            .unwrap();
        assert!(device_pane.contains("id=\"selH264Profile\""), "设置页画面与性能缺少 H.264 档次下拉框");
        let sc_win = html.split("id=\"scWin\"").nth(1).expect("缺少 scWin");
        assert!(sc_win.contains("id=\"scProfile\""), "画面设置弹窗缺少 H.264 档次下拉框");
        assert!(sc_win.contains("id=\"scEncMode\""), "画面设置状态区缺少实时编码档次显示节点");

        let js = include_str!("../../src/main.js");
        assert!(js.contains("selH264Profile"), "main.js 应绑定设置页 selH264Profile");
        assert!(js.contains("h264Profile:"), "main.js 调用 stream_opts_set 应传递 h264Profile");
    }

    #[test]
    fn 代理设置支持三态切换自定义与测试() {
        let html = include_str!("../../src/index.html");
        let device_pane = html
            .split("id=\"paneNetwork\"")
            .nth(1)
            .expect("缺少 paneNetwork")
            .split("id=\"paneData\"")
            .next()
            .unwrap();
        for id in [
            "id=\"proxyModeSeg\"",
            "id=\"modelNetworkSeg\"",
            "data-mode=\"auto\"",
            "data-mode=\"off\"",
            "data-mode=\"custom\"",
            "id=\"inpProxyUrl\"",
            "id=\"inpProxyUser\"",
            "id=\"inpProxyPass\"",
            "id=\"btnProxyTest\"",
            "id=\"btnProxySave\"",
            "id=\"proxyHint\"",
        ] {
            assert!(device_pane.contains(id), "设置页代理控件缺少：{id}");
        }
        let js = include_str!("../../src/main.js");
        for sym in ["proxy_config_get", "proxy_config_set", "proxy_model_set", "proxy_test"] {
            assert!(js.contains(sym), "main.js 缺少代理 IPC 调用：{sym}");
        }
    }

    #[test]
    fn 新建绑定实例支持远程adb绑定与测试() {
        let html = include_str!("../../src/index.html");
        let cfg = html
            .split("id=\"cfgWin\"")
            .nth(1)
            .expect("缺少 cfgWin")
            .split("id=\"monWin\"")
            .next()
            .unwrap();
        for id in [
            "id=\"cfgKindSeg\"",
            "id=\"cfgLocalPane\"",
            "id=\"cfgRemotePane\"",
            "id=\"inpRemName\"",
            "id=\"inpRemAddr\"",
            "id=\"btnRemTest\"",
            "id=\"remHint\"",
        ] {
            assert!(cfg.contains(id), "新建/绑定弹窗缺少控件：{id}");
        }
        let js = include_str!("../../src/main.js");
        assert!(js.contains("新建/绑定实例"), "侧栏按钮文案应改为「新建/绑定实例」");
        for sym in ["remote_bind", "remote_unbind", "remote_test", "remote_connect", "remote_disconnect"] {
            assert!(js.contains(sym), "main.js 缺少远程实例 IPC 调用：{sym}");
        }
    }

    #[test]
    fn 不支持uhid的设备在发送创建包前被拦截回退() {
        assert!(super::parse_uhid_probe("__UHID_OK__\n", "").is_ok());
        let err1 = super::parse_uhid_probe("", "sh: can't create /dev/uhid: No such device")
            .unwrap_err();
        assert!(err1.contains("不支持 /dev/uhid") && err1.contains("No such device"), "{err1}");
        let err2 = super::parse_uhid_probe("", "open failed: EACCES (Permission denied)")
            .unwrap_err();
        assert!(err2.contains("回退到普通键盘注入"), "{err2}");
    }

    #[test]
    fn 残缺x86库自动改用arm架构安装与zip统计() {
        // 构造一个合法的最小 ZIP（4 个 x86 .so + 10 个 armeabi-v7a .so）
        let mut names: Vec<String> = (0..4).map(|i| format!("lib/x86/stub{i}.so")).collect();
        names.extend((0..10).map(|i| format!("lib/armeabi-v7a/full{i}.so")));
        names.push("AndroidManifest.xml".into());

        let mut buf: Vec<u8> = Vec::new();
        let mut cd: Vec<u8> = Vec::new();
        for name in &names {
            let nb = name.as_bytes();
            let off = buf.len() as u32;
            // Local file header (30 + name_len)
            buf.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            buf.extend_from_slice(&[0u8; 22]);
            buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(nb);

            // Central directory header (46 + name_len)
            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&[0u8; 24]);
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0u8; 12]);
            cd.extend_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(nb);
        }
        let cd_off = buf.len() as u32;
        let cd_sz = cd.len() as u32;
        buf.extend_from_slice(&cd);
        // EOCD (22 bytes)
        buf.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        buf.extend_from_slice(&[0u8; 8]);
        buf.extend_from_slice(&cd_sz.to_le_bytes());
        buf.extend_from_slice(&cd_off.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!("qgenie-abi-test-{}.apk", std::process::id()));
        std::fs::write(&tmp, &buf).unwrap();
        let counts = super::apk_abi_counts(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(counts.get("x86"), Some(&4));
        assert_eq!(counts.get("armeabi-v7a"), Some(&10));

        // 带 ARM 转译的 Redroid：自动改选 armeabi-v7a
        let dev_with_arm = vec!["x86_64".into(), "x86".into(), "arm64-v8a".into(), "armeabi-v7a".into()];
        let (abi, note) = super::pick_install_abi(&dev_with_arm, &counts).expect("应自动选 armeabi-v7a");
        assert_eq!(abi, "armeabi-v7a");
        assert!(note.contains("4 个 .so") && note.contains("10 个 .so"), "{note}");

        // 纯 x86 无 ARM 转译设备：不强行切 ARM
        let dev_no_arm = vec!["x86_64".into(), "x86".into()];
        assert!(super::pick_install_abi(&dev_no_arm, &counts).is_none());
    }

    #[test]
    fn 解析应用启动组件() {
        assert_eq!(
            super::parse_resolved_component("priority=0 preferredOrder=0\ntv.danmaku.bili/.MainActivityV2\n").as_deref(),
            Some("tv.danmaku.bili/.MainActivityV2")
        );

        assert_eq!(super::parse_resolved_component("No activity found"), None);
    }

    #[test]
    fn 舞台持久化不缩小且支持外侧与内下方快捷按钮设置() {
        let html = include_str!("../../src/index.html");
        assert!(html.contains("id=\"selStagebarPos\""), "外观页缺少快捷按钮位置选择框");
        assert!(html.contains("value=\"outside-right\"") && html.contains("value=\"outside-bottom\"") && html.contains("value=\"inside-bottom\""),
            "快捷按钮位置应提供舞台外侧与舞台内下方选项");
        assert!(html.contains("class=\"stage-body\""), "stagebar 应移入 stage-body 以支持紧贴舞台外侧展示");

        let js = include_str!("../../src/main.js");
        assert!(js.contains("STAGE_LAYOUT_KEY") && js.contains("saveStageLayout"), "应持久化舞台摆放位置与大小");
        assert!(js.contains("orientationFlipped"), "同方向投屏微调比例不应触发 fitStage 导致画面缩小");
        assert!(js.contains("scSetLoaded"), "画面设置加载完成前应禁止提交默认值覆盖 stream.json");
        assert!(js.contains("applyStagebarPos"), "应支持实时切换快捷按钮停靠位置");
    }

    #[test]
    fn 舞台采用相对比例位置且agent分隔条按起点差值无偏移拖动() {
        let js = include_str!("../../src/main.js");
        assert!(js.contains("captureStageRelPos") && js.contains("stageLayout.rx"), "舞台应按相对比例 rx/ry 持久化，避免窗口尺寸变化时被挤靠右");
        assert!(js.contains("ResizeObserver"), "舞台应监听容器宽度变化（含分隔条拖动）实时重排");
        assert!(!js.contains("armRectRight"), "不应保留用 stage.right 减 clientX 的错误分隔条公式");
        assert!(js.contains("drag.startW + (drag.startX - e.clientX)"), "Agent 分隔条应按按下时的起始位置与宽度做 1:1 差值计算");
        assert!(js.contains("agentWidth"), "Agent 栏宽度应持久化");

        let dir = std::env::temp_dir().join(format!("qgenie-wingeom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("window.json");
        let g = super::WinGeom { width: 1600, height: 960, x: 40, y: 20, has_pos: true, maximized: true };
        super::save_win_geom_to(&p, &g);
        assert_eq!(super::load_win_geom_from(&p), Some(g));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 新建实例页含aosp镜像且移除atd预设playstore与权限栏() {
        let html = include_str!("../../src/index.html");
        let cfg = html
            .split("id=\"cfgWin\"")
            .nth(1)
            .expect("缺少 cfgWin")
            .split("id=\"monWin\"")
            .next()
            .unwrap();
        assert!(cfg.contains("data-tag=\"default\""), "新建实例页应包含 AOSP 纯净版镜像选项");
        assert!(cfg.contains("data-tag=\"google_apis\""), "新建实例页应保留 Google APIs 镜像");
        assert!(!cfg.contains("aosp_atd") && !cfg.contains("ATD"), "应彻底移除 ATD 镜像选项");
        assert!(!cfg.contains("id=\"presetSec\""), "应删掉「做什么用」预设栏");
        assert!(!cfg.contains("data-tag=\"playstore\""), "应删掉 Google Play 镜像选项");
        assert!(!cfg.contains("id=\"selPerm\""), "应删掉「权限」一栏");
        assert!(!cfg.contains("id=\"agentWarn\""), "应删掉多余的 Agent 接入提示");
        assert!(!cfg.contains("id=\"advToggle\""), "高级选项应直接展开，不再折叠");
        assert!(cfg.contains("id=\"probeSdk\"") && cfg.contains("id=\"probeWarn\""), "环境探测条应保留细化卡片结构");

        for id in ["id=\"castTip\"", "id=\"senseTip\"", "id=\"agentInputHint\""] {
            assert!(html.contains(id), "缺少实例未启动小字提醒节点：{id}");
        }
        let js = include_str!("../../src/main.js");
        for sym in ["showCastTip", "showSenseTip", "flashInputHint", "syncIdleHints"] {
            assert!(js.contains(sym), "main.js 缺少未启动提醒逻辑：{sym}");
        }
    }

    #[test]
    fn 首次冷启动防误杀与彻底清理会话历史回归保护() {
        let main_rs = include_str!("main.rs");
        let scrcpy_rs = include_str!("scrcpy.rs");
        let js = include_str!("../../src/main.js");

        assert!(
            main_rs.contains("SnapshotHealth::Missing"),
            "无快照首次启动应显式识别为冷启动，避免前端 22s 误判卡死"
        );
        assert!(
            !scrcpy_rs.contains("EmptyHomeActivity") && !scrcpy_rs.contains("debug.hwui.drawing_enabled"),
            "scrcpy.rs 中不应残留 ATD 专用兜底代码"
        );
        assert!(
            js.contains("note.indexOf('冷启动') >= 0") && js.contains("retried: isCold"),
            "前端应根据后端冷启动提示抑制 22 秒误杀自愈"
        );
        assert!(
            js.contains("pktSeen = 0;"),
            "detach 时应重置 pktSeen，避免跨实例残留统计"
        );
        assert!(
            main_rs.contains("fn purge_instance_agent_data")
                && main_rs.contains("store::purge(name)")
                && main_rs.contains("agent::purge_instance_notes(name)"),
            "删除/新建实例应通过 purge_instance_agent_data 清理内存与磁盘会话历史"
        );
        assert!(
            js.contains("onAgentKeyChange('')"),
            "前端删除实例后必须调用 onAgentKeyChange('') 重置 lastAgentKey 与聊天面板"
        );
        assert!(
            js.contains("setFootStatus") && js.contains("footMsHoldUntil"),
            "底栏操作反馈应保持可读，不被 1 秒帧率轮询立刻覆盖"
        );
    }

    #[test]
    fn 设置页预装apk配置与首次开机自动安装回归保护() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let main_rs = include_str!("main.rs");
        let avd_rs = include_str!("avd.rs");

        for id in [
            "id=\"preinstallCard\"",
            "id=\"setPreinstallDir\"",
            "id=\"btnPreinstallRefresh\"",
            "id=\"btnPreinstallOpen\"",
            "id=\"preinstallList\"",
        ] {
            assert!(html.contains(id), "设置页缺少预装 APK 控件：{id}");
        }
        assert!(
            js.contains("preinstall_list")
                && js.contains("preinstall_open_dir")
                && js.contains("preinstall_delete")
                && js.contains("preinstall-progress")
                && js.contains("delBtn.disabled = true"),
            "前端应完整接线预装 APK 列表、打开目录、刷新、删除与 helper.apk 删除置灰"
        );
        assert!(
            main_rs.contains("preinstall::run_first_boot_install")
                && main_rs.contains("preinstall::run_first_boot_setup")
                && main_rs.contains("preinstall::ensure_ready()")
                && avd_rs.contains("crate::preinstall::mark_pending")
                && avd_rs.contains("crate::preinstall::mark_first_boot_pending"),
            "新建实例首次启动应自动执行系统设置调整与预装 APK 安装"
        );
        for id in [
            "id=\"swFbSlimGoogle\"",
            "id=\"swFbAirplane\"",
            "id=\"selFbLang\"",
            "id=\"selFbTz\"",
            "id=\"swFbStayAwake\"",
            "id=\"slimGoogleRow\"",
            "id=\"swCfgSlimGoogle\"",
            "id=\"fbSec\"",
            "id=\"selCfgFbLang\"",
            "id=\"selCfgFbTz\"",
            "id=\"swCfgFbAirplane\"",
            "id=\"swCfgFbStayAwake\"",
            "id=\"swPauseOnMin\"",
        ] {
            assert!(html.contains(id), "缺少首次启动系统设置或最小化开关控件：{id}");
        }
        assert!(
            !html.contains("id=\"paneShortcuts\"") && !html.contains("data-p=\"shortcuts\""),
            "设置页应已删掉快捷键一项"
        );
        assert!(
            html.contains("value=\"zh-CN\"")
                && html.contains("value=\"en-US\"")
                && html.contains("value=\"ja-JP\""),
            "系统语言选项应覆盖中文、英语、日语"
        );
        assert!(
            js.contains("first_boot_opts_get")
                && js.contains("first_boot_opts_set")
                && js.contains("slim_google")
                && js.contains("pauseOnMinimize")
                && js.contains("w.style.transform = 'none'")
                && js.contains("仅 32 位"),
            "前端应接入首次启动系统设置、最小化关闭投屏开关、固定像素定位防跳动与纯 32 位 APK 预警"
        );
        let pre_rs = include_str!("preinstall.rs");
        assert!(
            !pre_rs.contains("pkill -f") && main_rs.contains("stop_matching_stream(&st, &serial, Some(id))")
                && main_rs.contains("if restarted")
                && pre_rs.contains("effective_first_boot_opts")
                && pre_rs.contains("架构不兼容"),
            "框架重载切换语言后应清理旧 scrcpy-server 触发重连，支持单实例首次启动设置覆写，且预装失败报出架构不兼容原因"
        );
    }

    #[test]
    fn 启动动画设置页与实例切换过渡聊天动效与舞台启动进度条回归保护() {
        let html = include_str!("../../src/index.html");
        let splash = include_str!("../../src/splash.html");
        let conf = include_str!("../tauri.conf.json");
        let css = include_str!("../../src/style.css");
        let js = include_str!("../../src/main.js");
        let main_rs = include_str!("main.rs");

        // 无边框全透明仅图标闪烁启动窗 + 主窗先隐藏待加载完成后现身防偏移
        assert!(
            conf.contains("\"label\": \"splash\"")
                && conf.contains("\"decorations\": false")
                && conf.contains("\"transparent\": true")
                && conf.contains("\"shadow\": false")
                && conf.contains("\"visible\": false"),
            "tauri.conf.json 应配置无边框全透明启动窗且主窗初始隐藏以防启动偏移"
        );
        assert!(
            splash.contains("background: transparent")
                && splash.contains("qgenieBlink")
                && splash.contains("src=\"logo.png\"")
                && !splash.contains("boot-bar")
                && !splash.contains("正在初始化"),
            "splash.html 应无背景、无进度条与文字，仅保留 Qgenie 图标闪烁"
        );
        assert!(
            !html.contains("id=\"bootSplash\"")
                && main_rs.contains("fn app_ready")
                && main_rs.contains("main_revealed")
                && js.contains("invoke('app_ready')"),
            "应通过原生透明启动窗 + app_ready 现身主窗，避免启动后窗口位置偏移"
        );
        for id in [
            "id=\"bootProg\"",
            "id=\"bpFill\"",
            "id=\"bpPct\"",
            "id=\"agentTyping\"",
        ] {
            assert!(html.contains(id), "缺少动画或启动进度条 DOM 节点：{id}");
        }
        for kf in [
            "@keyframes paneIn",
            "@keyframes modalPopIn",
            "@keyframes stageSwitchIn",
            "@keyframes chatSwitchIn",
            "@keyframes msgUserIn",
            "@keyframes msgAgentIn",
            "@keyframes typingBounce",
            "@keyframes progSheen",
            "prefers-reduced-motion",
        ] {
            assert!(css.contains(kf), "style.css 缺少动效定义：{kf}");
        }
        for sym in [
            "finishBootSplash",
            "replayAnim",
            "startAgentTypeReveal",
            "updateBootProgress",
            "completeBootProgress",
        ] {
            assert!(js.contains(sym), "main.js 缺少动效或进度条控制函数：{sym}");
        }
    }

    #[test]
    fn webui远程访问设置页鉴权登录与浏览器通道回归保护() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let main_rs = include_str!("main.rs");
        let webui_rs = include_str!("webui.rs");

        for id in [
            "id=\"webUiCard\"",
            "id=\"swWebUiEnable\"",
            "id=\"webUiBindSeg\"",
            "id=\"inpWebUiPort\"",
            "id=\"inpWebUiToken\"",
            "id=\"btnWebUiSave\"",
            "id=\"btnWebUiRegenTok\"",
            "id=\"webUiUrls\"",
            "id=\"webAuthMask\"",
            "id=\"webAuthForm\"",
            "id=\"btnPreinstallUpload\"",
        ] {
            assert!(html.contains(id), "缺少 WebUI 配置或登录门禁控件：{id}");
        }
        assert!(
            js.contains("IS_WEB_MODE")
                && js.contains("/api/invoke/")
                && js.contains("/ws/stream")
                && js.contains("/ws/events")
                && js.contains("webui_status")
                && js.contains("webui_config_set")
                && js.contains("webui_regen_token")
                && js.contains("pluginAssetUrl"),
            "前端应完整支持 WebUI HTTP/WS 传输适配、鉴权登录与设置页配置"
        );
        assert!(
            main_rs.contains("fn dispatch_web_rpc")
                && main_rs.contains("fn emit_both")
                && main_rs.contains("fn webui_config_set")
                && webui_rs.contains("serve_upgraded_stream")
                && webui_rs.contains("/api/auth/login")
                && webui_rs.contains("/api/upload"),
            "后端应具备完整单端口 WebUI 服务、鉴权、文件上传、流复用与事件广播"
        );
    }

    #[test]
    fn android专业调试工具包与调试模式切换回归保护() {
        let html = include_str!("../../src/index.html");
        let css = include_str!("../../src/style.css");
        let js = include_str!("../../src/main.js");
        let runner_rs = include_str!("runner.rs");
        let debug_rs = include_str!("debug.rs");

        for id in [
            "id=\"popMode\"",
            "id=\"btnMode\"",
            "id=\"modeTx\"",
            "id=\"selAgentMode\"",
            "data-mode=\"general\"",
            "data-mode=\"debug\"",
        ] {
            assert!(html.contains(id), "index.html 缺少模式切换控件：{id}");
        }
        assert!(css.contains(".foot-btn.debug"), "style.css 缺少调试模式高亮样式");
        assert!(
            js.contains("MODE_TX")
                && js.contains("setAgentMode")
                && js.contains("key: 'mode'")
                && js.contains("cfg.mode"),
            "main.js 缺少模式切换状态同步与配置持久化逻辑"
        );
        assert!(
            runner_rs.contains("DEBUG_MODE_SOP")
                && runner_rs.contains("tool_specs_for_mode")
                && runner_rs.contains("build_system_prompt_for_mode"),
            "runner.rs 缺少调试模式工具隔离与 SOP 注入"
        );
        for tool in [
            "inspect_apk",
            "crash",
            "logs",
            "device_fs",
            "device_shell",
            "emu_ctl",
            "read_skill",
        ] {
            assert!(
                crate::tool::def(tool).is_some(),
                "tool.rs 缺少通用万能底座工具登记：{tool}"
            );
            assert!(
                runner_rs.contains(&format!("\"{tool}\"")),
                "runner.rs 缺少通用万能底座工具处理：{tool}"
            );
        }
        for removed in [
            "setting_get",
            "setting_set",
            "app_ctl",
            "dumpsys",
            "getprop",
            "native_crash",
            "intent",
            "net_diag",
            "perf_probe",
        ] {
            assert!(
                crate::tool::def(removed).is_none(),
                "冗余壳工具 {removed} 应该已从 tool.rs 删除"
            );
        }
        assert!(
            debug_rs.contains("pub fn check_shell_safety")
                && debug_rs.contains("pub fn classify_shell_cmd")
                && debug_rs.contains("pub fn classify_emu_cmd")
                && debug_rs.contains("pub fn clear_logs")
                && debug_rs.contains("pub fn crash_ex")
                && debug_rs.contains("pub fn inspect_apk")
                && debug_rs.contains("pub fn device_fs")
                && debug_rs.contains("pub fn device_shell")
                && debug_rs.contains("pub fn emu_ctl"),
            "debug.rs 缺少万能底座后端实现"
        );
        let skills_rs = include_str!("skills.rs");
        let host_rs = include_str!("host.rs");
        assert!(
            html.contains("data-p=\"skills\"")
                && html.contains("id=\"paneSkills\"")
                && html.contains("id=\"skillsList\"")
                && html.contains("id=\"skillForm\"")
                && js.contains("loadSkills")
                && js.contains("skills_list")
                && js.contains("skill_save")
                && skills_rs.contains("android-system-sim")
                && skills_rs.contains("app-bilibili")
                && host_rs.contains("\"android\""),
            "缺少按需 SKILL.md 技能体系或 Google android CLI 白名单"
        );
    }

    #[test]
    fn agent提示上移_权限移入设置页与mcp扩展能力回归保护() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let runner_rs = include_str!("runner.rs");
        let main_rs = include_str!("main.rs");
        let mcp_rs = include_str!("mcp.rs");

        // 1) 未启动/未连接提示位于启用感知（senseTip）之下、聊天区（agentScroll）之上
        let pos_sense_tip = html.find("id=\"senseTip\"").expect("缺少 senseTip");
        let pos_input_hint = html.find("id=\"agentInputHint\"").expect("缺少 agentInputHint");
        let pos_scroll = html.find("id=\"agentScroll\"").expect("缺少 agentScroll");
        assert!(
            pos_sense_tip < pos_input_hint && pos_input_hint < pos_scroll,
            "agentInputHint 应位于 senseTip 之下、agentScroll 之上"
        );

        // 2) 发送区移除权限修改按钮与权限浮层，原位换为模式切换，只读/允许操作进入设置页
        assert!(!html.contains("id=\"btnPerm\""), "消息发送区不应再保留 btnPerm");
        assert!(!html.contains("id=\"popPerm\""), "消息发送区不应再保留 popPerm");
        let pos_plus = html.find("id=\"btnPlus\"").expect("缺少 btnPlus");
        let pos_mode = html.find("id=\"btnMode\"").expect("缺少 btnMode");
        let pos_model = html.find("id=\"btnModel\"").expect("缺少 btnModel");
        assert!(
            pos_plus < pos_mode && pos_mode < pos_model,
            "btnMode 应位于原权限按钮位置（btnPlus 与 btnModel 之间）"
        );
        for id in [
            "id=\"agentPermSeg\"",
            "data-perm-mode=\"readonly\"",
            "data-perm-mode=\"operate\"",
            "data-perm-mode=\"auto\"",
            ">完全权限</button>",
            "id=\"selApproval\"",
        ] {
            assert!(html.contains(id), "设置页缺少 Agent 权限控件：{id}");
        }

        // 3) MCP 扩展能力前后端全链路检查
        for id in [
            "data-p=\"mcp\"",
            "id=\"paneMcp\"",
            "id=\"mcpList\"",
            "id=\"mcpForm\"",
            "id=\"mcpTransSeg\"",
            "id=\"mcpImportBox\"",
            "id=\"swMcpApprove\"",
        ] {
            assert!(html.contains(id), "index.html 缺少 MCP 管理界面元素：{id}");
        }
        for sym in [
            "loadMcpServers",
            "mcp_list",
            "mcp_save",
            "mcp_delete",
            "mcp_set_enabled",
            "mcp_reconnect",
            "mcp_import_json",
        ] {
            assert!(js.contains(sym), "main.js 缺少 MCP 交互逻辑：{sym}");
        }
        let registry=include_str!("runner/registry.rs");
        assert!(runner_rs.contains("registry.resolve(") && registry.contains("crate::mcp::active_tools()")
            && registry.contains("crate::mcp::find_tool") && registry.contains("crate::mcp::call_tool")
            && registry.contains("\"mcp_call\""),"统一注册表缺少 MCP 发现、审批或分发");
        assert!(
            main_rs.contains("mod mcp;")
                && main_rs.contains("crate::mcp::init_on_startup()")
                && main_rs.contains("crate::mcp::stop_all()")
                && main_rs.contains("crate::mcp::context_summary()")
                && mcp_rs.contains("parse_import_json")
                && mcp_rs.contains("parse_http_jsonrpc_body"),
            "后端缺少 MCP 生命周期与协议实现"
        );
    }

    #[test]
    fn 代码复制按钮支持悬停和键盘聚焦且校验复制结果() {
        let js = include_str!("../../src/main.js");
        let css = include_str!("../../src/style.css");
        assert!(css.contains(".md-code-wrap:hover .md-copy"));
        assert!(css.contains(".md-copy:focus-visible"));
        assert!(js.contains(r#"aria-label="复制代码""#));
        assert!(js.contains("return document.execCommand('copy')"));
        assert!(js.contains("clearTimeout(copyCodeBtn._tm)"));
    }

    #[test]
    fn agent消息markdown渲染与代码高亮回归保护() {
        let js = include_str!("../../src/main.js");
        let css = include_str!("../../src/style.css");

        for sym in [
            "function renderAgentMarkdown(",
            "function highlightCode(",
            "function renderInlineMd(",
            "function renderAgentInto(",
            "function isSafeHref(",
            "md-copy",
        ] {
            assert!(js.contains(sym), "main.js 缺少 Markdown 或代码高亮实现：{sym}");
        }
        for sel in [
            ".md-body",
            ".md-code-wrap",
            ".md-code-head",
            ".md-copy",
            ".md-file",
            ".msg-copy",
            ".md-table",
            ".md-quote",
            ".tok-kw",
            ".tok-str",
            ".tok-com",
            "html[data-theme=\"light\"] .tok-kw",
        ] {
            assert!(css.contains(sel), "style.css 缺少 Markdown 或双主题语法高亮样式：{sel}");
        }
    }

    #[test]
    fn 文件路径解析与可跳转链接和用户消息复制回归保护() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let prompt = crate::runner::build_system_prompt(None);

        // 1) open_path 目标解析（file:/// 盘符、URL 编码中文与空格、行号锚点、工作区相对路径、禁止 .. 穿越）
        let p1 = crate::resolve_open_target("file:///C:/Users/test/My%20App/%E6%97%A5%E5%BF%97.log#L10-L20")
            .expect("应正确解析带编码与锚点的 file:/// URI");
        assert!(p1.to_string_lossy().contains("My App"));
        assert!(p1.to_string_lossy().ends_with("日志.log"));

        let p2 = crate::resolve_open_target("file:///spill/r1c1_logs.log")
            .expect("应将不带盘符的 file:/// 路径解析到工作区");
        assert!(p2.to_string_lossy().ends_with("r1c1_logs.log"));

        assert!(
            crate::resolve_open_target("file:///C:/Users/../Windows/System32").is_err(),
            "必须拒绝上级目录穿越"
        );
        assert!(
            crate::resolve_open_target("workspace://../secret.txt").is_err(),
            "工作区相对路径必须拒绝 .."
        );

        // 2) Agent 系统提示词要求积极使用 Markdown 与可跳转 file:/// 链接
        assert!(
            prompt.contains("Markdown") && prompt.contains("file:///"),
            "系统提示词应引导 Agent 积极使用 Markdown 与可跳转本地文件链接"
        );

        // 3) 前端文件跳转与用户消息复制控件完备
        assert!(html.contains("id=\"goalCopy\""), "当前轮用户消息缺少复制按钮");
        assert!(
            js.contains("isLocalFileTarget")
                && js.contains("renderFileLinkHtml")
                && js.contains("invoke('open_path'")
                && js.contains("copyMsgBtn")
                && js.contains("MSG_COPY_IC"),
            "main.js 缺少文件链接跳转或用户消息复制逻辑"
        );
    }

    #[test]
    fn 多版本android前台activity解析兼容() {
        let a16 = "  topResumedActivity=ActivityRecord{abc123 u0 tv.danmaku.bili/.MainActivityV2 t42}";
        assert_eq!(
            crate::parse_resumed_activity(a16).as_deref(),
            Some("tv.danmaku.bili/.MainActivityV2")
        );

        let a10 = "  mResumedActivity: ActivityRecord{9f8a7b u0 tv.danmaku.bili/.MainActivityV2 t15}";
        assert_eq!(
            crate::parse_resumed_activity(a10).as_deref(),
            Some("tv.danmaku.bili/.MainActivityV2")
        );

        let a12 = "  ResumedActivity: ActivityRecord{112233 u0 com.tencent.mm/.ui.LauncherUI t8}";
        assert_eq!(
            crate::parse_resumed_activity(a12).as_deref(),
            Some("com.tencent.mm/.ui.LauncherUI")
        );

        let win = "  mCurrentFocus=Window{445566 u0 StatusBar}\n  mFocusedApp=ActivityRecord{778899 u0 tv.danmaku.bili/.MainActivityV2 t9}";
        assert_eq!(
            crate::parse_resumed_activity(win).as_deref(),
            Some("tv.danmaku.bili/.MainActivityV2")
        );
    }

    #[test]
    fn 开发者模式分层引导弹窗与真机防熄屏闭环回归保护() {
        let html = include_str!("../../src/index.html");
        let css = include_str!("../../src/style.css");
        let js = include_str!("../../src/main.js");
        let main_rs = include_str!("main.rs");

        // 1) 首次偏好引导弹窗与开发者模式开关 + 快捷键
        for id in ["id=\"roleMask\"", "id=\"roleWin\"", "id=\"btnRoleUser\"", "id=\"btnRoleDev\"", "id=\"btnRoleSkip\"", "id=\"swDevMode\""] {
            assert!(html.contains(id), "index.html 缺少 {id}");
        }
        assert!(html.contains("qgenie.devMode") && html.contains("data-dev-only"), "index.html 缺少首帧 data-dev 初始化或 data-dev-only 标注");
        assert!(css.contains("html:not([data-dev=\"1\"]) [data-dev-only]"), "style.css 缺少开发者模式分层隐藏规则");
        assert!(
            js.contains("maybeShowRoleModal")
                && js.contains("setDevMode")
                && js.contains("key: 'dev_mode'")
                && js.contains("e.ctrlKey && e.shiftKey"),
            "main.js 缺少首次引导弹窗、开发者模式同步或 Ctrl+Shift+D 快捷键"
        );
        // 仅模型压缩阈值属于开发者调优，其他设置两种模式均可用。
        let set_start = html.find("id=\"setWin\"").expect("缺少 setWin");
        let set_end = html.find("id=\"plugMask\"").expect("缺少 plugMask");
        let set_slice = &html[set_start..set_end];
        let mut rest = set_slice.to_string();
        for prefix in ["inp", "cp"] {
            let field = format!("<div class=\"field\" data-dev-only>\n            <label for=\"{prefix}CompactPercent\">");
            rest = rest.replace("\r\n", "\n");
            assert!(rest.contains(&field), "缺少开发者模型压缩阈值 {prefix}");
            rest = rest.replacen(&field, "", 1);
        }
        assert!(!rest.contains("data-dev-only"), "其他设置不应按开发者模式隐藏");

        // 2) 真机自动发现、防误杀/防 settle_home、无线配对
        assert!(
            js.contains("physicalInsts")
                && js.contains("unauthDevices")
                && js.contains("isPhysicalInst")
                && js.contains("!isRemoteInst(nm) && !isPhysicalInst(nm)")
                && js.contains("invoke('adb_pair'")
                && js.contains("invoke('adb_tcpip'"),
            "main.js 缺少真机自动发现、settle_home 防护或无线配对逻辑"
        );
        for id in ["id=\"inpPairAddr\"", "id=\"inpPairCode\"", "id=\"btnRemPair\""] {
            assert!(html.contains(id), "index.html 缺少无线配对控件 {id}");
        }

        // 3) 画面设置真机防熄屏 / 熄屏投屏 / 断开锁屏 & 快捷开关
        for id in ["id=\"scPowerSec\"", "id=\"scStayAwake\"", "id=\"scTurnOff\"", "id=\"scPowerOffClose\"", "id=\"btnStageScreenPower\""] {
            assert!(html.contains(id), "index.html 缺少真机电源控件 {id}");
        }
        assert!(
            js.contains("stayAwake")
                && js.contains("turnScreenOff")
                && js.contains("powerOffOnClose")
                && js.contains("invoke('device_screen_power'"),
            "main.js 缺少真机电源设置传递或快捷熄屏切换"
        );
        for cmd in ["\"adb_pair\"", "\"adb_tcpip\"", "\"device_screen_power\"", "\"stayAwake\"", "\"turnScreenOff\"", "\"powerOffOnClose\""] {
            assert!(main_rs.contains(cmd), "main.rs 缺少 WebUI RPC / 选项映射 {cmd}");
        }
    }

    #[test]
    fn 开发者舞台二件套_ui检视器与实时logcat抽屉回归保护() {
        let html = include_str!("../../src/index.html");
        let css = include_str!("../../src/style.css");
        let js = include_str!("../../src/main.js");
        let main_rs = include_str!("main.rs");

        // 1) 开发者舞台顶栏：Activity 胶囊 + UI 检视 + Logcat 开关
        for id in [
            "id=\"stageDevBar\"",
            "id=\"devActPill\"",
            "id=\"devActText\"",
            "id=\"btnDevInspect\"",
            "id=\"btnDevLogcat\"",
            "id=\"devLogErrBadge\"",
        ] {
            assert!(html.contains(id), "index.html 缺少开发者舞台顶栏控件 {id}");
        }

        // 2) UI Inspector 叠加层与属性浮卡
        for id in [
            "id=\"inspectOverlay\"",
            "id=\"inspectHoverBox\"",
            "id=\"inspectPinBox\"",
            "id=\"inspectCard\"",
            "id=\"icCopyId\"",
            "id=\"icCopyJson\"",
            "id=\"icParent\"",
            "id=\"icChild\"",
            "id=\"icToAgent\"",
        ] {
            assert!(html.contains(id), "index.html 缺少 UI Inspector 控件 {id}");
        }
        assert!(
            js.contains("function toggleInspector")
                && js.contains("function inspectHitTest")
                && js.contains("function refreshInspectTree")
                && js.contains("invoke('ui_tree'"),
            "main.js 缺少 UI Inspector 核心逻辑"
        );
        assert!(
            css.contains(".inspect-overlay") && css.contains(".inspect-card"),
            "style.css 缺少 UI Inspector 样式"
        );

        // 3) 实时 Logcat 抽屉：当前应用过滤 / 正则 / 着色 / 清屏清缓冲 / 一键交给 Agent 诊断
        for id in [
            "id=\"dbgResize\"",
            "id=\"dbgOnlyPkg\"",
            "id=\"dbgRegex\"",
            "id=\"dbgPause\"",
            "id=\"dbgClearView\"",
            "id=\"dbgClearDev\"",
            "id=\"dbgToAgent\"",
            "id=\"dbgLogList\"",
            "id=\"dbgTailBtn\"",
        ] {
            assert!(html.contains(id), "index.html 缺少实时 Logcat 控件 {id}");
        }
        assert!(
            js.contains("function dbgStartStream")
                && js.contains("function dbgSendToAgent")
                && js.contains("invoke('debug_logcat_start'")
                && js.contains("invoke('debug_logcat_poll'")
                && js.contains("invoke('debug_logs_clear'")
                && js.contains("invoke('debug_pkg_pids'"),
            "main.js 缺少实时流式 Logcat 或一键交给 Agent 诊断逻辑"
        );
        assert!(
            css.contains(".log-row.lv-E") && css.contains(".log-row.lv-W"),
            "style.css 缺少 Logcat 级别着色样式"
        );

        // 4) 后端命令、退出回收与 ui_tree 真机 uiautomator 兜底
        for tok in [
            "\"debug_logcat_start\"",
            "\"debug_logcat_poll\"",
            "\"debug_logcat_stop\"",
            "\"debug_logs_clear\"",
            "\"debug_pkg_pids\"",
            "debug::stop_all_logcats()",
            "ui::dump_uiautomator",
        ] {
            assert!(main_rs.contains(tok), "main.rs 缺少 {tok}");
        }
    }

    #[test]
    fn 外部热通道ctl与五大agent技能导出及mcp端点回归保护() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let main_rs = include_str!("main.rs");
        let webui_rs = include_str!("webui.rs");

        // 1) CLI 入口、热通道监听与 /mcp Streamable HTTP
        assert!(main_rs.contains("Some(\"ctl\")") && main_rs.contains("ctl::run_cli"));
        assert!(main_rs.contains("webui::start_local_ctl_server"));
        assert!(webui_rs.contains("req.path == \"/mcp\"") && webui_rs.contains("mcp_server::handle_http_post"));

        // 2) 五大外部 Agent 技能导出目标（Claude Code / Cursor / Codex / DeepSeek Harness / 反重力）
        let targets = crate::ctl::list_export_targets();
        let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Claude Code", "Cursor", "Codex", "DeepSeek Harness", "反重力 (Antigravity)"]
        );

        // 3) 设置页导出与 MCP 开关控件完备，且设置页不藏任何选项
        for id in [
            "id=\"swWebUiMcp\"",
            "id=\"webUiMcpRow\"",
            "id=\"btnWebUiCopyMcpCfg\"",
            "id=\"skillExportList\"",
            "id=\"btnSkillExportAll\"",
            "id=\"btnSkillExportCustom\"",
            "id=\"btnCopySkillMd\"",
        ] {
            assert!(html.contains(id), "index.html 缺少 {id}");
        }
        assert!(
            js.contains("invoke('ctl_status')")
                && js.contains("invoke('skill_export_list')")
                && js.contains("invoke('skill_export_install'")
                && js.contains("invoke('skill_export_custom'"),
            "main.js 缺少外部技能导出或热通道状态调用"
        );
    }

    #[test]
    fn agent实时流式输出与思考过程弹出回归保护() {
        let runner_rs = include_str!("runner.rs");
        let js = include_str!("../../src/main.js");
        let llm_rs = include_str!("llm.rs");
        let css = include_str!("../../src/style.css");

        // 1) 后端 SSE 流式请求、思考标签切分、桌面/WebUI 双通道推送、Turn 保留思考过程
        for tok in [
            "\"stream\": true",
            "pub fn post_tools_stream",
            "struct ThinkTagSplitter",
            "struct SseAccumulator",
            "pub fn emit_stream",
            "broadcast_event(\"agent-stream\"",
            "app.emit(\"agent-stream\"",
            "pub live_thinking: String",
            "pub live_reply: String",
            "pub live_stream_id: u64",
        ] {
            assert!(
                runner_rs.contains(tok) || llm_rs.contains(tok),
                "runner.rs/llm.rs 缺少 {tok}"
            );
        }

        // 2) 前端实时事件监听、逐字平缓吐出缓冲、折叠思考过程框与历史轮保留
        for tok in [
            "onAppEvent('agent-stream'",
            "function onAgentStreamPayload",
            "function pumpAgentStream",
            "function buildThinkBoxEl",
            "live-stream-bubble",
            "pendingFinalSession",
            "v.live_thinking",
            "v.live_reply",
        ] {
            assert!(js.contains(tok), "main.js 缺少 {tok}");
        }

        // 3) 思考过程折叠框与实时脉冲呼吸动画样式
        for tok in [
            ".think-box",
            ".think-head",
            ".think-dot",
            ".think-body",
            "@keyframes thinkPulse",
        ] {
            assert!(css.contains(tok), "style.css 缺少 {tok}");
        }
    }

    #[test]
    fn 开发者顶栏三键与性能悬浮窗指标解析回归保护() {
        assert!(crate::plugin::is_official_id("com.qgenie.perf-hud"));
        assert!(crate::plugin::is_official_id("com.qgenie.themes"));
        // 1) 启动组件解析（支持单行与多行 resolve-activity 输出）
        assert_eq!(
            super::parse_resolved_component("priority=0 preferredOrder=0\ncom.example.app/.MainActivity\n"),
            Some("com.example.app/.MainActivity".to_string())
        );
        assert_eq!(super::parse_resolved_component("No activity found\n"), None);

        // 2) 设备性能采样解析（/proc/stat CPU 差值 + /proc/meminfo + dumpsys battery + FPS）
        let raw1 = "\
cpu  1000 0 500 8500 0 0 0 0 0 0
__PL_MEM__
MemTotal:        4096000 kB
MemFree:          512000 kB
MemAvailable:    1536000 kB
Buffers:          100000 kB
Cached:           900000 kB
__PL_BAT__
Current Battery Service state:
  AC powered: false
  USB powered: true
  status: 2
  level: 82
  temperature: 345
";
        let (v1, c1) = super::parse_device_metrics_output(raw1, None, 60);
        assert!(c1.is_some());
        assert_eq!(v1["fps"], 60);
        assert!(v1["cpu_pct"].is_null(), "首次采样无基准时 cpu_pct 应为 null");
        assert_eq!(v1["mem_total_mb"], 4000.0);
        assert_eq!(v1["mem_used_mb"], 2500.0);
        assert_eq!(v1["mem_pct"], 62.5);
        assert_eq!(v1["battery_pct"], 82);
        assert_eq!(v1["temp_c"], 34.5);
        assert_eq!(v1["charging"], true);

        let raw2 = "\
cpu  1300 0 700 9000 0 0 0 0 0 0
__PL_MEM__
MemTotal:        4096000 kB
MemAvailable:    1024000 kB
__PL_BAT__
  level: 83
  temperature: 350
";
        let (v2, _) = super::parse_device_metrics_output(raw2, c1, 58);
        // dt = 11000 - 10000 = 1000, di = 9000 - 8500 = 500 -> busy = 500 -> 50.0%
        assert_eq!(v2["cpu_pct"], 50.0);
        assert_eq!(v2["fps"], 58);

        // 3) 前后端接线完备性：可自定义开发者顶栏 + 高阶插件能力与目录作用域 + 插件设置栏 + 宿主按钮插槽
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let sdk_js = include_str!("../../sdk/index.js");
        let runtime_rs = include_str!("runtime.rs");
        let plugin_rs = include_str!("plugin.rs");
        for id in [
            "id=\"btnDevBarCust\"",
            "id=\"devBarCustPop\"",
            "id=\"devBarItems\"",
            "id=\"btnDevBarCollapse\"",
            "id=\"btnDevBarExpand\"",
            "id=\"plugSlotStageHead\"",
            "id=\"plugSlotDevBar\"",
            "id=\"plugSlotStageBar\"",
            "id=\"plugSetNavGroup\"",
            "id=\"plugSetNavList\"",
            "id=\"panePlugSet\"",
            "id=\"plugSetFrame\"",
        ] {
            assert!(html.contains(id), "index.html 缺少 {id}");
        }
        assert!(
            !html.contains("id=\"plugOfficialList\""),
            "插件页不应再单设官方插件专栏"
        );
        assert!(
            plugin_rs.contains("ensure_official_seeded"),
            "plugin.rs 应提供官方插件预装入口"
        );
        for tok in [
            "applyDevBarCollapsed",
            "applyDevBarLayout",
            "renderDevBarCustPop",
            "syncPluginSettingsNav",
            "renderPluginButtons",
            "syncPluginSurfaces",
            "onPluginUiEvent",
            "resolvePluginCallerId",
            "pushStageToSurfaces",
            "appr-path-row",
            "p.official",
        ] {
            assert!(js.contains(tok), "main.js 缺少 {tok}");
        }
        for tok in [
            "\"device.metrics\"",
            "\"device.app.install\"",
            "\"device.shell\"",
            "\"device.settings.put\"",
            "\"fs.watch\"",
            "\"avd.start\"",
            "\"ui.set_button\"",
        ] {
            assert!(runtime_rs.contains(tok), "runtime.rs 缺少 {tok}");
        }
        assert!(plugin_rs.contains("scope_kind_of") && plugin_rs.contains("\"path\""));
        for tok in ["device.app.install", "device.shell", "device.settings.put", "fs.watch", "avd.start"] {
            assert!(sdk_js.contains(tok), "sdk/index.js 缺少 {tok}");
        }
    }

    #[test]
    fn 前端初始化全局状态不得落入tdz导致启动卡加载() {
        let js = include_str!("../../src/main.js");
        // dbgWire/bindScreenSettings 在脚本顶层同步执行并调用 applyDevBarLayout/pushStageToSurfaces，
        // 若后半段插件/舞台跨区全局仍使用 let/const，会在 boot() 前抛 TDZ ReferenceError 导致永远卡在"加载中"。
        for hoisted in [
            "var PLUG_DATA = null;",
            "var CAP_TITLE = null;",
            "var CAP_TIER = null;",
            "var SURF = { overlays: new Map(), dock: null };",
            "var lastStreamFps = 0;",
            "var plugBtnState = new Map();",
            "var plugSetId = null;",
            "var plugWinId = null;",
            "var lastStageUserInputAt =",
            "var plugAgentActive = new Map();",
            "var plugAgentThinking = new Set();",
        ] {
            assert!(js.contains(hoisted), "src/main.js 缺少变量提升声明: {hoisted}");
        }
        for forbidden in [
            "let PLUG_DATA",
            "const PLUG_DATA",
            "let SURF ",
            "const SURF ",
            "let plugBtnState",
            "const plugBtnState",
            "let plugSetId",
            "let plugWinId",
            "let lastStreamFps",
            "let plugAgentActive",
            "const plugAgentActive",
        ] {
            assert!(!js.contains(forbidden), "src/main.js 禁止用 let/const 声明跨区初始化全局: {forbidden}");
        }
        assert!(
            js.contains("if (!SURF || !SURF.overlays) return;"),
            "pushStageToSurfaces 必须防御初始化前的 SURF 为 undefined"
        );
    }

    #[test]
    fn 插件agent底座接线完整() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let css = include_str!("../../src/style.css");
        let sdk_js = include_str!("../../sdk/index.js");
        let sdk_dts = include_str!("../../sdk/index.d.ts");
        let runtime_rs = include_str!("runtime.rs");

        for id in [
            "id=\"plugAgentPill\"",
            "id=\"papText\"",
            "id=\"papMeta\"",
            "id=\"papDetail\"",
            "id=\"papTakeover\"",
        ] {
            assert!(html.contains(id), "index.html 缺少 {id}");
        }
        for tok in [
            "onPluginAgentEvent",
            "syncPlugAgentPill",
            "noteStageUserInput",
            "detAgentLedger",
            "plugin_activity_list",
            "plugin_agent_control",
            "plugin_user_input",
            "user_idle_ms",
            "user_active",
            "plug-ripple",
        ] {
            assert!(js.contains(tok), "main.js 缺少 {tok}");
        }
        for tok in [
            ".plug-agent-pill",
            ".screen-frame.plug-agent-active",
            ".plug-slot-btn.thinking",
            ".agent-dot.plug-ripple",
            ".det-agent-bar",
        ] {
            assert!(css.contains(tok), "style.css 缺少 {tok}");
        }
        for tok in ["\"agent.complete\"", "\"agent.run\"", "\"device.idle\""] {
            assert!(runtime_rs.contains(tok), "runtime.rs 缺少 {tok}");
        }
        for tok in ["'agent.complete'", "'agent.run'", "'device.idle'"] {
            assert!(sdk_js.contains(tok), "sdk/index.js 缺少 {tok}");
        }
        for tok in ["complete:", "run:", "idle:"] {
            assert!(sdk_dts.contains(tok), "sdk/index.d.ts 缺少 {tok}");
        }
        assert_eq!(crate::plugin::scope_kind_of("agent.invoke"), "device");
    }

    #[test]
    fn 托盘配置落盘与设置页精简人格卡契约() {
        let dir = std::env::temp_dir().join(format!(
            "qgenie_tray_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("tray.json");
        assert!(super::load_close_to_tray_from(&p), "缺省应开启关闭最小化到托盘");
        super::save_close_to_tray_to(&p, false).expect("写入 false");
        assert!(!super::load_close_to_tray_from(&p));
        super::save_close_to_tray_to(&p, true).expect("写入 true");
        assert!(super::load_close_to_tray_from(&p));
        let _ = std::fs::remove_dir_all(&dir);

        let html = include_str!("../../src/index.html");
        let css = include_str!("../../src/style.css");
        let js = include_str!("../../src/main.js");
        assert!(!html.contains("id=\"fontRange\""), "设置页应已移除对话字号");
        assert!(html.contains("id=\"swCloseToTray\""), "设置页应启用托盘开关");
        assert!(html.contains("class=\"field persona-card\""), "人格区应使用 Bento 卡片");
        assert!(css.contains(".persona-card{") && css.contains(".sh-cast svg{display:block;}"));
        assert!(js.contains("close_to_tray_get") && js.contains("close_to_tray_set"));
    }

    #[test]
    fn 模型设置页14家第三方提供商与自定义API四协议契约() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let css = include_str!("../../src/style.css");

        // 14 家第三方模型提供商（不含 ChatGPT），且 DeepSeek 带推荐标识
        for prov in [
            "deepseek", "qwen", "kimi", "zhipu", "doubao", "minimax", "stepfun",
            "step_plan", "qianfan", "openrouter", "openai", "anthropic", "gemini", "xai",
        ] {
            let attr = format!("data-prov=\"{prov}\"");
            assert!(html.contains(&attr), "index.html 缺少第三方模型提供商 {prov}");
        }
        assert!(!html.contains("data-prov=\"chatgpt\""), "不应包含需要账号登录的 ChatGPT");
        assert!(html.contains("prov-rec\">推荐</span>"), "DeepSeek 应带有推荐标识");

        // 自定义模型 API（图二字段 + 四协议 + 获取可用模型 + 推理等级）
        for id in [
            "cpId", "cpName", "cpBase", "cpProtocol", "cpKey", "cpReasoning",
            "btnCpFetchModels", "cpCatalogBox", "btnCpAddModel", "btnCpSave",
            "btnFetchProvModels", "inpReasoning",
        ] {
            assert!(html.contains(&format!("id=\"{id}\"")), "index.html 缺少控件 #{id}");
        }
        for proto in ["openai_chat", "openai_responses", "anthropic", "gemini"] {
            assert!(html.contains(&format!("value=\"{proto}\"")), "缺少协议选项 {proto}");
        }
        assert!(js.contains("agent_list_models") && js.contains("save_custom_provider"));
        assert!(css.contains(".prov-pills{") && css.contains(".cp-catalog-box{"));
    }

    #[test]
    fn 工作区栏已移除且官方插件预装带绿色标签() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let css = include_str!("../../src/style.css");
        let agent_rs = include_str!("agent.rs");
        let main_rs = include_str!("main.rs");

        // 1) 设置页工作区栏及废弃后端配置已清理
        let prod_main = main_rs.split("#[cfg(test)]").next().unwrap_or(main_rs);
        assert!(!html.contains("id=\"paneWorkspace\""), "index.html 不应再保留 paneWorkspace");
        assert!(!html.contains("data-p=\"workspace\""), "设置导航不应再保留工作区入口");
        assert!(!js.contains("refreshWsPath"), "main.js 不应残留工作区刷新逻辑");
        assert!(!agent_rs.contains("pub workspace:"), "AgentConfig 不应残留废弃 workspace 字段");
        assert!(!prod_main.contains("fn download_dir("), "main.rs 不应残留废弃 download_dir 命令");
        assert!(!prod_main.contains("\"workspace\" =>"), "agent_config_set 不应残留 workspace 分支");

        // 2) 插件页移除官方专栏，改由预装 + 绿色「官方」标签呈现
        assert!(!html.contains("id=\"plugOfficialList\""), "不应保留独立官方插件栏");
        assert!(js.contains("plug-official-tag"), "前端列表行应渲染官方标签");
        assert!(
            css.contains(".plug-official-tag{") && css.contains("var(--success)"),
            "官方标签应使用绿色 --success 语义色"
        );
        assert!(main_rs.contains("plugin::ensure_official_seeded()"));

        // 3) 官方插件预装幂等且尊重用户卸载
        let tmp = std::env::temp_dir().join(format!(
            "qgenie-official-seed-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let first = crate::plugin::ensure_official_seeded_in(&tmp).expect("首次预装应成功");
        assert_eq!(first, crate::plugin::OFFICIAL_PLUGINS.len());
        for &(id, _, _, _) in crate::plugin::OFFICIAL_PLUGINS {
            assert!(crate::plugin::is_official_id(id));
            assert!(tmp.join(id).join("manifest.json").exists(), "缺少预装插件 {id}");
        }
        assert!(!crate::plugin::is_official_id("com.example.thirdparty"));
        assert_eq!(
            crate::plugin::ensure_official_seeded_in(&tmp).expect("重复预装应幂等"),
            0
        );
        let watch = tmp.join("com.qgenie.apk-watch");
        let mw = crate::plugin::Manifest::parse(&std::fs::read_to_string(watch.join("manifest.json")).unwrap()).unwrap();
        assert!(crate::plugin::validate(&mw, "com.qgenie.apk-watch", Some(&watch)).is_empty());
        assert!(watch.join("sdk/index.js").is_file());
        let term = tmp.join("com.qgenie.adb-terminal");
        let mf = crate::plugin::Manifest::parse(&std::fs::read_to_string(term.join("manifest.json")).unwrap()).unwrap();
        assert!(crate::plugin::validate(&mf, "com.qgenie.adb-terminal", Some(&term)).is_empty());
        let dock = mf.surfaces.unwrap().dock.unwrap();
        assert_eq!(dock.anchor, "bottom");
        assert_eq!(dock.auto_mount, Some(false));
        assert!(term.join("sdk/index.js").is_file());
        // 模拟旧版 0.3.1 性能悬浮窗在磁盘上：启动应无损原地升级到内置新版并保留 data/
        let perf_dir = tmp.join("com.qgenie.perf-hud");
        let old_mf = std::fs::read_to_string(perf_dir.join("manifest.json"))
            .unwrap()
            .replace("\"0.3.2\"", "\"0.3.1\"");
        std::fs::write(perf_dir.join("manifest.json"), old_mf).unwrap();
        std::fs::create_dir_all(perf_dir.join("data")).unwrap();
        std::fs::write(perf_dir.join("data").join("keep.txt"), "ok").unwrap();
        assert_eq!(
            crate::plugin::ensure_official_seeded_in(&tmp).expect("旧版官方插件应自动升级"),
            1
        );
        let upgraded_mf = std::fs::read_to_string(perf_dir.join("manifest.json")).unwrap();
        assert!(upgraded_mf.contains("\"0.3.2\""), "升级后版本号应为 0.3.2");
        assert!(perf_dir.join("data").join("keep.txt").exists(), "升级不应删除用户 data/");

        // 模拟用户卸载其中一个官方插件：再次启动不应强行复活
        let removed_id = crate::plugin::OFFICIAL_PLUGINS[0].0;
        std::fs::remove_dir_all(tmp.join(removed_id)).expect("卸载目录失败");
        assert_eq!(
            crate::plugin::ensure_official_seeded_in(&tmp).expect("卸载后重启不应复活"),
            0
        );
        assert!(!tmp.join(removed_id).exists(), "已卸载的官方插件不应被重新创建");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn 舞台级overlay与性能悬浮窗可拖动契约() {
        let html = include_str!("../../src/index.html");
        let js = include_str!("../../src/main.js");
        let css = include_str!("../../src/style.css");
        let perf_mf = include_str!("../templates/examples/perf-hud/manifest.json");
        let perf_mjs = include_str!("../templates/examples/perf-hud/index.mjs");
        let perf_ov = include_str!("../templates/examples/perf-hud/overlay.html");
        let perf_ui = include_str!("../templates/examples/perf-hud/ui.html");

        // 1) 宿主舞台级挂载层与紧凑拖拽外壳 + 按钮 title 防闪烁守卫
        assert!(html.contains("id=\"surfStageOverlay\""), "index.html 缺少舞台级 overlay 容器");
        assert!(css.contains(".surf-stage-overlay{") && css.contains(".surf-float-wrap{"));
        for tok in [
            "bindFloatOverlayDrag",
            "onPluginOverlayLayout",
            "reparentOverlay",
            "applyFloatOverlayGeometry",
            "reclampFloatOverlays",
            "if (el.title !== nextTitle) el.title = nextTitle;",
        ] {
            assert!(js.contains(tok), "main.js 缺少 {tok}");
        }

        // 2) 性能悬浮窗模板声明舞台级可拖动 overlay、精简设置、防闪烁且迷你胶囊无基线偏移
        assert!(perf_mf.contains("\"scope\": \"stage\""));
        assert!(perf_mf.contains("\"draggable\": true"));
        assert!(!perf_mjs.contains("title: tip"), "性能悬浮窗不应每秒改写按钮 title 导致悬停闪烁");
        assert!(perf_ov.contains("overlay-layout") && perf_ov.contains("ResizeObserver"));
        assert!(!perf_ov.contains("display: inline-flex"), "迷你胶囊不应使用 inline-flex 避免基线截断");
        assert!(!perf_ui.contains("id=\"segScope\"") && !perf_ui.contains("id=\"segPos\""), "应移除显示区域和停靠角落设置");

        let tmp = std::env::temp_dir().join(format!(
            "qgenie-stage-ov-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = crate::plugin::create_template_in(&tmp, "com.qgenie.perf-hud", "性能悬浮窗", "perf-hud")
            .expect("生成 perf-hud 模板失败");
        let text = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
        let m = crate::plugin::Manifest::parse(&text).expect("manifest 解析失败");
        let errs = crate::plugin::validate(&m, "com.qgenie.perf-hud", Some(&dir));
        assert!(errs.is_empty(), "perf-hud 清单不应有校验错误: {errs:?}");
        let ov = m.surfaces.as_ref().unwrap().overlay.as_ref().unwrap();
        assert_eq!(ov.scope, "stage");
        assert!(ov.draggable);

        // 非法 scope 应被清单校验拦截
        let bad_text = text.replace("\"scope\": \"stage\"", "\"scope\": \"desktop\"");
        let bad_m = crate::plugin::Manifest::parse(&bad_text).unwrap();
        let bad_errs = crate::plugin::validate(&bad_m, "com.qgenie.perf-hud", Some(&dir));
        assert!(
            bad_errs.iter().any(|e| e.contains("scope")),
            "非法 overlay.scope 应被校验拦截"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
    #[test]
    fn 舞台提示复用节点并重置消失计时器() {
        let js = include_str!("../../src/main.js");
        let html = include_str!("../../src/index.html");
        assert_eq!(html.matches(r#"id="stageToast""#).count(), 1);
        assert!(js.contains("clearTimeout(stageToastTimer)"));
        assert!(js.contains("showStageToast(text);"));
    }

    #[test]
    fn 回到底部复用聊天贴底判断并响应内容变化() {
        let js = include_str!("../../src/main.js");
        let binding = js.split("function bindAgentJump()").nth(1).unwrap().split("})();").next().unwrap();
        assert!(binding.contains("agentAtBottom()"));
        assert!(binding.contains("observer.observe(flow)"));
        assert!(binding.contains("agentToBottom(true)"));
    }

}
