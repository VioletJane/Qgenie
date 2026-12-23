//! 单人自用 / 局域网与服务器远程访问的内置 WebUI 服务（零新增 crate，纯 std）。
//!
//! 单端口同时托管：
//!   - 静态前端资源：`GET /`、`/style.css`、`/main.js`、`/favicon.ico`（直接内嵌编译产物）
//!   - 鉴权接口：`GET /api/auth/status`、`POST /api/auth/login`、`POST /api/auth/logout`
//!   - RPC 桥接：`POST /api/invoke/<cmd>`（复用主进程全部 Tauri 命令逻辑）
//!   - 文件上传：`POST /api/upload?target=attach|preinstall|drop&name=<filename>`
//!   - 实时事件推送：`GET /ws/events`（WebSocket 文本帧广播 `sc-lost`、`agent-act`、`frame` 等）
//!   - 音视频二进制流：`GET /ws/stream?serial=...`（直接复用 `ws_stream::serve_upgraded_stream`）
//!   - 插件沙箱资源：`GET /plugins/<id>/<rel>`（复用 `plugin::serve` + `PLUGIN_CSP`）

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use crate::bridge::AppHandle;

fn accepts_gzip(value: &str) -> bool {
    value.split(',').any(|item| {
        let mut parts = item.split(';').map(str::trim);
        parts.next().is_some_and(|e| e.eq_ignore_ascii_case("gzip"))
            && parts.all(|p| p.strip_prefix("q=").and_then(|s| s.parse::<f32>().ok()).is_some_and(|q| q > 0. && q <= 1.))
    })
}

fn static_asset(path: &str, gzip: bool) -> Option<(&'static str, &'static str, &'static [u8], bool)> {
    macro_rules! asset {
        ($name:literal, $mime:literal, $plain:expr, $compressed:expr) => {{
            let tag = include_str!(concat!(env!("OUT_DIR"), "/", $name, ".etag"));
            let compressed: Option<&[u8]> = $compressed;
            match compressed.filter(|_| gzip) {
                Some(body) => ($mime, tag, body, true),
                None => ($mime, tag, $plain as &[u8], false),
            }
        }};
        ($name:literal, $mime:literal) => {
            asset!($name, $mime, include_bytes!(concat!("../../src/", $name)),
                Some(include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".gz"))))
        };
    }
    Some(match path {
        "/" | "/index.html" => asset!("index.html","text/html; charset=utf-8"),
        "/locale.js" => asset!("locale.js","application/javascript; charset=utf-8"),
        "/en.js" => asset!("en.js","application/javascript; charset=utf-8"),
        "/main.js" => asset!("main.js","application/javascript; charset=utf-8"),
        "/style.css" => asset!("style.css","text/css; charset=utf-8"),
        "/logo.png" => asset!("logo.png","image/png",include_bytes!("../../src/logo.png"),None),
        "/favicon.ico" => asset!("favicon.ico","image/x-icon",include_bytes!("../icons/icon.ico"),None),
        _ => return None,
    })
}

const COOKIE_NAME: &str = "qgenie_sid";
const MAX_RPC_BODY: usize = 8 * 1024 * 1024;
const MAX_UPLOAD_BODY: usize = 512 * 1024 * 1024;
const EVENT_SUB_CAP: usize = 64;

fn def_bind_mode() -> String {
    "local".to_string()
}
fn def_port() -> u16 {
    8765
}
fn def_external_enabled() -> bool {
    true
}

/// WebUI 服务配置（原子落盘到 `data/config/webui.json`，带 `.bak` 自愈）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WebUiConfig {
    /// 是否启用 WebUI 服务
    #[serde(default)]
    pub enabled: bool,
    /// `"local"`（127.0.0.1 仅本机/SSH 转发）或 `"lan"`（0.0.0.0 局域网/服务器远程访问）
    #[serde(default = "def_bind_mode")]
    pub bind_mode: String,
    /// 监听端口（1024..=65535，默认 8765）
    #[serde(default = "def_port")]
    pub port: u16,
    /// 访问密码 / Token（启用时为空会自动生成 16 位随机令牌）
    #[serde(default)]
    pub token: String,
    /// 是否在 WebUI 同端口挂载 Streamable HTTP MCP 服务端（`/mcp`）
    #[serde(default)]
    pub mcp_enabled: bool,
    /// 是否允许 CLI/MCP 等外部 Agent 访问设备能力
    #[serde(default = "def_external_enabled")]
    pub external_enabled: bool,
    /// 是否允许外部 Agent 请求设备 Shell
    #[serde(default)]
    pub external_allow_shell: bool,
    /// 是否允许外部 Agent 安装 APK
    #[serde(default)]
    pub external_allow_install: bool,
}

impl Default for WebUiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_mode: def_bind_mode(),
            port: def_port(),
            token: String::new(),
            mcp_enabled: false,
            external_enabled: true,
            external_allow_shell: false,
            external_allow_install: false,
        }
    }
}

impl WebUiConfig {
    pub fn normalized(mut self) -> Self {
        self.bind_mode = match self.bind_mode.trim().to_ascii_lowercase().as_str() {
            "lan" | "all" | "0.0.0.0" | "remote" => "lan".to_string(),
            _ => "local".to_string(),
        };
        if self.port < 1024 {
            self.port = def_port();
        }
        self.token = self.token.trim().chars().take(128).collect();
        self
    }

    pub fn bind_ip(&self) -> &'static str {
        if self.bind_mode == "lan" {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct WebUiStatus {
    pub enabled: bool,
    pub running: bool,
    pub bind_mode: String,
    pub bind_addr: String,
    pub port: u16,
    pub token: String,
    pub urls: Vec<String>,
    pub error: String,
    pub clients: usize,
    pub mcp_enabled: bool,
    pub mcp_urls: Vec<String>,
    pub ctl_port: u16,
    pub external_enabled: bool,
    pub external_allow_shell: bool,
    pub external_allow_install: bool,
}

pub(crate) fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("QGENIE_WEBUI_FILE") {
        let pb = PathBuf::from(p);
        if !pb.as_os_str().is_empty() {
            return pb;
        }
    }
    crate::paths::config().join("webui.json")
}

fn load_config_from(path: &Path) -> WebUiConfig {
    let bak = path.with_extension("json.bak");
    for cand in [path, &bak] {
        if let Ok(txt) = fs::read_to_string(cand) {
            if let Ok(cfg) = serde_json::from_str::<WebUiConfig>(&txt) {
                return cfg.normalized();
            }
        }
    }
    WebUiConfig::default()
}

fn save_config_to(path: &Path, cfg: &WebUiConfig) -> Result<WebUiConfig, String> {
    let clean = cfg.clone().normalized();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let body = serde_json::to_string_pretty(&clean).map_err(|e| format!("序列化失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    let bak = path.with_extension("json.bak");
    fs::write(&tmp, &body).map_err(|e| format!("写临时配置失败: {e}"))?;
    if path.is_file() {
        let _ = fs::copy(path, &bak);
    }
    if fs::rename(&tmp, path).is_err() {
        fs::write(path, &body).map_err(|e| format!("保存配置失败: {e}"))?;
        let _ = fs::remove_file(&tmp);
    }
    let _ = fs::write(&bak, &body);
    Ok(clean)
}

pub fn load_config() -> WebUiConfig {
    load_config_from(&config_path())
}

pub fn save_config(cfg: &WebUiConfig) -> Result<WebUiConfig, String> {
    save_config_to(&config_path(), cfg)
}

/// 生成易读且高熵的访问令牌（不含易混淆字符 0/O/1/I/l）。
pub fn generate_token() -> String {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("OS random source unavailable");
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn generate_sid() -> String {
    format!("{}{}", generate_token(), generate_token())
}

/// 常量时间字符串比对，防侧信道计时探测令牌。
pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 探测本机主要局域网 IPv4（不发包，仅查系统路由表，耗时 <1ms）。
pub fn local_lan_ips() -> Vec<String> {
    let mut set: Vec<String> = Vec::new();
    for target in ["223.5.5.5:80", "8.8.8.8:80", "1.1.1.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    if let IpAddr::V4(v4) = addr.ip() {
                        if !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local() {
                            let s = v4.to_string();
                            if !set.contains(&s) {
                                set.push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    set
}

fn build_urls(cfg: &WebUiConfig) -> Vec<String> {
    let mut out = vec![format!("http://127.0.0.1:{}", cfg.port)];
    if cfg.bind_mode == "lan" {
        for ip in local_lan_ips() {
            out.push(format!("http://{ip}:{}", cfg.port));
        }
    }
    out
}

/* ================= 实时事件广播总线（/ws/events） ================= */

struct EventSub {
    q: Mutex<VecDeque<Vec<u8>>>,
    cv: Condvar,
    closed: AtomicBool,
}

impl EventSub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            q: Mutex::new(VecDeque::with_capacity(EVENT_SUB_CAP)),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
        })
    }

    fn push(&self, frame: Vec<u8>) -> bool {
        if self.closed.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(mut q) = self.q.lock() else { return false };
        if q.len() >= EVENT_SUB_CAP {
            q.pop_front();
        }
        q.push_back(frame);
        self.cv.notify_one();
        true
    }

    fn recv_timeout(&self, dur: Duration) -> Option<Vec<u8>> {
        let mut q = self.q.lock().ok()?;
        if let Some(m) = q.pop_front() {
            return Some(m);
        }
        if self.closed.load(Ordering::Relaxed) {
            return None;
        }
        let (mut q, _) = self.cv.wait_timeout(q, dur).ok()?;
        q.pop_front()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }
}

struct EventHub {
    subs: Mutex<Vec<(u64, Arc<EventSub>)>>,
    next_id: AtomicU64,
}

static EVENTS: OnceLock<EventHub> = OnceLock::new();

fn event_hub() -> &'static EventHub {
    EVENTS.get_or_init(|| EventHub {
        subs: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(1),
    })
}

/// 广播一条实时事件给所有已连接的 WebUI 浏览器。无订阅者时零序列化开销。
pub fn broadcast_event<S: serde::Serialize>(event: &str, payload: &S) {
    let hub = event_hub();
    {
        let Ok(g) = hub.subs.lock() else { return };
        if g.is_empty() {
            return;
        }
    }
    let msg = serde_json::json!({ "event": event, "payload": payload });
    let Ok(text) = serde_json::to_string(&msg) else {
        return;
    };
    let frame = crate::ws_stream::encode_ws_text_frame(text.as_bytes());
    if let Ok(mut g) = hub.subs.lock() {
        g.retain(|(_, sub)| sub.push(frame.clone()));
    }
}

fn event_client_count() -> usize {
    event_hub().subs.lock().map(|g| g.len()).unwrap_or(0)
}

fn close_all_event_clients() {
    if let Ok(mut g) = event_hub().subs.lock() {
        for (_, sub) in g.iter() {
            sub.close();
        }
        g.clear();
    }
}

/* ================= 运行时服务器状态与鉴权 ================= */

struct ServerRuntime {
    cfg: WebUiConfig,
    running: bool,
    error: String,
    stop_flag: Option<Arc<AtomicBool>>,
    bound_addr: Option<SocketAddr>,
    sessions: HashMap<String, Instant>,
    /// 每来源 IP 最近失败登录时间戳，防暴力穷举
    fail_logins: HashMap<String, Vec<Instant>>,
}

const SESSION_TTL: Duration = Duration::from_secs(30 * 86400);
const MAX_SESSIONS: usize = 128;
const MAX_FAILURE_SOURCES: usize = 1024;

impl ServerRuntime {
    fn prune(&mut self, now: Instant) {
        self.sessions.retain(|_, issued| now.duration_since(*issued) < SESSION_TTL);
        self.fail_logins.retain(|_, attempts| {
            attempts.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            !attempts.is_empty()
        });
    }

    fn issue(&mut self, sid: String, now: Instant) {
        if self.sessions.len() >= MAX_SESSIONS {
            if let Some(old) = self.sessions.iter().min_by_key(|(_, t)| **t).map(|(s, _)| s.clone()) {
                self.sessions.remove(&old);
            }
        }
        self.sessions.insert(sid, now);
    }

    fn valid_session(&self, sid: &str) -> bool {
        self.sessions.get(sid).is_some_and(|t| t.elapsed() < SESSION_TTL)
    }
}

impl Default for ServerRuntime {
    fn default() -> Self {
        Self {
            cfg: WebUiConfig::default(),
            running: false,
            error: String::new(),
            stop_flag: None,
            bound_addr: None,
            sessions: HashMap::new(),
            fail_logins: HashMap::new(),
        }
    }
}

static RUNTIME: OnceLock<Mutex<ServerRuntime>> = OnceLock::new();

fn rt() -> &'static Mutex<ServerRuntime> {
    RUNTIME.get_or_init(|| Mutex::new(ServerRuntime::default()))
}

fn stop_locked(g: &mut ServerRuntime) {
    if let Some(flag) = g.stop_flag.take() {
        flag.store(true, Ordering::SeqCst);
        if let Some(addr) = g.bound_addr.take() {
            // 主动向监听套接字发起一次空连接，立即唤醒阻塞中的 accept()
            let wake_ip = if addr.ip().is_unspecified() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                addr.ip()
            };
            let _ = TcpStream::connect_timeout(&SocketAddr::new(wake_ip, addr.port()), Duration::from_millis(250));
        }
    }
    g.running = false;
    g.sessions.clear();
    g.fail_logins.clear();
    close_all_event_clients();
}

pub fn status() -> WebUiStatus {
    let g = rt().lock().unwrap();
    let cfg = if g.cfg.token.is_empty() && !g.running && g.error.is_empty() && !g.cfg.enabled {
        load_config()
    } else {
        g.cfg.clone()
    };
    let bind_addr = format!("{}:{}", cfg.bind_ip(), cfg.port);
    let urls = if g.running {
        build_urls(&cfg)
    } else {
        Vec::new()
    };
    let mcp_urls = if g.running && cfg.mcp_enabled {
        urls.iter().map(|u| format!("{u}/mcp")).collect()
    } else {
        Vec::new()
    };
    WebUiStatus {
        enabled: cfg.enabled,
        running: g.running,
        bind_mode: cfg.bind_mode,
        bind_addr,
        port: cfg.port,
        #[cfg(feature="desktop")]
        token: cfg.token,
        #[cfg(not(feature="desktop"))]
        token: String::new(),
        urls,
        error: g.error.clone(),
        clients: event_client_count(),
        mcp_enabled: cfg.mcp_enabled,
        mcp_urls,
        ctl_port: local_ctl_port(),
        external_enabled: cfg.external_enabled,
        external_allow_shell: cfg.external_allow_shell,
        external_allow_install: cfg.external_allow_install,
    }
}

/// 启动或热重载 WebUI 服务（开关、端口、监听范围、令牌变更时无需重启应用）。
pub fn apply_config(app: AppHandle, mut cfg: WebUiConfig, persist: bool) -> Result<WebUiStatus, String> {
    cfg = cfg.normalized();
    if cfg.enabled && cfg.token.is_empty() {
        cfg.token = generate_token();
    }
    if persist {
        cfg = save_config(&cfg)?;
    }

    let mut g = rt().lock().unwrap();
    stop_locked(&mut g);
    g.cfg = cfg.clone();
    g.error.clear();

    if !cfg.enabled {
        drop(g);
        return Ok(status());
    }

    let bind_str = format!("{}:{}", cfg.bind_ip(), cfg.port);
    let listener = match TcpListener::bind(&bind_str) {
        Ok(l) => l,
        Err(e) => {
            g.error = format!("监听 {bind_str} 失败：{e}");
            drop(g);
            return Ok(status());
        }
    };
    let bound_addr = listener.local_addr().ok();
    let stop = Arc::new(AtomicBool::new(false));
    g.stop_flag = Some(stop.clone());
    g.bound_addr = bound_addr;
    g.running = true;

    let urls = build_urls(&cfg);
    eprintln!("[webui] listening on {} ({})", bind_str, urls.join(", "));
    drop(g);

    std::thread::spawn(move || {
        for conn in listener.incoming() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = conn else { continue };
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let app_c = app.clone();
            let stop_c = stop.clone();
            let Some(permit) = Connection::take() else {
                let mut stream = stream;
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                let _ = write_http_resp(&mut stream,"503 Service Unavailable","text/plain",&[],b"Busy",false);
                continue;
            };
            let _ = std::thread::Builder::new().spawn(move || {
                let _permit = permit;
                handle_http_conn(app_c, stream, stop_c);
            });
        }
        eprintln!("[webui] listener stopped");
    });

    Ok(status())
}

/// 停止 WebUI 服务与本地 `qgenie ctl` 热通道（退出应用时清理）。
pub fn stop_server() {
    if let Ok(mut g) = rt().lock() {
        stop_locked(&mut g);
    }
    stop_local_ctl_server();
}

/* ================= 本地回环热通道（供 `qgenie ctl` 零配置直连） ================= */

#[derive(Default)]
struct LocalCtlRuntime {
    port: u16,
    token: String,
    stop: Option<Arc<AtomicBool>>,
}

static LOCAL_CTL: OnceLock<Mutex<LocalCtlRuntime>> = OnceLock::new();

fn local_ctl_rt() -> &'static Mutex<LocalCtlRuntime> {
    LOCAL_CTL.get_or_init(|| Mutex::new(LocalCtlRuntime::default()))
}

pub fn local_ctl_port() -> u16 {
    local_ctl_rt().lock().map(|g| g.port).unwrap_or(0)
}

/// 启动仅监听 `127.0.0.1` 随机空闲端口的本地热通道，供 `Qgenie.exe ctl ...` 免配置直连。
/// 不对外暴露，每次启动生成独立随机令牌并落盘到 `data/config/ctl.json`。
pub fn start_local_ctl_server(app: AppHandle) {
    let mut g = local_ctl_rt().lock().unwrap();
    if g.port > 0 && g.stop.is_some() {
        return;
    }
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[ctl] failed to bind local loopback: {e}");
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(_) => return,
    };
    let token = format!("{}{}", generate_token(), &generate_token()[..8]);
    let stop = Arc::new(AtomicBool::new(false));
    g.port = port;
    g.token = token.clone();
    g.stop = Some(stop.clone());
    drop(g);

    if let Err(e) = crate::ctl::write_ctl_endpoint(port, &token) {
        eprintln!("[ctl] write ctl.json failed: {e}");
    }
    eprintln!("[ctl] hot-channel listening on 127.0.0.1:{port}");

    std::thread::spawn(move || {
        for conn in listener.incoming() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = conn else { continue };
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let app_c = app.clone();
            let tok_c = token.clone();
            std::thread::spawn(move || handle_local_ctl_conn(app_c, stream, &tok_c));
        }
    });
}

fn stop_local_ctl_server() {
    if let Ok(mut g) = local_ctl_rt().lock() {
        if let Some(flag) = g.stop.take() {
            flag.store(true, Ordering::SeqCst);
            if g.port > 0 {
                let _ = TcpStream::connect_timeout(
                    &SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), g.port),
                    Duration::from_millis(200),
                );
            }
        }
        g.port = 0;
        g.token.clear();
    }
    crate::ctl::remove_ctl_endpoint_if_mine();
}

fn handle_local_ctl_conn(app: AppHandle, stream: TcpStream, expected_token: &str) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(mut writer) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    let Some(req) = read_http_head(&mut reader) else { return };
    let cache_no = vec![("Cache-Control", "no-store".to_string())];

    let authed = req
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
        .map(|t| ct_eq(t.trim(), expected_token))
        .unwrap_or(false);
    if !authed {
        let _ = write_json(
            &mut writer,
            "401 Unauthorized",
            &serde_json::json!({"ok": false, "error": "热通道令牌无效"}),
            &cache_no,
            false,
        );
        return;
    }

    if req.content_length > MAX_RPC_BODY {
        let _ = write_json(
            &mut writer,
            "413 Payload Too Large",
            &serde_json::json!({"ok": false, "error": "请求体过大"}),
            &cache_no,
            false,
        );
        return;
    }
    let mut body = vec![0u8; req.content_length];
    if req.content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }

    if req.method == "GET" && req.path == "/api/ctl/ping" {
        let _ = write_json(
            &mut writer,
            "200 OK",
            &serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
            &cache_no,
            false,
        );
        return;
    }

    if req.method == "POST" && (req.path.starts_with("/api/ctl/") || req.path.starts_with("/api/invoke/")) {
        let cmd = req.path.rsplit('/').next().unwrap_or("");
        let args: serde_json::Value = if body.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}))
        };
        let payload = match crate::external::dispatch(&app, "CLI", "local", cmd, args) {
            Ok(data) => serde_json::json!({ "ok": true, "data": data }),
            Err(err) => serde_json::json!({ "ok": false, "error": err }),
        };
        let _ = write_json(&mut writer, "200 OK", &payload, &cache_no, false);
        return;
    }

    let _ = write_http_resp(&mut writer, "404 Not Found", "text/plain", &cache_no, b"Not Found", false);
}

/// 启动期自动按落盘配置和命令行覆盖参数拉起 WebUI。
pub fn init_on_startup(app: AppHandle, force_web: bool, force_lan: bool, port_override: Option<u16>) {
    let mut cfg = load_config();
    let mut persist = false;
    if force_web {
        cfg.enabled = true;
    }
    if force_lan {
        cfg.bind_mode = "lan".to_string();
    }
    if let Some(p) = port_override {
        if p >= 1024 {
            cfg.port = p;
        }
    }
    if cfg.enabled && cfg.token.is_empty() {
        cfg.token = generate_token();
        persist = true;
    }
    let _ = apply_config(app, cfg, persist);
}

/* ================= HTTP/1.1 解析与路由 ================= */

struct HttpReq {
    method: String,
    target: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    content_length: usize,
}

fn parse_query_map(target: &str) -> (String, HashMap<String, String>) {
    let mut map = HashMap::new();
    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => return (target.to_string(), map),
    };
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(
                crate::ws_stream::pct_decode(k),
                crate::ws_stream::pct_decode(v),
            );
        }
    }
    (path, map)
}

fn read_http_head<R: BufRead>(reader: &mut R) -> Option<HttpReq> {
    let mut req_line = String::new();
    let n = reader.read_line(&mut req_line).ok()?;
    if n == 0 {
        return None;
    }
    let mut parts = req_line.trim().split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let target = parts.next()?.to_string();
    let mut headers = HashMap::new();
    let mut header_bytes = req_line.len();
    loop {
        let mut line = String::new();
        let m = reader.read_line(&mut line).ok()?;
        if m == 0 {
            break;
        }
        header_bytes += m;
        if header_bytes > 32 * 1024 {
            return None;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let (path, query) = parse_query_map(&target);
    Some(HttpReq {
        method,
        target,
        path,
        query,
        headers,
        content_length,
    })
}

fn extract_cookie(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn is_authenticated(req: &HttpReq) -> bool {
    let g = rt().lock().unwrap();
    // 未设置密码时放行（正常启用会自动生成随机令牌，这里仅兜底）
    if g.cfg.token.is_empty() {
        return true;
    }
    if let Some(sid) = extract_cookie(&req.headers, COOKIE_NAME) {
        if g.valid_session(&sid) {
            return true;
        }
    }
    if let Some(auth) = req.headers.get("authorization") {
        if let Some(tok) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
            let t = tok.trim();
            if ct_eq(t, &g.cfg.token) || g.valid_session(t) {
                return true;
            }
        }
    }
    if let Some(qtok) = req.query.get("token").or_else(|| req.query.get("sid")) {
        let t = qtok.trim();
        if ct_eq(t, &g.cfg.token) || g.valid_session(t) {
            return true;
        }
    }
    false
}

fn write_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Connection: {conn}\r\n\
         X-Content-Type-Options: nosniff\r\n"
    );
    if !status.starts_with("304 ") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_json(
    stream: &mut TcpStream,
    status: &str,
    val: &serde_json::Value,
    extra_headers: &[(&str, String)],
    keep_alive: bool,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    write_http_resp(
        stream,
        status,
        "application/json; charset=utf-8",
        extra_headers,
        &body,
        keep_alive,
    )
}

// A sandboxed iframe has an opaque origin. Strict session cookies may not
// accompany its subresources. Embed only local raster images after login.
fn embed_images(page: &[u8], mut load: impl FnMut(&str) -> Option<(String, Vec<u8>)>) -> Vec<u8> {
    use base64::Engine;
    let mut rest = page;
    let mut out = Vec::new();
    let mut budget = 4 * 1024 * 1024;
    let mut count = 0;
    while let Some(i) = rest.windows(5).position(|p| p.eq_ignore_ascii_case(b"<img ")) {
        out.extend_from_slice(&rest[..i+5]);
        rest = &rest[i+5..];
        let Some(end) = rest.iter().position(|&c| c == b'>') else { break };
        let tag = &rest[..end];
        rest = &rest[end..];
        let Some(start) = tag.windows(4).enumerate().find_map(|(i,p)| {
            (p.eq_ignore_ascii_case(b"src=") && (i==0 || tag[i-1].is_ascii_whitespace())).then_some(i+4)
        }) else { out.extend_from_slice(tag); continue };
        let replacement = (|| {
            let quote = *tag.get(start)?;
            if !matches!(quote, b'"'|b'\'') { return None; }
            let value = &tag[start+1..];
            let len = value.iter().position(|&c| c==quote)?;
            let path = std::str::from_utf8(&value[..len]).ok()?;
            let path = path.strip_prefix("./").unwrap_or(path);
            if path.starts_with('/') || path.contains("..") || path.contains([':', '\\', '%', '?', '#'])
                || !matches!(path.rsplit('.').next()?, "png"|"jpg"|"jpeg"|"webp"|"gif") { return None; }
            count += 1;
            let (mime, data) = load(path)?;
            if !mime.starts_with("image/") || data.len() > budget { return None; }
            budget -= data.len();
            Some((len,format!("data:{mime};base64,{}",base64::engine::general_purpose::STANDARD.encode(data))))
        })();
        if let Some((len, uri)) = replacement {
            out.extend_from_slice(&tag[..start+1]);
            out.extend_from_slice(uri.as_bytes());
            out.extend_from_slice(&tag[start+1+len..]);
        } else { out.extend_from_slice(tag); }
        if count >= 32 || budget == 0 { break; }
    }
    out.extend_from_slice(rest);
    out
}

#[test]
fn sandbox_embeds_only_local_images() {
    let html = br#"<img src="assets/a.png"><img src='../bad.png'><img src="https://a/x.png"><img data-src='a.png'>"#;
    let bytes = embed_images(html, |p| {
        assert_eq!(p,"assets/a.png");
        Some(("image/png".into(),vec![1,2,3]))
    });
    assert_eq!(String::from_utf8(bytes).unwrap(),String::from_utf8_lossy(html).replace("assets/a.png","data:image/png;base64,AQID"));
}

static CONNECTIONS: AtomicU64 = AtomicU64::new(0);
struct Connection;
impl Connection {
    fn take() -> Option<Self> {
        let permit = Self;
        if CONNECTIONS.fetch_add(1, Ordering::Relaxed) < 64 {
            Some(permit)
        } else {
            None // Drop rolls back the count.
        }
    }
}
impl Drop for Connection {
    fn drop(&mut self) { CONNECTIONS.fetch_sub(1,Ordering::Relaxed); }
}

#[test]
fn web_limits_and_asset_negotiation() {
    let permits: Vec<_> = (0..64).map(|_| Connection::take().unwrap()).collect();
    assert!(Connection::take().is_none());
    drop(permits);
    assert!(Connection::take().is_some());
    let mut rt = ServerRuntime::default();
    let now = Instant::now();
    for n in 0..=MAX_SESSIONS { rt.issue(n.to_string(), now+Duration::from_secs(n as u64)); }
    assert_eq!(rt.sessions.len(), MAX_SESSIONS);
    assert!(!rt.sessions.contains_key("0"));
    rt.fail_logins.insert("local".into(),vec![now]);
    rt.prune(now + SESSION_TTL + Duration::from_secs(129));
    assert!(rt.sessions.is_empty() && rt.fail_logins.is_empty());
    assert!(!accepts_gzip("gzip;q=0, br"));
    assert!(accepts_gzip("br, gzip;q=0.5"));
    for path in ["/", "/style.css", "/main.js"] {
        let (_,tag,raw,_) = static_asset(path,false).unwrap();
        let (_,t,gz,encoded) = static_asset(path,true).unwrap();
        assert!(encoded && t==tag && gz.len()<raw.len());
    }
    assert_eq!(static_asset("/logo.png",true).unwrap().0,"image/png");
}

fn handle_http_conn(app: AppHandle, stream: TcpStream, stop: Arc<AtomicBool>) {
    let peer_ip = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(req) = read_http_head(&mut reader) else {
            break;
        };

        let want_upgrade = req
            .headers
            .get("upgrade")
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);

        if want_upgrade && (req.path == "/ws/stream" || req.path == "/ws/events") {
            if !is_authenticated(&req) {
                let _ = write_http_resp(&mut writer, "401 Unauthorized", "text/plain", &[], b"Unauthorized", false);
                return;
            }
            let sec_key = req.headers.get("sec-websocket-key").cloned().unwrap_or_default();
            if sec_key.is_empty() {
                let _ = write_http_resp(&mut writer, "400 Bad Request", "text/plain", &[], b"Missing key", false);
                return;
            }
            let accept = crate::ws_stream::ws_accept_key(&sec_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if writer.write_all(resp.as_bytes()).is_err() {
                return;
            }
            let raw_stream = reader.into_inner();
            let mut checked = Instant::now();
            let active = || {
                if stop.load(Ordering::Relaxed) { return false; }
                if checked.elapsed() < Duration::from_secs(15) { return true; }
                checked = Instant::now();
                is_authenticated(&req)
            };
            if req.path == "/ws/stream" {
                let serial = req.query.get("serial").cloned().unwrap_or_default();
                if !serial.is_empty() {
                    crate::ws_stream::serve_upgraded_stream(raw_stream, serial, active);
                }
            } else {
                serve_event_ws(raw_stream, active);
            }
            return;
        }

        let keep_alive = !req
            .headers
            .get("connection")
            .map(|v| v.to_ascii_lowercase().contains("close"))
            .unwrap_or(false);

        // 文件上传路径流式落盘（避免大 APK 整包先读进内存再二次拷贝）
        if req.method == "POST" && req.path == "/api/upload" {
            if !is_authenticated(&req) {
                let _ = write_json(
                    &mut writer,
                    "401 Unauthorized",
                    &serde_json::json!({"ok": false, "error": "未登录或访问令牌已失效"}),
                    &[],
                    false,
                );
                return;
            }
            if req.content_length == 0 || req.content_length > MAX_UPLOAD_BODY {
                let _ = write_json(
                    &mut writer,
                    "400 Bad Request",
                    &serde_json::json!({"ok": false, "error": "上传文件为空或超过 512 MB 上限"}),
                    &[],
                    false,
                );
                return;
            }
            match handle_upload(&mut reader, &req) {
                Ok(val) => {
                    let _ = write_json(&mut writer, "200 OK", &val, &[], keep_alive);
                }
                Err(e) => {
                    let _ = write_json(
                        &mut writer,
                        "400 Bad Request",
                        &serde_json::json!({"ok": false, "error": e}),
                        &[],
                        false,
                    );
                    return;
                }
            }
            if !keep_alive {
                break;
            }
            continue;
        }

        // 普通请求读取 Body
        if req.content_length > MAX_RPC_BODY {
            let _ = write_json(
                &mut writer,
                "413 Payload Too Large",
                &serde_json::json!({"ok": false, "error": "请求体超过上限"}),
                &[],
                false,
            );
            break;
        }
        let mut body = vec![0u8; req.content_length];
        if req.content_length > 0 && reader.read_exact(&mut body).is_err() {
            break;
        }

        let cont = dispatch_http_req(&app, &peer_ip, &req, &body, &mut writer, keep_alive);
        if !cont || !keep_alive {
            break;
        }
    }
}

fn sanitize_upload_name(raw: &str) -> String {
    // 浏览器所在平台与服务端不一定相同。
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' || c == '*' || c == '?' || c == '"' || c == '<' || c == '>' || c == '|' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "upload.bin".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

fn handle_upload<R: Read>(reader: &mut R, req: &HttpReq) -> Result<serde_json::Value, String> {
    let target = req.query.get("target").map(|s| s.as_str()).unwrap_or("attach");
    let raw_name = req.query.get("name").map(|s| s.as_str()).unwrap_or("upload.bin");
    let safe_name = sanitize_upload_name(raw_name);

    let dest = if target == "preinstall" {
        if !safe_name.to_ascii_lowercase().ends_with(".apk") {
            return Err("预装目录仅支持上传 .apk 文件".into());
        }
        if crate::preinstall::is_builtin(&safe_name) {
            return Err("不可覆盖内置的 helper.apk".into());
        }
        let dir = crate::preinstall::ensure_ready()?;
        dir.join(&safe_name)
    } else {
        let dir = crate::paths::cache().join("web-uploads");
        fs::create_dir_all(&dir).map_err(|e| format!("创建上传目录失败: {e}"))?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        dir.join(format!("{stamp}_{safe_name}"))
    };

    let mut f = fs::File::create(&dest).map_err(|e| format!("创建目标文件失败: {e}"))?;
    let mut left = req.content_length;
    let mut buf = [0u8; 64 * 1024];
    while left > 0 {
        let want = left.min(buf.len());
        let n = reader
            .read(&mut buf[..want])
            .map_err(|e| format!("读取上传数据失败: {e}"))?;
        if n == 0 {
            let _ = fs::remove_file(&dest);
            return Err("上传连接提前中断".into());
        }
        f.write_all(&buf[..n])
            .map_err(|e| format!("写入上传文件失败: {e}"))?;
        left -= n;
    }
    let _ = f.flush();

    Ok(serde_json::json!({
        "ok": true,
        "path": dest.to_string_lossy().to_string(),
        "name": safe_name,
        "size": req.content_length,
    }))
}

fn dispatch_http_req(
    app: &AppHandle,
    peer_ip: &str,
    req: &HttpReq,
    body: &[u8],
    writer: &mut TcpStream,
    keep_alive: bool,
) -> bool {
    let cache_no = vec![("Cache-Control", "no-store".to_string())];

    // 1) 静态页面（无需鉴权；页面内会先检 /api/auth/status 再放行交互）
    if req.method == "GET" {
        let gzip = req.headers.get("accept-encoding").is_some_and(|s| accepts_gzip(s));
        if let Some((mime, tag, data, encoded)) = static_asset(&req.path, gzip) {
            let mut headers = vec![("Cache-Control","no-cache".into()), ("ETag",tag.into()), ("Vary","Accept-Encoding".into())];
            if encoded { headers.push(("Content-Encoding","gzip".into())); }
            let cached = req.headers.get("if-none-match")
                .is_some_and(|s| s.split(',').any(|v| v.trim() == tag || v.trim() == "*"));
            return if cached {
                write_http_resp(writer,"304 Not Modified",mime,&headers,&[],keep_alive)
            } else {
                write_http_resp(writer,"200 OK",mime,&headers,data,keep_alive)
            }.is_ok();
        }
        match req.path.as_str() {
            "/api/auth/status" => {
                let authed = is_authenticated(req);
                let g = rt().lock().unwrap();
                let need_auth = !g.cfg.token.is_empty();
                let ws_token = if authed {
                    extract_cookie(&req.headers, COOKIE_NAME).unwrap_or_default()
                } else {
                    String::new()
                };
                drop(g);
                return write_json(
                    writer,
                    "200 OK",
                    &serde_json::json!({
                        "authenticated": authed,
                        "needAuth": need_auth,
                        "wsToken": ws_token,
                        "version": env!("CARGO_PKG_VERSION"),
                    }),
                    &cache_no,
                    keep_alive,
                )
                .is_ok();
            }
            _ => {}
        }
    }

    // 2) 登录 / 登出
    if req.method == "POST" && req.path == "/api/auth/login" {
        let parsed: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let supplied = parsed
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        let mut g = rt().lock().unwrap();
        let expected_tok = g.cfg.token.clone();
        let now = Instant::now();
        g.prune(now);
        if g.fail_logins.get(peer_ip).is_some_and(|a| a.len() >= 10)
            || (g.fail_logins.len() >= MAX_FAILURE_SOURCES && !g.fail_logins.contains_key(peer_ip))
        {
            drop(g);
            return write_json(
                writer,
                "429 Too Many Requests",
                &serde_json::json!({"ok": false, "error": "尝试过于频繁，请 1 分钟后再试"}),
                &cache_no,
                keep_alive,
            )
            .is_ok();
        }
        let ok = expected_tok.is_empty() || ct_eq(supplied, &expected_tok);
        if !ok {
            g.fail_logins.entry(peer_ip.to_string()).or_default().push(now);
            drop(g);
            return write_json(
                writer,
                "401 Unauthorized",
                &serde_json::json!({"ok": false, "error": "访问密码 / 令牌不正确"}),
                &cache_no,
                keep_alive,
            )
            .is_ok();
        }
        g.fail_logins.remove(peer_ip);
        let sid = generate_sid();
        g.issue(sid.clone(), now);
        drop(g);

        let cookie = format!("{COOKIE_NAME}={sid}; Path=/; HttpOnly; SameSite=Strict; Max-Age=2592000");
        let extra = vec![
            ("Set-Cookie", cookie),
            ("Cache-Control", "no-store".to_string()),
        ];
        return write_json(
            writer,
            "200 OK",
            &serde_json::json!({"ok": true, "wsToken": sid}),
            &extra,
            keep_alive,
        )
        .is_ok();
    }

    if req.method == "POST" && req.path == "/api/auth/logout" {
        if let Some(sid) = extract_cookie(&req.headers, COOKIE_NAME) {
            if let Ok(mut g) = rt().lock() {
                g.sessions.remove(&sid);
            }
        }
        let clear = format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
        return write_json(
            writer,
            "200 OK",
            &serde_json::json!({"ok": true}),
            &[("Set-Cookie", clear), ("Cache-Control", "no-store".to_string())],
            keep_alive,
        )
        .is_ok();
    }

    // 2.5) MCP Streamable HTTP CORS 预检
    if req.method == "OPTIONS" && req.path == "/mcp" {
        let cors = vec![
            ("Access-Control-Allow-Origin", "*".to_string()),
            ("Access-Control-Allow-Methods", "POST, GET, DELETE, OPTIONS".to_string()),
            ("Access-Control-Allow-Headers", "Authorization, Content-Type, Accept, Mcp-Session-Id".to_string()),
            ("Cache-Control", "no-store".to_string()),
        ];
        return write_http_resp(writer, "204 No Content", "text/plain", &cors, b"", keep_alive).is_ok();
    }

    // 3) 鉴权门禁：以下路由全部需要有效会话或令牌
    if !is_authenticated(req) {
        return write_json(
            writer,
            "401 Unauthorized",
            &serde_json::json!({"ok": false, "error": "未登录或访问令牌已失效"}),
            &cache_no,
            keep_alive,
        )
        .is_ok();
    }

    // 4) 插件静态资源：GET /plugins/<id>/<rel>
    if req.method == "GET" && req.path.starts_with("/plugins/") {
        let rel = &req.path["/plugins".len()..];
        match crate::plugin::serve(rel) {
            Ok((mime, data)) => {
                let data = if mime.starts_with("text/html") {
                    let base = rel.rsplit_once('/').map(|p| p.0).unwrap_or(rel);
                    embed_images(&data, |path| crate::plugin::serve(&format!("{base}/{path}")).ok())
                } else { data };
                let extra = vec![
                    ("Content-Security-Policy", crate::PLUGIN_CSP.to_string()),
                    ("Cache-Control", "no-store".to_string()),
                ];
                return write_http_resp(writer, "200 OK", &mime, &extra, &data, keep_alive).is_ok();
            }
            Err(e) => {
                return write_http_resp(
                    writer,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    &cache_no,
                    e.as_bytes(),
                    keep_alive,
                )
                .is_ok();
            }
        }
    }

    #[cfg(not(feature="desktop"))]
    if req.path.starts_with("/api/ctl/") || req.path.starts_with("/api/invoke/ctl_") || req.path == "/mcp" {
        return write_json(writer,"403 Forbidden",&serde_json::json!({"ok":false,"error":"独立服务只提供 WebUI"}),&cache_no,keep_alive).is_ok();
    }

    #[cfg(all(feature="server",not(feature="desktop"),target_os="linux",target_arch="x86_64"))]
    if let Some(cmd) = req.path.strip_prefix("/api/invoke/") {
        if crate::workshop::web::handles(cmd) {
            // Custom header prevents opaque plugin frames and cross-site form submissions.
            let sid = extract_cookie(&req.headers, COOKIE_NAME).unwrap_or_default();
            if req.method != "POST" || !rt().lock().unwrap().valid_session(&sid)
                || req.headers.get("x-qgenie-workshop").map(String::as_str) != Some("1")
                || req.headers.get("sec-fetch-site").is_some_and(|s| s != "same-origin")
                || !crate::providers::server_builds() || !crate::plugin::workshop_enabled() {
                return write_json(writer,"403 Forbidden",&serde_json::json!({"ok":false,"error":"工坊未开放或会话失效"}),&cache_no,keep_alive).is_ok();
            }
            let result = crate::workshop::web::dispatch(app,cmd,body,&sid);
            let payload = match result {
                Ok(crate::workshop::web::Reply::File(name,mut file)) => {
                    let Ok(meta) = file.metadata() else { return false };
                    let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{name}\"\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",meta.len());
                    if writer.write_all(header.as_bytes()).is_ok() {
                        let _ = std::io::copy(&mut file,writer);
                    }
                    return false;
                }
                Ok(crate::workshop::web::Reply::Data(data)) => serde_json::json!({"ok":true,"data":data}),
                Err(error) => serde_json::json!({"ok":false,"error":error}),
            };
            return write_json(writer,"200 OK",&payload,&cache_no,keep_alive).is_ok();
        }
    }

    // 5) 统一 RPC 桥接：POST /api/invoke/<cmd>
    if req.method == "POST" && (req.path.starts_with("/api/invoke/") || req.path.starts_with("/api/ctl/")) {
        let cmd = req.path.rsplit('/').next().unwrap_or("");
        let args: serde_json::Value = if body.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_slice(body).unwrap_or_else(|_| serde_json::json!({}))
        };
        if cmd.starts_with("software_") && (req.headers.get("x-qgenie-update").map(String::as_str)!=Some("1")
            || req.headers.get("sec-fetch-site").is_some_and(|s|s!="same-origin")) {
            return write_json(writer,"403 Forbidden",&serde_json::json!({"ok":false,"error":"请从关于页面操作"}),&cache_no,keep_alive).is_ok();
        }
        if cmd.starts_with("plugin_market") && (req.headers.get("x-qgenie-market").map(String::as_str)!=Some("1")
            || req.headers.get("sec-fetch-site").is_some_and(|s|s!="same-origin")) {
            return write_json(writer,"403 Forbidden",&serde_json::json!({"ok":false,"error":"请从市场页面操作"}),&cache_no,keep_alive).is_ok();
        }
        let result = if req.path.starts_with("/api/ctl/") || matches!(cmd,"ctl_tap"|"ctl_swipe"|"ctl_type"|"ctl_open"|"ctl_shot"|"ctl_install"|"ctl_shell") {
            crate::external::dispatch(app, "CLI", peer_ip, cmd, args)
        } else {
            crate::dispatch_web_rpc(app, cmd, args)
        };
        let payload = match result {
            Ok(data) => serde_json::json!({ "ok": true, "data": data }),
            Err(err) => serde_json::json!({ "ok": false, "error": err }),
        };
        return write_json(writer, "200 OK", &payload, &cache_no, keep_alive).is_ok();
    }

    // 6) Streamable HTTP MCP 服务端：POST / GET / DELETE /mcp
    if req.path == "/mcp" {
        let mcp_on = rt().lock().map(|g| g.cfg.mcp_enabled).unwrap_or(false);
        let mcp_headers = vec![
            ("Access-Control-Allow-Origin", "*".to_string()),
            ("Cache-Control", "no-store".to_string()),
        ];
        if !mcp_on {
            return write_json(
                writer,
                "404 Not Found",
                &serde_json::json!({
                    "error": "Qgenie MCP 服务未开启，请在「设置 → 网络与远程 → WebUI 远程访问」中启用 /mcp 端点"
                }),
                &mcp_headers,
                keep_alive,
            )
            .is_ok();
        }
        if req.method == "POST" {
            return match crate::mcp_server::handle_http_post(app, peer_ip, body) {
                Some((status, val)) => write_json(writer, status, &val, &mcp_headers, keep_alive).is_ok(),
                None => write_http_resp(writer, "202 Accepted", "application/json", &mcp_headers, b"", keep_alive).is_ok(),
            };
        }
        if req.method == "DELETE" {
            return write_http_resp(writer, "200 OK", "application/json", &mcp_headers, b"{\"ok\":true}", keep_alive).is_ok();
        }
        if req.method == "GET" {
            return write_json(
                writer,
                "200 OK",
                &serde_json::json!({
                    "name": "qgenie-android",
                    "protocolVersion": crate::mcp_server::MCP_PROTOCOL_VERSION,
                    "transport": "streamable-http",
                    "hint": "Send JSON-RPC 2.0 POST requests to /mcp"
                }),
                &mcp_headers,
                keep_alive,
            )
            .is_ok();
        }
    }

    write_http_resp(
        writer,
        "404 Not Found",
        "text/plain; charset=utf-8",
        &cache_no,
        b"Not Found",
        keep_alive,
    )
    .is_ok()
}

fn serve_event_ws(mut stream: TcpStream, mut active: impl FnMut() -> bool) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let hub = event_hub();
    let id = hub.next_id.fetch_add(1, Ordering::Relaxed);
    let sub = EventSub::new();
    if let Ok(mut g) = hub.subs.lock() {
        g.push((id, sub.clone()));
    }

    // 读端消费 Close/Pong
    if let Ok(mut reader) = stream.try_clone() {
        let sub_r = sub.clone();
        let _ = reader.set_read_timeout(None);
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        sub_r.close();
                        break;
                    }
                    Ok(n) => {
                        if n > 0 && (buf[0] & 0x0f) == 0x08 {
                            sub_r.close();
                            let _ = reader.shutdown(std::net::Shutdown::Both);
                            break;
                        }
                    }
                }
            }
        });
    }

    loop {
        if !active() || sub.closed.load(Ordering::Relaxed) {
            break;
        }
        match sub.recv_timeout(Duration::from_secs(15)) {
            Some(frame) => {
                if stream.write_all(&frame).is_err() {
                    break;
                }
            }
            None => {
                if !active() || sub.closed.load(Ordering::Relaxed) {
                    break;
                }
                if stream.write_all(&[0x89, 0x00]).is_err() {
                    break;
                }
            }
        }
    }

    let _ = stream.shutdown(std::net::Shutdown::Both);
    if let Ok(mut g) = hub.subs.lock() {
        g.retain(|(sid, _)| *sid != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_file(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("qgenie-webui-{tag}-{}-{n}", std::process::id()))
            .join("webui.json")
    }

    #[test]
    fn webui配置持久化归一化与损坏自愈() {
        let p = tmp_file("cfg");
        let raw = WebUiConfig {
            enabled: true,
            bind_mode: "0.0.0.0".into(),
            port: 9001,
            token: "  secret123  ".into(),
            mcp_enabled: true,
            external_enabled: true,
            external_allow_shell: false,
            external_allow_install: false,
        };
        let saved = save_config_to(&p, &raw).unwrap();
        assert_eq!(saved.bind_mode, "lan");
        assert_eq!(saved.port, 9001);
        assert_eq!(saved.token, "secret123");
        assert!(saved.mcp_enabled);
        assert_eq!(load_config_from(&p), saved);

        // 非法低端口与未知模式回退安全默认值
        let bad = WebUiConfig {
            enabled: true,
            bind_mode: "weird".into(),
            port: 80,
            token: "abc".into(),
            mcp_enabled: false,
            external_enabled: true,
            external_allow_shell: false,
            external_allow_install: false,
        };
        let saved_bad = save_config_to(&p, &bad).unwrap();
        assert_eq!(saved_bad.bind_mode, "local");
        assert_eq!(saved_bad.port, 8765);

        // 主文件损坏时自动从 .bak 恢复
        fs::write(&p, "{corrupt").unwrap();
        assert_eq!(load_config_from(&p), saved_bad);

        if let Some(dir) = p.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn 令牌生成常量时间比对与上传文件名防穿越() {
        let t1 = generate_token();
        let t2 = generate_token();
        assert_eq!(t1.len(), 16);
        assert_eq!(t2.len(), 16);
        assert_ne!(t1, t2);
        assert!(ct_eq(&t1, &t1));
        assert!(!ct_eq(&t1, &t2));
        assert!(!ct_eq("abc", "abcd"));

        assert_eq!(sanitize_upload_name("../../evil.apk"), "evil.apk");
        assert_eq!(sanitize_upload_name("C:\\dir\\demo:1.apk"), "demo_1.apk");
        assert_eq!(sanitize_upload_name("..."), "upload.bin");
        assert_eq!(sanitize_upload_name(r"..\dir/子目录\记录.apk"), "记录.apk");
        assert_eq!(sanitize_upload_name(r"dir\ .. "), "upload.bin");
        assert_eq!(sanitize_upload_name("dir/"), "upload.bin");
    }

    #[test]
    fn cookie与查询串解析及ws文本帧编码正确() {
        let mut h = HashMap::new();
        h.insert("cookie".to_string(), "foo=1; qgenie_sid=abc999; bar=2".to_string());
        assert_eq!(extract_cookie(&h, COOKIE_NAME).as_deref(), Some("abc999"));

        let (path, q) = parse_query_map("/api/upload?target=preinstall&name=my%20app.apk");
        assert_eq!(path, "/api/upload");
        assert_eq!(q.get("target").map(String::as_str), Some("preinstall"));
        assert_eq!(q.get("name").map(String::as_str), Some("my app.apk"));

        let frame = crate::ws_stream::encode_ws_text_frame(b"hello");
        assert_eq!(frame[0], 0x81);
        assert_eq!(frame[1], 5);
        assert_eq!(&frame[2..], b"hello");
    }
}
