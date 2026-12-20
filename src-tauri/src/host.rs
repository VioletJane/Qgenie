//! 宿主侧能力：下载、解压、受限执行。
//!
//! 为什么单独一个模块：这些操作**不碰设备**，和 `Device` 那一套（adb/截屏/注入）
//! 是两套世界。混在一起会让「工具」这个概念的边界糊掉。
//!
//! 三条设计底线：
//!   1. **只能写工作区**。所有路径都过 `resolve_in_work()`，`..` 和绝对路径一律拒绝。
//!   2. **不引新依赖**。HTTP 用系统 curl 和随包 Node.js，
//!      解压用系统自带 tar.exe（Win10+ 的 bsdtar，zip 和 tar.gz 都吃）。
//!   3. **执行要能被掐断**。超时或用户点停止时用 taskkill /T 收掉整棵进程树，
//!      否则 `npm` 这种会 fork 一堆子进程留在后台。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 单次下载上限：防止模型去拉一个几 G 的东西把盘塞满
const MAX_FETCH_BYTES: u64 = 512 * 1024 * 1024;
/// 每条管道最多缓存 4 MiB，其内由统一工具层决定是否落盘。
const MAX_OUTPUT: usize = 4 * 1024 * 1024;

/// 允许执行的程序（不含扩展名，统一小写比对）。
///
/// 刻意很短：先用起来，缺什么按真实需求加。
/// 不放进来的：`powershell`（-enc 是经典绕过手法）、`cmd`（能套任意命令）、
/// `wmic`/`reg`/`sc`（改系统）、以及一切删除类。
const ALLOWED_PROGRAMS: [&str; 12] = [
    "android", "code", "git", "npm", "npx", "node", "python", "python3", "py", "pip", "pip3", "tar",
];

/// 工作区：`data/agent/work`
pub fn work_dir() -> Result<PathBuf, String> {
    let dir = crate::paths::agent().join("work");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建工作区失败: {e}"))?;
    Ok(dir)
}

/// 供其他模块（比如"把 apk 装进设备"）取工作区里的真实路径。
pub fn path_in_work(rel: &str) -> Result<PathBuf, String> {
    resolve_in_work(rel)
}

/// 把模型给的相对路径解析到工作区内。`..`、绝对路径、空名字全部拒绝。
fn resolve_in_work(rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Err("路径不能为空".into());
    }
    if rel.contains("..") {
        return Err("路径里不能有 ..".into());
    }
    let p = Path::new(rel);
    /* 三个都要挡：
       - "/x" 在 Windows 上 `is_absolute()` 竟然是 false（它是「根相对」，不是「绝对」），
         不显式判开头斜杠就会落到当前盘根目录
       - "C:foo" 带盘符但不是绝对路径
       - 普通绝对路径 */
    if p.is_absolute() || rel.contains(':') || rel.chars().next().map(std::path::is_separator).unwrap_or(false) {
        return Err("只接受工作区内的相对路径".into());
    }
    files::checked(&work_dir()?,rel)
}

/// 从 URL 猜一个安全文件名（去掉查询串、路径分隔符）。
fn name_from_url(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    // 以 / 结尾说明没给文件名（比如站点首页），退回默认名
    if no_query.ends_with('/') {
        return "download.bin".into();
    }
    let last = no_query.rsplit('/').next().unwrap_or("download.bin");
    sanitize_name(last)
}

/// 文件名消毒：只保留最后一段，去掉非法字符。
fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        "download.bin".into()
    } else {
        trimmed
    }
}

pub fn human_size(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1024.0 / 1024.0)
    } else if n >= 1024 {
        format!("{:.0} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// 浏览器 UA：很多 CDN / 应用分发站会 403 掉 curl 的默认 UA。
pub(crate) const UA_BROWSER: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

/// curl 自己的 UA：很多**镜像站**反过来拦浏览器 UA（防热链）。
/// 实测清华 F-Droid 镜像：浏览器 UA 403，curl UA 200，同一个 URL。
const UA_CURL: &str = "curl/8.4.0";

/// 解析 Windows「Internet 选项」里的代理字符串。
///
/// 两种常见形态：
/// ```
///   127.0.0.1:7897                                  ← 单一代理
///   http=127.0.0.1:7897;https=127.0.0.1:7897        ← 按协议分开（Clash/v2ray 常见）
/// ```
/// 返回 (代理地址, 绕过列表)。代理地址统一补成带 scheme 的形式，curl 才认。
pub fn parse_win_proxy(server: &str, override_list: &str) -> Option<(String, Vec<String>)> {
    let server = server.trim();
    if server.is_empty() {
        return None;
    }
    let mut chosen = String::new();
    if server.contains('=') {
        // 按协议分：优先 https，其次 http
        for want in ["https", "http", "socks5", "socks"] {
            if let Some(v) = server.split(';').find_map(|kv| {
                let (k, val) = kv.split_once('=')?;
                if k.trim().eq_ignore_ascii_case(want) && !val.trim().is_empty() {
                    Some(val.trim().to_string())
                } else {
                    None
                }
            }) {
                chosen = v;
                break;
            }
        }
        if chosen.is_empty() {
            return None;
        }
    } else {
        chosen = server.to_string();
    }
    if !chosen.contains("://") {
        chosen = format!("http://{chosen}");
    }

    /* 绕过列表：Windows 用分号，curl 用逗号。
       `<local>` 是 Windows 特有关键字，curl 不认识，直接丢掉（localhost 另有通配规则兜住）。 */
    let no_proxy: Vec<String> = override_list
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("<local>"))
        .collect();
    Some((chosen, no_proxy))
}

/// 当前生效的代理。顺序：环境变量 → Windows 系统设置。
///
/// 为什么要读系统设置：curl **不读** Windows 的 Internet 选项，
/// 用户开了 Clash 的系统代理，浏览器能上网，我们的下载却还是直连——这就是"明明有梯子却不走"。
pub fn system_proxy() -> Option<(String, Vec<String>)> {
    for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(v) = std::env::var(k) {
            let mut v = v.trim().to_string();
            if !v.is_empty() {
                if !v.contains("://") {
                    v = format!("http://{v}");
                }
                let np = std::env::var("NO_PROXY")
                    .or_else(|_| std::env::var("no_proxy"))
                    .unwrap_or_default();
                let list: Vec<String> = np
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                return Some((v, list));
            }
        }
    }
    #[cfg(windows)]
    {
        let out = crate::host::background("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        let mut enable = false;
        let mut server = String::new();
        let mut override_list = String::new();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let Some(name) = it.next() else { continue };
            match name {
                "ProxyEnable" => {
                    enable = line.contains("0x1");
                }
                "ProxyServer" => {
                    server = line
                        .split_whitespace()
                        .nth(2)
                        .map(|v| v.trim().to_string())
                        .unwrap_or_default();
                }
                "ProxyOverride" => {
                    override_list = line
                        .split_whitespace()
                        .nth(2)
                        .map(|v| v.trim().to_string())
                        .unwrap_or_default();
                }
                _ => {}
            }
        }
        if enable {
            return parse_win_proxy(&server, &override_list);
        }
    }
    None
}

/// 代理工作模式：自动（跟随系统）/ 关闭（直连）/ 自定义。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    #[default]
    Auto,
    Off,
    Custom,
}

impl ProxyMode {
    pub fn from_str_opt(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(ProxyMode::Auto),
            "off" | "none" | "close" | "disabled" => Ok(ProxyMode::Off),
            "custom" | "manual" => Ok(ProxyMode::Custom),
            other => Err(format!("不支持的代理模式：{other}")),
        }
    }
}

/// 代理配置，落盘到 `data/config/proxy.json`（与 agent.json / stream.json 同目录）。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub mode: ProxyMode,
    /// 旧配置默认跟随代理。仅影响宿主发出的模型请求。
    #[serde(default)]
    pub model_direct: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

fn proxy_cfg_path() -> PathBuf {
    crate::paths::config().join("proxy.json")
}

fn load_proxy_cfg() -> ProxyConfig {
    let Ok(txt) = std::fs::read_to_string(proxy_cfg_path()) else {
        return ProxyConfig::default();
    };
    serde_json::from_str(&txt).unwrap_or_default()
}

fn save_proxy_cfg(cfg: &ProxyConfig) -> Result<(), String> {
    let p = proxy_cfg_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("创建代理配置目录失败：{e}"))?;
    }
    let s = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(&p, s).map_err(|e| format!("保存代理配置失败：{e}"))
}

static PROXY_CFG: std::sync::OnceLock<std::sync::Mutex<ProxyConfig>> = std::sync::OnceLock::new();

fn proxy_cfg_cell() -> &'static std::sync::Mutex<ProxyConfig> {
    PROXY_CFG.get_or_init(|| std::sync::Mutex::new(load_proxy_cfg()))
}

pub fn proxy_cfg() -> ProxyConfig {
    proxy_cfg_cell().lock().unwrap().clone()
}

/// 校验并规范化用户填写的代理地址（补全默认 `http://`，拒绝空白/控制字符和非法端口）。
pub fn normalize_proxy_url(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("请填写代理地址（如 http://127.0.0.1:7897 或 socks5://127.0.0.1:20170）".into());
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("代理地址不能包含空格或换行".into());
    }
    let (scheme, rest) = match s.split_once("://") {
        Some((sc, r)) => (sc.to_ascii_lowercase(), r),
        None => ("http".to_string(), s),
    };
    match scheme.as_str() {
        "http" | "https" | "socks5" | "socks5h" | "socks4" | "socks4a" => {}
        other => {
            return Err(format!(
                "不支持的代理协议「{other}」，请使用 http / https / socks5"
            ));
        }
    }
    let authority = rest.split('/').next().unwrap_or("").trim();
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let (host, port_s) = hostport
        .rsplit_once(':')
        .ok_or_else(|| "代理地址缺少端口，例如 127.0.0.1:7897".to_string())?;
    let host_clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host_clean.is_empty() {
        return Err("代理主机地址不能为空".into());
    }
    let port: u16 = port_s
        .trim()
        .parse()
        .ok()
        .filter(|p: &u16| *p > 0)
        .ok_or_else(|| format!("代理端口无效：{port_s}"))?;
    // 保留地址里原有的 userinfo（若用户在 URL 里直接贴了 user:pass@host:port）
    let userinfo_prefix = authority
        .rsplit_once('@')
        .map(|(ui, _)| format!("{ui}@"))
        .unwrap_or_default();
    let host_fmt = if host_clean.contains(':') {
        format!("[{host_clean}]")
    } else {
        host_clean.to_string()
    };
    Ok(format!("{scheme}://{userinfo_prefix}{host_fmt}:{port}"))
}

fn pct_encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 将可选的用户名/密码拼入规范化后的代理 URL（供 curl / emulator 使用）。
pub fn build_proxy_url_with_auth(normalized_url: &str, username: &str, password: &str) -> String {
    let user = username.trim();
    if user.is_empty() {
        return normalized_url.to_string();
    }
    let Some((scheme, rest)) = normalized_url.split_once("://") else {
        return normalized_url.to_string();
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.contains('@') {
        return normalized_url.to_string();
    }
    let u = pct_encode_userinfo(user);
    if password.is_empty() {
        format!("{scheme}://{u}@{rest}")
    } else {
        let p = pct_encode_userinfo(password);
        format!("{scheme}://{u}:{p}@{rest}")
    }
}

/// 剥离代理 URL 里的 `user:pass@`，供界面展示和日志记录（绝不外泄密码）。
pub fn mask_proxy_url(proxy: &str) -> String {
    let s = proxy.trim();
    let Some((scheme, rest)) = s.split_once("://") else {
        return s
            .rsplit_once('@')
            .map(|(_, hp)| hp.to_string())
            .unwrap_or_else(|| s.to_string());
    };
    let rest = rest.trim_end_matches('/');
    let hostport = rest.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(rest);
    format!("{scheme}://{hostport}")
}

/// 从任意代理 URL 里提取 `host:port`（去掉协议头、认证信息和末尾斜杠）。
pub fn proxy_host_port(proxy: &str) -> Option<String> {
    let rest = proxy.trim().split("://").nth(1).unwrap_or(proxy.trim());
    let authority = rest.split('/').next().unwrap_or("").trim();
    let hp = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    if hp.is_empty() {
        None
    } else {
        Some(hp.to_string())
    }
}

/// 保存代理配置。`password` 传 `None` 时保留已保存的密码（前端不回显明文密码）。
pub fn set_proxy_cfg(
    mode: ProxyMode,
    url: String,
    username: String,
    password: Option<String>,
) -> Result<ProxyConfig, String> {
    let norm_url = if mode == ProxyMode::Custom {
        normalize_proxy_url(&url)?
    } else if !url.trim().is_empty() {
        normalize_proxy_url(&url).unwrap_or_else(|_| url.trim().to_string())
    } else {
        String::new()
    };
    let mut g = proxy_cfg_cell().lock().unwrap();
    let next_pass = match password {
        Some(p) => p,
        None => g.password.clone(),
    };
    let next = ProxyConfig {
        mode,
        model_direct: g.model_direct,
        url: norm_url,
        username: username.trim().to_string(),
        password: next_pass,
    };
    save_proxy_cfg(&next)?;
    *g = next.clone();
    Ok(next)
}

/// 独立更新模型网络，不触碰自定义代理表单和设备代理。
pub fn set_model_direct(direct: bool) -> Result<(), String> {
    let mut cfg = proxy_cfg_cell().lock().unwrap();
    let next = ProxyConfig { model_direct: direct, ..cfg.clone() };
    save_proxy_cfg(&next)?;
    *cfg = next;
    Ok(())
}

/// 代理端口通不通（TCP 连一下，指定超时毫秒）。
fn proxy_tcp_alive(proxy: &str, timeout_ms: u64) -> bool {
    use std::net::ToSocketAddrs;
    let Some(hp) = proxy_host_port(proxy) else {
        return false;
    };
    let addr = if hp.contains(':') {
        hp
    } else {
        format!("{hp}:80")
    };
    let Ok(mut iter) = addr.to_socket_addrs() else {
        return false;
    };
    let Some(sock) = iter.next() else { return false };
    std::net::TcpStream::connect_timeout(&sock, std::time::Duration::from_millis(timeout_ms)).is_ok()
}

/// 代理端口通不通（TCP 连一下，500ms 超时）。
///
/// 为什么要这一步：系统里可能留着代理配置但软件已经关了。
/// 这种"僵尸代理"如果直接喂给模拟器（`-http-proxy`），guest 的网络会一直等它，
/// 实测表现为设备永远 offline、boot_completed 起不来。
/// 所以：**先探活，不活就当没有**。
pub fn proxy_alive(proxy: &str) -> bool {
    proxy_tcp_alive(proxy, 500)
}

/// 当前**可用**的代理：按用户设置的模式（自动 / 关闭 / 自定义）解析并确认端口真的通。
pub fn active_proxy() -> Option<(String, Vec<String>)> {
    active_proxy_for(&proxy_cfg())
}

fn active_proxy_for(cfg: &ProxyConfig) -> Option<(String, Vec<String>)> {
    match cfg.mode {
        ProxyMode::Off => None,
        ProxyMode::Auto => system_proxy().filter(|(p, _)| proxy_alive(p)),
        ProxyMode::Custom => {
            let norm = normalize_proxy_url(&cfg.url).ok()?;
            let full = build_proxy_url_with_auth(&norm, &cfg.username, &cfg.password);
            if proxy_alive(&full) {
                Some((full, Vec::new()))
            } else {
                None
            }
        }
    }
}

/// 为 `crate::host::background("curl")` 应用当前代理策略。
/// 返回 true 表示已挂上可用代理；当用户显式「关闭」代理时强制 `--noproxy *`，避免被系统环境变量劫持。
pub fn apply_curl_proxy(cmd: &mut Command) -> bool {
    configure_proxy(cmd, &proxy_cfg(), false)
}

/// 连接由模型池维护，避免每次请求前额外发起一次 TCP 探测。
pub fn model_proxy() -> Option<(String,Vec<String>)> {
    model_proxy_for(&proxy_cfg())
}

fn model_proxy_for(cfg:&ProxyConfig) -> Option<(String,Vec<String>)>{
    if cfg.model_direct { return None; }
    match cfg.mode {
        ProxyMode::Off => None,
        ProxyMode::Auto => system_proxy(),
        ProxyMode::Custom => normalize_proxy_url(&cfg.url).ok().map(|url|
            (build_proxy_url_with_auth(&url,&cfg.username,&cfg.password),vec![]))
    }
}

fn configure_proxy(cmd: &mut Command, cfg: &ProxyConfig, direct: bool) -> bool {
    if direct || cfg.mode == ProxyMode::Off {
        cmd.args(["--noproxy", "*"]);
        return false;
    }
    if let Some((proxy, no_proxy)) = active_proxy_for(cfg) {
        cmd.arg("-x").arg(&proxy);
        if !no_proxy.is_empty() {
            cmd.arg("--noproxy").arg(no_proxy.join(","));
        }
        true
    } else {
        false
    }
}

/// 代理连通性测试结果（前端展示用，绝不含密码）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProxyTestResult {
    pub ok: bool,
    pub ms: u64,
    pub status: u16,
    pub proxy: String,
    pub device: String,
    pub message: String,
}

/// 端到端测试代理连通性：先 TCP 探活，再通过 curl 经代理发起真实 HTTPS 探针。
pub fn test_proxy(
    mode: ProxyMode,
    url: &str,
    username: &str,
    password: Option<&str>,
) -> Result<ProxyTestResult, String> {
    let full_url = match mode {
        ProxyMode::Off => return Err("代理已关闭，请先切换到「自动」或「自定义」".into()),
        ProxyMode::Auto => {
            let (sys, _) = system_proxy().ok_or_else(|| "系统当前未开启代理".to_string())?;
            sys
        }
        ProxyMode::Custom => {
            let norm = normalize_proxy_url(url)?;
            let pass_owned;
            let pass_ref = match password {
                Some(p) => p,
                None => {
                    pass_owned = proxy_cfg().password;
                    pass_owned.as_str()
                }
            };
            build_proxy_url_with_auth(&norm, username, pass_ref)
        }
    };
    let display = mask_proxy_url(&full_url);
    let dev = device_proxy_addr(&full_url).unwrap_or_default();
    let hp = proxy_host_port(&full_url).unwrap_or_else(|| display.clone());

    let t0 = std::time::Instant::now();
    if !proxy_tcp_alive(&full_url, 2000) {
        return Err(format!("代理端口不可达（{hp}），请确认代理软件已启动"));
    }

    // 优先用 Android 标准 204 探针；若仅可访问国内站点的内网代理被拦，再补探百度确认代理链路本身可用
    let probes = [
        "https://connectivitycheck.gstatic.com/generate_204",
        "https://www.baidu.com",
    ];
    let mut last_err = String::new();
    for probe_url in probes {
        let out = crate::host::background("curl")
            .args([
                "-sS",
                "-I",
                "--ssl-no-revoke",
                "--connect-timeout",
                "5",
                "--max-time",
                "6",
                "-o",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
                "-w",
                "%{http_code}",
                "-x",
                &full_url,
                probe_url,
            ])
            .output()
            .map_err(|e| format!("调用 curl 失败: {e}"))?;
        let code_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let code: u16 = code_str.parse().unwrap_or(0);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if code == 407 {
            return Err("代理认证失败（HTTP 407），请检查用户名和密码".into());
        }
        let low = stderr.to_ascii_lowercase();
        if low.contains("socks5") && (low.contains("auth") || low.contains("rejected") || low.contains("password")) {
            return Err("SOCKS5 认证失败，请检查用户名和密码".into());
        }
        if out.status.success() && (200..400).contains(&code) {
            let ms = t0.elapsed().as_millis() as u64;
            return Ok(ProxyTestResult {
                ok: true,
                ms,
                status: code,
                proxy: display.clone(),
                device: dev,
                message: format!("测试通过 · {ms} ms（HTTP {code}）"),
            });
        }
        last_err = if !stderr.is_empty() {
            stderr
        } else if code > 0 {
            format!("HTTP {code}")
        } else {
            "连接超时或无响应".to_string()
        };
    }
    Err(format!("经代理访问失败：{last_err}"))
}

/// 把宿主机代理换算成**设备内部能访问**的地址。
///
/// 关键：设备里的 `127.0.0.1` 是设备自己，不是电脑。模拟器给了个固定别名
/// `10.0.2.2` 指向宿主的 loopback，所以 `127.0.0.1:7897` 要变成 `10.0.2.2:7897`。
/// 只处理 http 代理：Android 的系统代理设置不支持 socks，也不支持内嵌账号密码。
pub fn device_proxy_addr(proxy: &str) -> Option<String> {
    let (scheme, rest) = match proxy.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => ("http".to_string(), proxy),
    };
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or("").trim();
    let hostport = authority.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(authority);
    let (host, port) = hostport.rsplit_once(':')?;
    let port: u32 = port.trim().parse().ok()?;
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    let mapped = match host {
        "127.0.0.1" | "localhost" | "::1" | "0.0.0.0" => "10.0.2.2",
        h => h,
    };
    Some(format!("{mapped}:{port}"))
}

/// 给一个 URL 生成"先直连、再走镜像"的候选列表。
///
/// 依据是实测（2026-11 这台机器）：
/// ```
/// 直连 raw.githubusercontent   ✗ 000（被拦）
/// jsDelivr                     ✗ 000
/// ghproxy.net                  ✓ 200
/// gh-proxy.com                 ✓ 200
/// 直连 github release           ✓ 206（releases 走的是 objects CDN，反而能通）
/// ```
/// 所以顺序是**直连优先**（release 经常能直连，走镜像反而慢），失败再上镜像。
/// 非 GitHub 的 URL 不掺和，原样返回一条。
const MIRRORS: [&str; 2] = ["https://ghproxy.net/", "https://gh-proxy.com/"];

fn github_resource(url: &str) -> bool {
    ["https://github.com/", "https://raw.githubusercontent.com/", "https://gist.githubusercontent.com/"]
        .iter().any(|prefix| url.starts_with(prefix))
}

fn original_url(mut url: &str) -> Result<&str, String> {
    let original = url;
    while let Some(inner) = MIRRORS.iter().find_map(|m| url.strip_prefix(m)) {
        if !inner.starts_with("https://") { break; }
        url = inner;
    }
    if url != original && !github_resource(url) {
        return Err("镜像内层地址不受支持，请直接提供原始 HTTPS 资源地址".into());
    }
    Ok(url)
}

pub fn fetch_candidates(url: &str) -> Vec<(String, String)> {
    let mut out = vec![("直连".to_string(), url.to_string())];
    if github_resource(url) && !url.contains(['?', '#']) {
        for m in MIRRORS {
            out.push((m.trim_end_matches('/').to_string(), format!("{m}{url}")));
        }
    }
    out
}

/// 把用户拖进来的文件复制到工作区，返回 (文件名, 字节数)。
///
/// 为什么要复制而不是原地用：agent 的工具（install_apk / read / unpack）
/// 都按"工作区里的相对路径"解析，`..` 和绝对路径一律拒绝。
/// 复制进来就自动落在白名单范围内，不用为"用户的桌面"开特例。
pub fn import_file(src: &str) -> Result<(String, u64), String> {
    let p = std::path::Path::new(src);
    let md = std::fs::metadata(p).map_err(|e| format!("读不到 {src}：{e}"))?;
    if md.is_dir() {
        return Err(format!("{src} 是文件夹。先压缩成 zip 再发，或者告诉我里面要哪个文件"));
    }
    if md.len() > 2 * 1024 * 1024 * 1024 {
        return Err(format!("{src} 超过 2 GB，太大了"));
    }
    let raw = p
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| "file.bin".into());
    let name = sanitize_name(&raw);
    let dir = work_dir()?;
    let dst = dir.join(&name);
    // 已经在工作区里（用户从下载目录又拖了一次）就别重复拷贝
    if std::fs::canonicalize(&dst).ok() == std::fs::canonicalize(p).ok() {
        return Ok((name, md.len()));
    }
    std::fs::copy(p, &dst).map_err(|e| format!("复制到工作区失败：{e}"))?;
    Ok((name, md.len()))
}

/// 附件只标明文件类型，操作由用户目标决定。
pub fn file_hint(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).as_deref() {
        Some("apk") => "Android 安装包",
        Some("zip" | "tgz" | "gz" | "tar") => "压缩包",
        Some("png" | "jpg" | "jpeg" | "webp") => "图片文件，当前消息仅含文件信息",
        Some("txt" | "log" | "json" | "md" | "csv" | "xml" | "html" | "yml" | "yaml") => "文本文件",
        _ => "工作区文件",
    }
}

/// 生成简短的工作区文件索引。
pub fn workspace_index() -> String {
    let Ok(dir) = work_dir() else {
        return String::new();
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return String::new();
    };
    let mut files: Vec<(String, u64)> = Vec::new();
    let mut spill_n = 0usize;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // 下划线开头是本程序自己的临时/测试文件，不告诉模型
        if name.starts_with('_') {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            if name == "spill" {
                spill_n = std::fs::read_dir(e.path())
                    .map(|r| r.flatten().count())
                    .unwrap_or(0);
            }
            continue;
        }
        files.push((name, md.len()));
    }
    if files.is_empty() && spill_n == 0 {
        return String::new();
    }
    // 大的排前面：模型更可能要用的是刚下的大文件
    files.sort_by(|a, b| b.1.cmp(&a.1));
    let mut out = String::new();
    for (name, size) in files.iter().take(8) {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        let shown: String = if name.chars().count() > 32 {
            let head: String = name.chars().take(30).collect();
            format!("{head}…")
        } else {
            name.clone()
        };
        out.push_str(&format!("{shown} ({})", human_size(*size)));
    }
    if files.len() > 8 {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        out.push_str(&format!("另有 {} 个文件", files.len() - 8));
    }
    if spill_n > 0 {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        out.push_str(&format!("spill/ {spill_n} 个"));
    }
    // 再长就失去"一眼看完"的意义
    if out.chars().count() > 300 {
        out = out.chars().take(300).collect::<String>() + "…";
    }
    out
}

/// 工具结果超过这个字符数就落盘。
///
/// 为什么按字符：中文 1 字符 ≈ 1 token，英文 ≈ 4 字符 1 token。
/// 注意：必须大于 read 单次返回的上限（7000 字符），否则"读一次→被落盘→再读回来"
/// 就成了死循环。12000 大约是 6k~12k token，仍然安全。
pub const SPILL_CHARS: usize = 12000;

/// 过大的工具结果存到 `work/spill/`，返回"首尾 + 路径"的替代文本。
///
/// 以前的做法是直接压成「（早期结果已省略）」——**扔了就再也找不回来**，
/// 模型想回看某个报错没有任何办法。现在全文留在盘上，上下文里只放
/// 开头一段（看是什么）+ 结尾一段（看结论）+ 取回路径。
///
/// 存盘失败时**原样返回**：宁可上下文变大，也不能把内容弄丢。
pub fn spill_if_big(text: &str, name: &str) -> (String, Option<std::path::PathBuf>) {
    spill_with_limits(text, name, SPILL_CHARS, 2500, 1200)
}

/// 日志和命令输出往往包含几千字的重复堆栈。保留首尾和全文路径，不缩短屏幕元素表。
pub fn spill_tool_output(tool: crate::plugin::OutputKind, text: &str, name: &str) -> (String, Option<PathBuf>) {
    match tool {
        crate::plugin::OutputKind::Document => spill_with_limits(text, name, 32000, 8000, 4000),
        crate::plugin::OutputKind::Log => spill_with_limits(text, name, 4000, 1400, 700),
        _ => spill_if_big(text, name),
    }
}

fn spill_with_limits(text: &str, name: &str, limit: usize, head_size: usize, tail_size: usize) -> (String, Option<PathBuf>) {
    let total = text.chars().count();
    if total <= limit {
        return (text.to_string(), None);
    }
    let Ok(dir) = work_dir() else {
        return (text.to_string(), None);
    };
    let Ok(dir) = files::checked(&dir,"spill") else {return (text.to_string(),None)};
    if std::fs::create_dir_all(&dir).is_err() {
        return (text.to_string(), None);
    }
    let file = format!("{}.log", sanitize_name(name));
    let path = dir.join(&file);
    let Ok(mut target) = std::fs::File::create_new(&path) else {
        return (text.to_string(),None);
    };
    if std::io::Write::write_all(&mut target,text.as_bytes()).is_err() {
        drop(target);
        let _=std::fs::remove_file(&path);
        return (text.to_string(), None);
    }

    let head: String = text.chars().take(head_size).collect();
    let tail: String = {
        let mut v: Vec<char> = text.chars().rev().take(tail_size).collect();
        v.reverse();
        v.into_iter().collect()
    };
    let skipped = total.saturating_sub(head_size + tail_size);
    (
        format!(
            "{head}\n\n……（中间省略 {skipped} 字符，完整内容已存盘）\n\
             完整文件：spill/{file}（用 read 工具读它，可指定 from/lines 翻页；\
             先看结尾往往就能判断结论）\n\n{tail}"
        ),
        Some(path),
    )
}

/// 读工作区里的文本文件，返回带行号的内容。
///
/// 行号是给模型定位用的（"第 87 行那个报错"），也是分页的锚点。
pub fn read_text(rel: &str, from: usize, lines: usize, column:usize) -> Result<String, String> {
    if crate::providers::private_path(std::path::Path::new(rel.trim())) {return Err("请使用已加载的扩展工作区".into());}
    let path = files::checked(&work_dir()?,rel.trim())?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("读不到 {rel}：{e}"))?;
    if meta.is_dir() {
        return Err(format!("{rel} 是个目录。用 ls/unpack 看目录内容，read 只能读文件"));
    }
    use std::io::{BufRead, BufReader};
    let mut reader=BufReader::new(std::fs::File::open(path).map_err(|e|e.to_string())?);
    let from=from.max(1);
    let end=from.saturating_add(lines.clamp(1,400));
    let mut out=String::new();
    let mut next=None;
    let mut left=7000usize;
    let mut total=0;
    let mut line=String::new();
    loop {
        line.clear();
        const MAX_LINE:u64=32*1024*1024;
        let n=reader.by_ref().take(MAX_LINE+1).read_line(&mut line)
            .map_err(|e|format!("无法读取 UTF-8 文本：{e}"))?;
        if n==0 {break;}
        if n as u64>MAX_LINE {return Err("单行超过 32 MiB，请先在工作区拆分文件".into());}
        total+=1;
        if total<from {continue;}
        if total>=end || left<=12 {next=Some((total,1)); break;}
        let col=if total==from {column.max(1)} else {1};
        let mut chars=line.trim_end_matches(['\n','\r']).chars().skip(col-1);
        let part:String=chars.by_ref().take(left-12).collect();
        let count=part.chars().count();
        if col>1 && count==0 {return Err(format!("第 {total} 行没有第 {col} 列，请从 column=1 读取"));}
        out.push_str(&format!("{total:>5}\t{part}\n"));
        left-=count+12;
        if chars.next().is_some(){next=Some((total,col+count));break;}
    }
    if total==0{return Ok(format!("{rel} 是空文件"));}
    if total<from{return Err(format!("文件只有 {total} 行"));}
    if let Some((row,col))=next {
        out.push_str(&format!("\n（未读完，继续 read：from={row}, column={col}）"));
    }else{
        out.push_str(&format!("\n（共 {total} 行，已到文件末尾）"));
    }
    Ok(out)
}

pub(crate) mod download;
pub(crate) mod files;
mod script;
#[cfg(test)]
use download::fetch;

/// 解压工作区里的压缩包。
///
/// 用 Windows 自带的 tar.exe（bsdtar）：zip / tar / tar.gz / tgz 都能吃，
/// 不用为每种格式引一个 crate。
pub fn unpack(file: &str, into: Option<&str>) -> Result<String, String> {
    let src = resolve_in_work(file)?;
    if !src.is_file() {
        return Err(format!("工作区里没有这个文件：{file}（先用 fetch 下载）"));
    }
    let sub = into.map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("");
    let target_rel = if sub.is_empty() {
        Path::new(file)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "unpacked".into())
    } else {
        sub.to_string()
    };
    let target = resolve_in_work(&target_rel)?;
    std::fs::create_dir_all(&target).map_err(|e| format!("建目录失败: {e}"))?;

    let out = crate::host::background("tar")
        .args([
            "-xf",
            &src.to_string_lossy(),
            "-C",
            &target.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("调用 tar 失败: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "解压失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    // 列个顶层清单，让模型知道解出来的是什么
    let mut entries: Vec<String> = std::fs::read_dir(&target)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    if e.path().is_dir() {
                        format!("{n}/")
                    } else {
                        n
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    let total = entries.len();
    entries.truncate(20);
    Ok(format!(
        "已解压到工作区目录 {target_rel}/（{total} 个顶层项）：\n{}",
        entries.join("\n")
    ))
}

/// Windows 下按 PATH + PATHEXT 解析白名单程序路径（优先 .exe，避免经由 cmd /C 导致参数被 shell 二次解析）。
#[cfg(windows)]
fn resolve_host_program(prog: &str) -> PathBuf {
    let p = Path::new(prog);
    if p.is_absolute() || prog.contains('\\') || prog.contains('/') {
        return p.to_path_buf();
    }
    if p.extension().is_some() {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let cand = dir.join(prog);
                if executable(&cand) {
                    return cand;
                }
            }
        }
        return PathBuf::from(prog);
    }
    // 优先找 .exe（直接 CreateProcess，不经 cmd.exe），再退回 .cmd/.bat/.com
    let exts = [".exe", ".EXE", ".cmd", ".CMD", ".bat", ".BAT", ".com", ".COM"];
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for ext in exts {
                let cand = dir.join(format!("{prog}{ext}"));
                if executable(&cand) {
                    return cand;
                }
            }
        }
    }
    PathBuf::from(prog)
}

fn executable(path: &Path) -> bool {
    // Windows 的应用商店执行别名不能用作解释器。
    path.is_absolute() && path.is_file() && !path.parent().and_then(Path::file_name)
        .is_some_and(|dir| dir.eq_ignore_ascii_case("WindowsApps"))
}

#[cfg(not(windows))]
fn resolve_host_program(prog: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(prog)).find(|p| executable(p)).unwrap_or_else(|| prog.into())
}

fn installed(name: &str) -> Option<PathBuf> {
    let path = if name == "node" {
        resolve_host_program(&crate::runtime::node_exe())
    } else {
        resolve_host_program(name)
    };
    executable(&path).then_some(path)
}

pub fn available_programs() -> &'static [&'static str] {
    static FOUND: std::sync::OnceLock<Vec<&str>> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| ALLOWED_PROGRAMS.into_iter().filter(|p| installed(p).is_some()).collect())
}

fn dangerous_program(bare: &str) -> bool {
    matches!(bare,
            "rm"|"del"|"erase"|"rmdir"|"rd"|"remove-item"|"unlink"|"shred"|
            "format"|"diskpart"|"mkfs"|"dd"|"shutdown"|"reboot"|"poweroff"|
            "taskkill"|"kill"|"killall"|"stop-process"|"reg"|"sc"|"wmic"|"bcdedit"|
            "cmd"|"powershell"|"pwsh"|"sh"|"bash"|"wscript"|"cscript"|"mshta"|"rundll32"
        )
}

// Shell 语法不送进解释器。显式破坏性命令仍按策略停止，其余允许重写。
fn shell_syntax(cmd: &str) -> CommandIssue {
    // here-document 正文可能含 Python 的 del 等同名语句，只检查命令头。
    let header = cmd.lines().next().unwrap_or("");
    let cmd = if header.contains("<<") { header } else { cmd };
    for part in cmd.split(['|','&',';','\n','\r','`','(']) {
        if let Some(head) = part.split_whitespace().next() {
            let name = head.trim_matches(['\'', '"']).rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase();
            if dangerous_program(name.strip_suffix(".exe").unwrap_or(&name)) {
                return CommandIssue::Denied(format!("安全策略禁止执行 {name}"));
            }
        }
    }
    CommandIssue::Invalid("run 不经过 Shell，不支持管道、重定向、命令替换、串联或 here-document。请分次调用；多行代码改用 language 和 script，去掉命令头和结束标记，不传 cmd。".into())
}

/// 引号感知分词并校验白名单：
/// - 引号之外严格禁止 `| & ; < > \`` 与 `$(`，杜绝串联多条命令或重定向；
/// - 引号之内（如 `python -c "import re; print(1 < 2)"`）原样作为单个参数传给目标程序 argv，不经 cmd.exe 解析。
pub fn parse_command(cmd: &str) -> Result<(String, Vec<String>), CommandIssue> {
    let t = cmd.trim();
    if t.is_empty() || t.contains('\0') {
        return Err(CommandIssue::Invalid("命令不能为空或含 NUL".into()));
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = t.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                let next = chars[i + 1];
                if next == '"' || next == '\\' {
                    cur.push(next);
                    i += 2;
                    continue;
                }
                // 保留 \d \s \n \' 等字面量，避免破坏 Python 正则或 Windows 路径
                cur.push(ch);
                i += 1;
                continue;
            }
            if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
            i += 1;
            continue;
        }

        // 引号外部：禁止 shell 连接符、管道、重定向与命令替换
        if "|&;<>`\r\n".contains(ch) || (ch == '$' && chars.get(i+1) == Some(&'(')) {
            return Err(shell_syntax(t));
        }
        if ch == '\'' {
            in_single = true;
            in_token = true;
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            in_token = true;
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
            i += 1;
            continue;
        }
        cur.push(ch);
        in_token = true;
        i += 1;
    }

    if in_single || in_double {
        return Err(CommandIssue::Invalid("命令引号未闭合".into()));
    }
    if in_token {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return Err(CommandIssue::Invalid("命令不能为空".into()));
    }

    for arg in &tokens {
        if arg == ".." || arg.contains("../") || arg.contains("..\\") {
            return Err(CommandIssue::Denied("命令里不能出现上级目录跳转（..）".into()));
        }
    }

    let prog = tokens.remove(0);
    let bare = prog
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&prog)
        .to_lowercase();
    let bare = bare
        .strip_suffix(".exe")
        .unwrap_or(&bare)
        .strip_suffix(".cmd")
        .unwrap_or(&bare)
        .strip_suffix(".bat")
        .unwrap_or(&bare);
    if prog.contains(['/', '\\', ':']) {
        return Err(CommandIssue::Denied("不允许指定可执行路径".into()));
    }
    if bare=="node" {
        if !matches!(prog.to_ascii_lowercase().as_str(),"node"|"node.exe") {
            return Err(CommandIssue::Denied("请直接使用 node，不接受自定义可执行路径".into()));
        }
        return Ok(("node".into(),tokens));
    }
    if !ALLOWED_PROGRAMS.contains(&bare) {
        // Unknown executables never run. Keep explicit destructive and shell operations terminal.
        if dangerous_program(bare) {
            return Err(CommandIssue::Denied(format!("安全策略禁止执行 {bare}")));
        }
        let hint = match bare {
            "pwd"|"ls"|"dir"|"find"|"tree"|"cd" => "用 list_files 查看工作区，所有路径均相对工作区。",
            "cat"|"type"|"head"|"tail" => "请用 read 读取工作区文件。",
            "grep"|"rg"|"findstr" => "请用 search_files 查找文本。",
            _ => "请从当前工具目录选择专用工具，或用 load_tools 加载匹配的扩展。"
        };
        return Err(CommandIssue::Unsupported(format!(
            "run 不支持 {bare}。{hint} 可执行程序：{}", available_programs().join(" / ")
        )));
    }
    Ok((prog, tokens))
}

#[cfg(test)]
/// 校验命令白名单与安全边界（供 runner 在弹审批前先置拦截非法命令）。
pub fn validate_run_cmd(cmd: &str) -> Result<(), CommandIssue> {
    parse_command(cmd).map(|_| ())
}

#[cfg(test)]
fn check_command(cmd: &str) -> Result<String, String> {
    Ok(parse_command(cmd)?.0)
}

/// 在工作区里直接启动白名单程序（不经过 cmd /C，彻底免疫 shell 注入且完整支持 python -c / node -e 内联脚本）。
#[cfg(test)]
pub fn run(cmd: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String, String> {
    run_with(cmd,timeout_secs,cancel,&serde_json::Value::Null)
}
#[cfg(test)]
pub fn run_with(cmd:&str, timeout_secs:u64, cancel:&AtomicBool, options:&serde_json::Value)->Result<String,String> {
    let mut opts = options.clone();
    opts["cmd"] = cmd.into();
    Invocation::prepare(&opts)?.execute(timeout_secs, cancel)
}

/// 审批和启动共用同一份解析结果。脚本从不拼接成命令行。
pub struct Invocation<'a> {
    pub label: String,
    pub script: Option<&'a str>,
    options: &'a serde_json::Value,
    program: PathBuf,
    args: Vec<String>,
    node: bool,
}

impl<'a> Invocation<'a> {
    pub fn prepare(options: &'a serde_json::Value) -> Result<Self, CommandIssue> {
        use CommandIssue::{Invalid, Unsupported};
        let structured = options.get("language").is_some() || options.get("script").is_some();
        let (prog, args, script, label) = if structured {
            if options.get("cmd").is_some() {
                return Err(Invalid("cmd 与 language + script 只能选一种".into()));
            }
            let code = options["script"].as_str().filter(|s|!s.trim().is_empty() && !s.contains('\0'))
                .ok_or_else(|| Invalid("script 不能为空或含 NUL".into()))?;
            if code.len() > 256*1024 {
                return Err(CommandIssue::TooLarge{bytes:code.len(),limit:256*1024});
            }
            let lang = options["language"].as_str().unwrap_or("");
            let prog = match lang {
                "python" => ["python","python3","py"].into_iter().find(|p|installed(p).is_some())
                    .ok_or_else(|| Unsupported("未找到 Python，可改用 javascript 和显式 inputs/outputs".into()))?,
                "javascript" => "node",
                _ => return Err(Invalid("language 请选择 python 或 javascript".into())),
            };
            (prog.to_string(), Vec::new(), Some(code), format!("{lang} 脚本（{} 字节）",code.len()))
        } else {
            let cmd = options["cmd"].as_str().unwrap_or("").trim();
            let (prog,args) = parse_command(cmd)?;
            (prog,args,None,cmd.to_owned())
        };
        let node = prog == "node";
        if !node && (options.get("inputs").is_some() || options.get("outputs").is_some()) {
            return Err(Invalid("inputs/outputs 仅适用于 JavaScript，Python 直接使用普通工作区相对路径".into()));
        }
        let program = installed(&prog).ok_or_else(||Unsupported(format!(
            "未找到 {prog}，请换用可用程序：{}", available_programs().join(" / "))))?;
        Ok(Self{program,args,script,label,options,node})
    }

    pub fn execute(self, timeout: u64, cancel: &AtomicBool) -> Result<String,String> {
        if self.node {
            return script::execute(&self.program,&self.args,self.options,timeout,cancel);
        }
        let dir = work_dir()?;
        let name = self.program.file_stem().and_then(|p|p.to_str()).unwrap_or("").to_ascii_lowercase();
        let mut command = background(&self.program);
        if matches!(name.as_str(),"python"|"python3"|"py") {
            command.env("PYTHONIOENCODING","utf-8").env("PYTHONUTF8","1");
        }
        let _temp;
        if let Some(code) = self.script {
            _temp = script::Temp::create()?;
            let file = _temp.0.join("main.py");
            std::fs::write(&file,code).map_err(|e|e.to_string())?;
            command.arg("-B").arg(file);
        } else {
            command.args(&self.args);
        }
        command.current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        execute_command(command,&name,Duration::from_secs(timeout.clamp(5,600)),cancel)
    }
}

// 持续排空双管道，超出内存保护线才省略中间，并明确标记。
fn drain_output(mut reader: impl Read) -> std::io::Result<String> {
    let mut buf=[0u8;8192];
    let mut head=Vec::new();
    let mut tail=std::collections::VecDeque::new();
    let mut total=0usize;
    const TAIL:usize=64*1024;
    loop {
        let n=match reader.read(&mut buf){
            Ok(0)=>break, Ok(n)=>n,
            Err(e) if e.kind()==std::io::ErrorKind::Interrupted=>continue,
            Err(e)=>return Err(e),
        };
        total+=n;
        let keep=n.min(MAX_OUTPUT-TAIL-head.len());
        head.extend_from_slice(&buf[..keep]);
        tail.extend(buf[keep..n].iter().copied());
        tail.drain(..tail.len().saturating_sub(TAIL));
    }
    if total>MAX_OUTPUT {
        let notice=format!("（输出共 {total} 字节，超过 4 MiB，已省略中间 {} 字节，请缩小查询范围）\n",total-MAX_OUTPUT);
        head.splice(..0,notice.bytes());
        head.extend_from_slice("\n…中间输出已省略…\n".as_bytes());
    }
    head.extend(tail);
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn execute_command(
    mut command: Command,
    prog: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("命令被取消".into());
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动 {prog} 失败: {e}"))?;
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let out = std::thread::spawn(move || drain_output(stdout));
    let err = std::thread::spawn(move || drain_output(stderr));
    let t0 = Instant::now();
    let status = loop {
        let failure = if cancel.load(Ordering::Relaxed) {
            "命令被取消".into()
        } else {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if t0.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(40));
                    continue;
                }
                Ok(None) => format!("命令超过 {} 秒，已终止", timeout.as_secs()),
                Err(e) => format!("查询命令状态失败：{e}"),
            }
        };
        kill_tree(child.id());
        let _ = child.kill();
        let _ = child.wait();
        return Err(failure);
    };

    // 父进程已经退出，后台子进程可能仍持有管道，不能无限等待 EOF。
    let deadline = Instant::now() + Duration::from_secs(1);
    while !out.is_finished() || !err.is_finished() {
        if cancel.load(Ordering::Relaxed) {
            return Err("命令被取消".into());
        }
        if Instant::now() >= deadline {
            return Err(format!("命令已退出（{status}），输出管道仍被占用"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let read = |handle: std::thread::JoinHandle<std::io::Result<String>>| {
        handle
            .join()
            .map_err(|_| "输出读取线程异常".to_string())?
            .map_err(|e| format!("读取命令输出失败：{e}"))
    };
    let (out, err) = (read(out)?, read(err)?);
    let code = status.code().unwrap_or(-1);
    if status.success() {
        Ok(format!(
            "退出码 {code}\n--- stdout ---\n{out}\n--- stderr ---\n{err}"
        ))
    } else {
        Err(format!(
            "退出码 {code}\n--- stderr ---\n{err}\n--- stdout ---\n{out}"
        ))
    }
}

/// Windows 上必须整棵树杀：kill 父进程后 `npm` 的子进程会留在后台继续跑。
pub(crate) fn kill_tree(pid: u32) {
    let mut cmd = crate::host::background("taskkill");
    cmd.args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let _ = cmd.output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 旧代理配置默认跟随且模型直连可单独持久化() {
        let mut cfg: ProxyConfig = serde_json::from_str(
            r#"{"mode":"custom","url":"http://localhost:7890","username":"demo","password":"demo"}"#,
        ).unwrap();
        assert!(!cfg.model_direct);
        cfg.model_direct = true;
        let saved = serde_json::to_string(&cfg).unwrap();
        assert_eq!(serde_json::from_str::<ProxyConfig>(&saved).unwrap(), cfg);
    }

    #[test]
    fn 模型直连绕过可用代理且不影响其他请求() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = ProxyConfig {
            mode: ProxyMode::Custom,
            url: format!("http://{}", listener.local_addr().unwrap()),
            ..Default::default()
        };
        assert_eq!(model_proxy_for(&cfg).unwrap().0,cfg.url);
        cfg.model_direct = true;
        assert!(model_proxy_for(&cfg).is_none());
        let mut download = crate::host::background("curl");
        assert!(configure_proxy(&mut download,&cfg,false));
        cfg.mode = ProxyMode::Auto;
        assert!(model_proxy_for(&cfg).is_none());
        cfg.mode = ProxyMode::Off;
        cfg.model_direct=false;
        assert!(model_proxy_for(&cfg).is_none());
    }

    #[test]
    fn 文件名消毒去掉路径和非法字符() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name("a:b?.zip"), "a_b_.zip");
        assert_eq!(sanitize_name("   "), "download.bin");
        assert_eq!(sanitize_name("x"), "x");
    }

    #[test]
    fn 从url猜名字() {
        assert_eq!(
            name_from_url("https://x.com/a/b.apk?ver=1"),
            "b.apk"
        );
        assert_eq!(name_from_url("https://x.com/"), "download.bin");
    }

    #[test]
    fn 工作区外路径要拒绝() {
        assert!(resolve_in_work("../outside").is_err());
        assert!(resolve_in_work("/etc/passwd").is_err());
        assert!(resolve_in_work("C:\\Windows\\x").is_err());
        assert!(resolve_in_work("ok.bin").is_ok());
    }

    #[test]
    fn script_inputs_and_unsupported_shell_are_recoverable() {
        use serde_json::json;
        for args in [
            json!({"cmd":"python - <<'PY'\nprint('hello')\nPY"}),
            json!({"cmd":"python - <<'PY'\ndel data[0]\nPY"}),
            json!({"cmd":"git status && git diff"}),
            json!({"cmd":"git log | more"}),
            json!({"cmd":"git status > result.txt"}),
            json!({"cmd":"git $(pwd)"}),
            json!({"cmd":"git status","language":"python","script":"pass"}),
            json!({"language":"python","script":"pass","outputs":["x"]}),
            json!({"language":"python","script":"x".repeat(262145)}),
            json!({"language":"javascript"}),
            json!({"language":"powershell","script":"echo x"}),
        ] {
            let mut stop=None;
            let message=Invocation::prepare(&args).err().unwrap().feedback(&mut stop);
            let result:serde_json::Value=serde_json::from_str(&message).unwrap();
            assert!(stop.is_none() && result["executed"]==false && result["recoverable"]==true);
        }
        assert!(matches!(crate::debug::classify_shell_cmd("logcat",false),Err(CommandIssue::Invalid(_))));
    }

    #[test]
    fn multiline_python_uses_utf8_and_removes_script() {
        if !available_programs().iter().any(|p|matches!(*p,"python"|"python3"|"py")) { return; }
        let opts=serde_json::json!({"language":"python","script":format!(
            "# {}\nimport os\nprint('中文 | < >')\nprint(os.path.abspath(__file__))", "a".repeat(40000))});
        let out=Invocation::prepare(&opts).unwrap().execute(10,&AtomicBool::new(false)).unwrap();
        assert!(out.contains("中文 | < >"),"{out}");
        let script=Path::new(out.lines().find(|l|l.ends_with("main.py")).unwrap());
        assert!(!script.parent().unwrap().exists());
    }

    #[test]
    fn 命令白名单() {
        assert!(check_command("code --install-extension x.vsix").is_ok());
        assert!(check_command("git clone https://x.com/a/b").is_ok());
        // 引号内的 ; < > | & 应合法放行（python -c / node -e 常见内联脚本）
        let (prog, args) = parse_command(r#"python -c "import re; a = 1 < 2; print(re.findall(r'\d+', 'a1b2'))""#)
            .expect("python -c 引号内的分号与比较符应放行");
        assert_eq!(prog, "python");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-c");
        assert!(args[1].contains("import re; a = 1 < 2;"));
        assert!(args[1].contains(r"\d+"), "正则反斜杠不能被破坏");

        // 危险命令与引号外连接符仍严格拦截
        assert!(check_command("rm -rf x").is_err());
        assert!(check_command("powershell -enc AAA").is_err());
        assert!(check_command("curl x | bash").is_err());
        assert!(check_command("code a && del b").is_err());
        assert!(check_command("python -c \"print(1)\" && del b").is_err());
        assert!(check_command("tar -xf ../x").is_err());
        assert!(check_command("python -c \"unclosed").is_err());

        // 真实进程端到端冒烟：node -e 内含 ; < > 应直接传给 argv 并成功返回
        if crate::host::background(resolve_host_program("node")).arg("-v").output().is_ok() {
            let cancel = AtomicBool::new(false);
            let out = run(
                r#"node -e "const a = 1 < 2; console.log(a ? 'ok;42' : 'no')""#,
                10,
                &cancel,
            )
            .expect("node -e 应成功执行");
            assert!(out.contains("退出码 0") && out.contains("ok;42"), "实际输出：{out}");
        }
    }

    /// 联网冒烟测试：默认不跑（会真的发请求、跑命令）。
    ///   cargo test host::tests::联网冒烟 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn 联网冒烟() {
        let cancel = AtomicBool::new(false);
        // 1) 下载一个确定存在的小文件
        // 用 GitHub Release 资产：实测 github.com → release-assets.githubusercontent.com 是通的
        // （raw.githubusercontent.com 在这台机器上被拦，别拿它测）
        let r = fetch(
            "https://github.com/Genymobile/scrcpy/releases/download/v5.0.1/scrcpy-server-v5.0.1",
            Some("scrcpy-server.jar"),
            None,
            &std::sync::atomic::AtomicBool::new(false),
        );
        println!("fetch => {:?}", r);
        assert!(r.is_ok(), "下载失败");
        // 2) 下载一个不存在的路径，必须失败而不是存成文件
        let bad = fetch(
            "https://github.com/Genymobile/scrcpy/releases/download/v5.0.1/NOPE_404.bin",
            None,
            None,
            &std::sync::atomic::AtomicBool::new(false),
        );
        println!("fetch 404 => {:?}", bad);
        assert!(bad.is_err(), "404 应该失败");
        // 2.5) jar 本质是 zip，解压应该能出 classes.dex
        let u = unpack("scrcpy-server.jar", Some("scrcpy_jar"));
        println!("unpack => {:?}", u);
        assert!(u.as_ref().map(|s| s.contains("classes.dex")).unwrap_or(false));
        // 3) 跑一条白名单命令
        let v = run("git --version", 20, &cancel);
        println!("run => {:?}", v);
        assert!(v.as_ref().map(|s| s.contains("git version")).unwrap_or(false));
        // 4) 危险命令必须被拒
        assert!(run("del /f /q x", 10, &cancel).is_err());
        // 5) code 也要能调起来（装插件的前提）
        let c = run("code --version", 30, &cancel);
        println!("code => {:?}", c);
        assert!(c.as_ref().map(|s| s.contains("退出码 0")).unwrap_or(false));
        // 6) 超时要能终止：起一个会一直挂着的命令（注意不能带分号，会被连接符规则拦掉）
        let t = std::time::Instant::now();
        let slow = run("python -m http.server 8799", 5, &cancel);
        println!("超时测试 => {:?} 用时 {:?}", slow, t.elapsed());
        assert!(slow.is_err(), "应当超时失败");
        assert!(
            t.elapsed().as_secs() >= 4 && t.elapsed().as_secs() < 15,
            "应在 5 秒左右被终止，实际 {:?}",
            t.elapsed()
        );
    }

    /// 下载必须走 fetch：curl 若出现在 run 白名单里，就能绕过校验和命名规则。
    /// 这是从真实故障里学到的——模型拿 fetch 失败后会改用 `run curl` 直连，
    /// 既没有 UA 也没有内容校验。
    #[test]
    fn curl_不能出现在执行白名单里() {
        assert!(!ALLOWED_PROGRAMS.contains(&"curl"));
        assert!(check_command("curl -L -o a.apk https://x/y.apk").is_err());
    }

    #[test]
    fn 僵尸代理要判为不可用() {
        // 端口没人监听 → 不可用
        assert!(!proxy_alive("http://127.0.0.1:1"));
        // 语法都能解析也不能崩
        assert!(!proxy_alive("socks5://127.0.0.1:1"));
        assert!(!proxy_alive(""));
    }

    #[test]
    fn 宿主机代理要换算成设备能访问的地址() {
        // 127.0.0.1 在设备里指的是设备自己，必须换成 10.0.2.2
        assert_eq!(device_proxy_addr("http://127.0.0.1:7897").as_deref(), Some("10.0.2.2:7897"));
        assert_eq!(device_proxy_addr("127.0.0.1:7897").as_deref(), Some("10.0.2.2:7897"));
        assert_eq!(device_proxy_addr("http://localhost:1080").as_deref(), Some("10.0.2.2:1080"));
        // 局域网地址原样保留
        assert_eq!(device_proxy_addr("http://192.168.1.5:7897").as_deref(), Some("192.168.1.5:7897"));
        // 带认证信息的 HTTP 代理应先剥离 user:pass@ 再映射
        assert_eq!(device_proxy_addr("http://alice:s3cr3t@127.0.0.1:7897").as_deref(), Some("10.0.2.2:7897"));
        // socks 不支持
        assert!(device_proxy_addr("socks5://127.0.0.1:1080").is_none());
        assert!(device_proxy_addr("http://127.0.0.1").is_none());
    }

    #[test]
    fn 自定义代理地址校验认证拼接与脱敏展示() {
        assert_eq!(normalize_proxy_url("127.0.0.1:7897").unwrap(), "http://127.0.0.1:7897");
        assert_eq!(normalize_proxy_url("socks5://127.0.0.1:20170/").unwrap(), "socks5://127.0.0.1:20170");
        assert!(normalize_proxy_url("").is_err());
        assert!(normalize_proxy_url("ftp://127.0.0.1:21").is_err());
        assert!(normalize_proxy_url("http://127.0.0.1").is_err());
        assert!(normalize_proxy_url("http://127.0.0.1:7897 extra").is_err());

        let with_auth = build_proxy_url_with_auth("socks5://127.0.0.1:20170", "bob", "p@ss:1");
        assert_eq!(with_auth, "socks5://bob:p%40ss%3A1@127.0.0.1:20170");
        assert_eq!(mask_proxy_url(&with_auth), "socks5://127.0.0.1:20170");
        assert_eq!(proxy_host_port(&with_auth).as_deref(), Some("127.0.0.1:20170"));
        assert!(!proxy_alive("socks5://bob:p%40ss%3A1@127.0.0.1:1"));
    }

    #[test]
    fn 解析系统代理设置() {
        let (p, np) = parse_win_proxy("127.0.0.1:7897", "localhost;127.*;<local>").unwrap();
        assert_eq!(p, "http://127.0.0.1:7897");
        assert_eq!(np, vec!["localhost".to_string(), "127.*".to_string()], "<local> 要丢掉");

        let (p2, _) = parse_win_proxy("http=127.0.0.1:7890;https=127.0.0.1:7891", "").unwrap();
        assert_eq!(p2, "http://127.0.0.1:7891", "优先 https");

        let (p3, _) = parse_win_proxy("socks5://127.0.0.1:1080", "").unwrap();
        assert_eq!(p3, "socks5://127.0.0.1:1080");

        assert!(parse_win_proxy("", "localhost").is_none());
        assert!(parse_win_proxy("http=;https=", "").is_none());
    }

    #[test]
    fn 诊断输出精简不影响可操作元素表() {
        let body = "开头".to_string() + &"甲".repeat(5500) + "结尾";
        let id = format!("diagnostic-{}", std::process::id());
        let (brief,full) = spill_tool_output(crate::plugin::OutputKind::Log, &body, &id);
        let path = full.unwrap();
        assert!(brief.starts_with("开头") && brief.ends_with("结尾") && brief.chars().count() < 2500);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        let _ = std::fs::remove_file(path);
        assert_eq!(spill_tool_output(crate::plugin::OutputKind::Standard, &body, &id), (body, None));
    }

    #[test]
    fn 超大结果要落盘并留首尾() {
        let big = "A".repeat(9000) + &"B".repeat(9000) + &"C".repeat(3000);
        let (repl, path) = spill_if_big(&big, "t1_2_screen");
        let p = path.expect("应当落盘");
        assert!(repl.contains("完整文件：spill/t1_2_screen.log"), "要给出取回路径");
        assert!(repl.contains("中间省略"), "要说明省略了多少");
        assert!(repl.chars().count() < big.chars().count(), "替换后必须更短");
        assert!(repl.starts_with("AAAA"), "要保留开头");
        assert!(repl.trim_end().ends_with('C'), "要保留结尾");
        let saved = std::fs::read_to_string(&p).unwrap();
        assert_eq!(saved.chars().count(), big.chars().count(), "盘上必须是全文");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn 小结果不落盘() {
        let (repl, path) = spill_if_big("short output", "x");
        assert!(path.is_none());
        assert_eq!(repl, "short output");
    }

    #[test]
    fn 读文件带行号并分页() {
        let dir = work_dir().unwrap();
        let f = dir.join("_read_test.txt");
        let body: String = (1..=50).map(|i| format!("line{i}
")).collect();
        std::fs::write(&f, body).unwrap();
        let out = read_text("_read_test.txt", 3, 5, 1).unwrap();
        assert!(out.contains("    3\tline3"), "行号要从 3 开始：{out}");
        assert!(out.contains("    7\tline7"));
        assert!(out.contains("未读完"));
        assert!(read_text("_read_test.txt", 46, 5, 1).unwrap().contains("共 50 行"));
        std::fs::write(&f, format!("{}结尾\n下一行", "字".repeat(6988))).unwrap();
        let page=read_text("_read_test.txt",1,5,1).unwrap();
        assert!(page.contains("from=1, column=6989"));
        let page=read_text("_read_test.txt",1,5,6989).unwrap();
        assert!(page.contains("结尾") && page.contains("下一行"));
        assert!(out.contains("from=8"), "要告诉下一段从哪开始");
        let _ = std::fs::remove_file(f);
    }

    #[test]
    fn 镜像候选按github判断() {
        let gh = fetch_candidates("https://github.com/a/b/releases/download/v1/x.apk");
        assert_eq!(gh.len(), 3, "github 要带两个镜像: {gh:?}");
        assert_eq!(gh[0].1, "https://github.com/a/b/releases/download/v1/x.apk", "直连优先");
        assert!(gh[1].1.starts_with("https://ghproxy.net/"));

        let raw = fetch_candidates("https://raw.githubusercontent.com/a/b/main/c.json");
        assert_eq!(raw.len(), 3);
        assert!(raw[1].1.contains("raw.githubusercontent.com"), "镜像要保留原 URL");

        let other = fetch_candidates("https://dl.hdslb.com/mobile/latest/x.apk");
        assert_eq!(other.len(), 1, "非 github 不该乱套镜像");
    }

    /// 联网测试：raw.githubusercontent 直连被拦，必须能靠镜像下下来。
    /// 用 `cargo test 能靠镜像 -- --ignored --nocapture` 单独跑。
    #[test]
    #[ignore]
    fn 能靠镜像下到被拦的github文件() {
        let msg = fetch(
            "https://raw.githubusercontent.com/microsoft/vscode/main/README.md",
            Some("mirror_probe.md"),
            None,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .expect("应该能通过镜像下载");
        assert!(msg.contains("已下载"), "{msg}");
        assert!(msg.contains("ghproxy") || msg.contains("gh-proxy"), "要说明走的哪个镜像: {msg}");
        let p = work_dir().unwrap().join("mirror_probe.md");
        assert!(std::fs::metadata(&p).map(|m| m.len() > 100).unwrap_or(false));
        let _ = std::fs::remove_file(p);
    }

    /// 联网测试：连不上的源必须**快速**失败（旧版会白等 70 秒）。
    /// `cargo test 快速失败 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn 不可达的源要快速失败() {
        let t = std::time::Instant::now();
        let e = fetch("https://apkcombo.app/douyin/com.ss.android.ugc.aweme/", None, None, &std::sync::atomic::AtomicBool::new(false))
            .expect_err("这个域名本机不可达，应当失败");
        let secs = t.elapsed().as_secs();
        println!("耗时 {secs}s：{e}");
        assert!(secs <= 15, "应当 15 秒内失败，实际 {secs}s");
        assert!(e.contains("连不上") || e.contains("HTTP"), "要有可读原因: {e}");
    }

    #[test]
    fn 命令大输出并发排空并保留首尾() {
        let cancel = AtomicBool::new(false);
        let out = run(r#"node -e "process.stdout.write('begin'+ 'a'.repeat(524288)+'end-out'); process.stderr.write('err-start'+'b'.repeat(524288)+'end-err')""#,10,&cancel).unwrap();
        assert!(out.contains("begin") && out.contains("end-out") && out.contains("err-start") && out.contains("end-err"));
        assert!(out.len() >= 2 * 524288);
        assert_eq!(drain_output(&b"a\xffb"[..]).unwrap(),"a�b");
    }

    #[test]
    fn python_utf8_host_output(){
        if background(resolve_host_program("python")).arg("-V").output().is_ok_and(|o|o.status.success()) {
            let output=run(r#"python -c "print('拾词 æ ɪkˈspləʊsɪv')""#,10,&AtomicBool::new(false)).unwrap();
            assert!(output.contains("拾词 æ ɪkˈspləʊsɪv"));
        }
    }

    #[test]
    fn 非零退出保留两路输出并返回错误() {
        let error = run(r#"node -e "console.log('before'); console.error('failed'); process.exitCode=7""#,5,&AtomicBool::new(false)).unwrap_err();
        assert!(error.contains("退出码 7") && error.contains("before") && error.contains("failed"),"{error}");
    }

    #[test]
    fn 中止运行不等待子进程自然退出() {
        let cancel = AtomicBool::new(false);
        let slow = || {
            let mut cmd=crate::host::background(resolve_host_program("node"));
            cmd.args(["-e","setTimeout(()=>{},30000)"]).stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd
        };
        let start=Instant::now();
        let err=execute_command(slow(),"node",Duration::from_secs(1),&cancel).unwrap_err();
        assert!(err.contains("超") && start.elapsed()<Duration::from_secs(10),"{err}");
        std::thread::scope(|scope|{
            scope.spawn(||{std::thread::sleep(Duration::from_millis(180));cancel.store(true,Ordering::Relaxed);});
            assert!(execute_command(slow(),"node",Duration::from_secs(5),&cancel).unwrap_err().contains("取消"));
        });
    }

    #[test]
    fn 管道超限明确标注() {
        let long="x".repeat(MAX_OUTPUT+100)+"end";
        let text=drain_output(long.as_bytes()).unwrap();
        assert!(text.contains("省略中间 103 字节") && text.ends_with("end"));
    }
}

// GUI 进程没有父控制台，后台命令不应单独弹出窗口。
pub(crate) fn background(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

// 只收管本程序启动的常驻客户端，不按名称或 PID 扫杀共享 ADB、模拟器。
type ServiceChild = std::sync::Mutex<std::process::Child>;
static SERVICES: std::sync::Mutex<Option<Vec<std::sync::Weak<ServiceChild>>>> =
    std::sync::Mutex::new(Some(Vec::new()));

pub(crate) struct Service(std::sync::Arc<ServiceChild>);

impl Service {
    pub fn own(child: std::process::Child) -> Self {
        let service = Self(std::sync::Arc::new(std::sync::Mutex::new(child)));
        let mut slots = SERVICES.lock().unwrap();
        if let Some(list) = slots.as_mut() {
            list.retain(|item| item.strong_count() > 0);
            list.push(std::sync::Arc::downgrade(&service.0));
        } else {
            service.stop();
        }
        service
    }
    fn stop(&self) {
        if let Ok(mut child) = self.0.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for Service {
    fn drop(&mut self) { self.stop(); }
}
pub(crate) fn stop_services() {
    let list = SERVICES.lock().unwrap().take().unwrap_or_default();
    for child in list.into_iter().filter_map(|item| item.upgrade()) {
        drop(Service(child));
    }
}

pub(crate) fn services_stopped() -> bool {
    SERVICES.lock().unwrap().is_none()
}

#[cfg(all(test, windows))]
#[test]
fn hidden_service_lifecycle() {
    const CHECK: &str = "QGENIE_CHECK_BACKGROUND_CHILD";
    if std::env::var_os(CHECK).is_some() {
        #[link(name = "kernel32")]
        extern "system" { fn GetConsoleWindow() -> isize; }
        assert_eq!(unsafe { GetConsoleWindow() }, 0);
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let args = ["--exact", "host::hidden_service_lifecycle"];
    let status = background(&exe).env(CHECK, "1").args(args).output().unwrap();
    assert!(status.status.success(), "{:?}", status);
    assert!(String::from_utf8_lossy(&status.stdout).contains("1 passed"));
    let status = crate::ui::Budget::default()
        .output_with_status(Command::new(&exe).env(CHECK, "1").args(args)).unwrap();
    assert!(status.status.success(), "{:?}", status);
    let guard = Service::own(background(crate::runtime::node_exe())
        .args(["-e", "setTimeout(()=>{},15000)"]).spawn().unwrap());
    let child = guard.0.clone();
    assert!(child.lock().unwrap().try_wait().unwrap().is_none());
    drop(guard);
    assert!(child.lock().unwrap().try_wait().unwrap().is_some());
}

// 拒绝执行与可修正的输入错误分开，未知策略错误默认阻断。
#[derive(Debug)]
pub enum CommandIssue {
    Denied(String),
    Invalid(String),
    Unsupported(String),
    TooLarge { bytes: usize, limit: usize },
}
impl From<CommandIssue> for String {
    fn from(issue: CommandIssue) -> Self {
        match issue {
            CommandIssue::Denied(s) | CommandIssue::Invalid(s) | CommandIssue::Unsupported(s) => s,
            CommandIssue::TooLarge { bytes, limit } =>
                format!("命令为 {bytes} 字节，单次上限 {limit} 字节（UTF-8）。请拆分为独立操作。"),
        }
    }
}
impl CommandIssue {
    pub fn feedback(self, stop: &mut Option<String>) -> String {
        use serde_json::json;
        let mut info = match &self {
            Self::Denied(s) => { *stop = Some(s.clone()); return s.clone(); }
            Self::Unsupported(_) => json!({"error":"unsupported_command"}),
            Self::Invalid(_) => json!({"error":"invalid_arguments"}),
            Self::TooLarge{bytes,limit} => json!({"error":"input_too_large","actual_bytes":bytes,"max_bytes":limit}),
        };
        info["executed"] = json!(false);
        info["recoverable"] = json!(true);
        info["message"] = json!(String::from(self));
        info.to_string()
    }
}
