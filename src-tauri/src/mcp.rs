//! MCP（Model Context Protocol）客户端：支持 stdio 本地进程与 Streamable HTTP 远程服务。
//!
//! 设计原则与本项目其余模块一致：
//!   1. **零新增依赖**：复用 `std::process::Command`、`serde_json` 与进程内共享 HTTP 连接池。
//!   2. **生命周期可控**：Windows 下子进程统一 `CREATE_NO_WINDOW` 避免弹黑窗，
//!      停服/退出时 `taskkill /F /T` 回收整棵进程树（避免 `npx` 留下孤儿 node）。
//!   3. **不污染内置工具名**：暴露给模型的工具统一命名为 `mcp__<server>__<tool>`，
//!      且严格限制在 `[a-zA-Z0-9_-]`、长度 ≤ 64，兼容 OpenAI/DeepSeek/Anthropic/Gemini。
//!   4. **安全审批默认开启**：每个 MCP 服务自带 `require_approval`（默认 true），
//!      交由 `runner::gate` 按用户风险档位把关。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_LINE_BYTES: usize = 8 << 20;
const STDERR_KEEP: usize = 40;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_CALL_TIMEOUT_SECS: u64 = 45;

fn default_true() -> bool {
    true
}

fn default_transport() -> String {
    "stdio".to_string()
}

/// 单个 MCP 服务的持久化配置（存 `data/config/mcp.json`）。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct McpServerConfig {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// `"stdio"` 或 `"http"`（Streamable HTTP）
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// stdio 模式启动命令（如 npx / uvx / node / python / 可执行路径）
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: String,
    /// http 模式端点地址（如 http://127.0.0.1:3000/mcp）
    #[serde(default)]
    pub url: String,
    /// http 模式自定义请求头（如 Authorization）
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// 调用该服务工具前是否走审批闸门（默认 true）
    #[serde(default = "default_true")]
    pub require_approval: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct McpConfigFile {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

/// 供 `runner.rs` 注入模型工具表与分发调用的标准化 MCP 工具定义。
#[derive(Clone, Debug)]
pub struct McpTool {
    pub server_id: String,
    pub server_name: String,
    pub orig_name: String,
    pub exposed_name: String,
    pub description: String,
    pub input_schema: Value,
    pub require_approval: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct McpToolView {
    pub name: String,
    pub exposed_name: String,
    pub description: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct McpServerView {
    pub config: McpServerConfig,
    /// `"connected"` | `"stopped"` | `"error"`
    pub status: String,
    pub server_info: String,
    pub tools: Vec<McpToolView>,
    pub last_error: Option<String>,
    pub stderr_tail: Vec<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct McpListResp {
    pub config_path: String,
    pub servers: Vec<McpServerView>,
}

#[derive(Serialize, Clone, Debug)]
pub struct McpImportResp {
    pub added: usize,
    pub updated: usize,
    pub servers: Vec<McpServerView>,
}

/* ================= 配置文件读写与规范化 ================= */

pub fn config_path() -> PathBuf {
    crate::paths::config().join("mcp.json")
}

pub fn config_dir() -> PathBuf {
    config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn load_config() -> McpConfigFile {
    let p = config_path();
    let raw = match std::fs::read_to_string(&p) {
        Ok(s) => s,
        Err(_) => return McpConfigFile::default(),
    };
    let mut cfg: McpConfigFile = serde_json::from_str(&raw).unwrap_or_default();
    for s in &mut cfg.servers {
        normalize_server(s);
    }
    cfg
}

pub fn save_config(cfg: &McpConfigFile) -> Result<(), String> {
    let p = config_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let body = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化 MCP 配置失败: {e}"))?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("写入 MCP 临时配置失败: {e}"))?;
    std::fs::rename(&tmp, &p).or_else(|_| {
        let _ = std::fs::remove_file(&p);
        std::fs::rename(&tmp, &p)
    }).map_err(|e| format!("保存 MCP 配置失败: {e}"))?;
    Ok(())
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if matches!(ch, '_' | '-' | '.' | ' ' | '/' | ':') {
            if !out.is_empty() && !prev_us {
                out.push('_');
                prev_us = true;
            }
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        format!("srv_{:06x}", fnv1a_32(raw.as_bytes()) & 0x00ff_ffff)
    } else {
        trimmed
    }
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// 把 `(server_id, orig_tool_name)` 转成安全且全局唯一的模型函数名：
/// `mcp__<server>__<tool>`，只含 `[a-zA-Z0-9_-]`，长度上限 64。
pub fn make_exposed_name(server_id: &str, orig_name: &str) -> String {
    let s = slugify(server_id);
    let t: String = orig_name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    let t = t.trim_matches('_');
    let t = if t.is_empty() { "tool" } else { t };
    let full = format!("mcp__{s}__{t}");
    if full.len() <= 64 {
        return full;
    }
    let sig = format!("{:06x}", fnv1a_32(format!("{server_id}\0{orig_name}").as_bytes()) & 0x00ff_ffff);
    let prefix: String = full.chars().take(57).collect();
    format!("{prefix}_{sig}")
}

/// 保证传给大模型的 JSON Schema 总是合法的 object schema（避免部分端点因缺 `properties` 报 400）。
pub fn normalize_input_schema(raw: Option<Value>) -> Value {
    let mut obj = match raw {
        Some(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    if !matches!(obj.get("type").and_then(|v| v.as_str()), Some("object")) {
        obj.insert("type".into(), json!("object"));
    }
    if !obj.get("properties").map(|v| v.is_object()).unwrap_or(false) {
        obj.insert("properties".into(), json!({}));
    }
    Value::Object(obj)
}

fn normalize_server(s: &mut McpServerConfig) {
    s.name = s.name.trim().to_string();
    s.command = s.command.trim().to_string();
    s.url = s.url.trim().to_string();
    s.cwd = s.cwd.trim().to_string();
    let tr = s.transport.trim().to_ascii_lowercase();
    s.transport = if tr == "http" || tr == "streamable-http" || tr == "streamable_http" || tr == "sse" {
        "http".into()
    } else if tr == "stdio" {
        "stdio".into()
    } else if !s.url.is_empty() && s.command.is_empty() {
        "http".into()
    } else {
        "stdio".into()
    };
    if s.name.is_empty() {
        s.name = if !s.id.trim().is_empty() {
            s.id.trim().to_string()
        } else if s.transport == "http" {
            s.url.clone()
        } else {
            s.command.clone()
        };
    }
    if s.id.trim().is_empty() {
        s.id = slugify(&s.name);
    } else {
        s.id = slugify(&s.id);
    }
}

fn validate_server(s: &McpServerConfig) -> Result<(), String> {
    if s.name.trim().is_empty() {
        return Err("MCP 服务名称不能为空".into());
    }
    match s.transport.as_str() {
        "stdio" => {
            if s.command.trim().is_empty() {
                return Err("stdio 模式必须填写启动命令（如 npx / uvx / node / python）".into());
            }
        }
        "http" => {
            let u = s.url.trim();
            let valid = reqwest::Url::parse(u).ok().is_some_and(|p| {
                matches!(p.scheme(), "http" | "https")
                    && p.has_host()
                    && p.username().is_empty()
                    && p.password().is_none()
                    && !u.chars().any(char::is_control)
            });
            if !valid {
                return Err("HTTP 模式地址必须是不含账号密码的 http:// 或 https:// 链接".into());
            }
        }
        other => return Err(format!("不支持的传输类型「{other}」（仅支持 stdio / http）")),
    }
    Ok(())
}

/// 解析标准 `mcpServers` JSON（Claude Desktop / Cursor / VS Code 格式）或 Qgenie 原生配置。
pub fn parse_import_json(raw: &str) -> Result<Vec<McpServerConfig>, String> {
    let v: Value = serde_json::from_str(raw.trim())
        .map_err(|e| format!("JSON 格式不正确：{e}"))?;
    let obj = v.as_object().ok_or("根节点必须是 JSON 对象")?;

    let mut out: Vec<McpServerConfig> = Vec::new();

    // 形式 1：{"mcpServers": { "name": { ... } }}
    if let Some(map) = obj.get("mcpServers").and_then(|x| x.as_object()) {
        for (name, spec) in map {
            out.push(parse_named_entry(name, spec)?);
        }
        return if out.is_empty() {
            Err("mcpServers 中没有任何服务配置".into())
        } else {
            Ok(out)
        };
    }

    // 形式 2：{"servers": [ { ... } ]}
    if let Some(arr) = obj.get("servers").and_then(|x| x.as_array()) {
        for item in arr {
            let mut s: McpServerConfig = serde_json::from_value(item.clone())
                .map_err(|e| format!("服务条目字段无效：{e}"))?;
            normalize_server(&mut s);
            validate_server(&s)?;
            out.push(s);
        }
        return if out.is_empty() {
            Err("servers 列表为空".into())
        } else {
            Ok(out)
        };
    }

    // 形式 3：单个服务对象 {"command": ...} 或 {"url": ...}
    if obj.contains_key("command") || obj.contains_key("url") {
        let name = obj
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("mcp-server");
        out.push(parse_named_entry(name, &v)?);
        return Ok(out);
    }

    // 形式 4：直接是 { "fs": { "command": ... }, ... } 的映射
    for (name, spec) in obj {
        if spec.is_object() {
            out.push(parse_named_entry(name, spec)?);
        }
    }
    if out.is_empty() {
        Err("未识别到 MCP 服务配置（请粘贴含 mcpServers / command / url 的 JSON）".into())
    } else {
        Ok(out)
    }
}

fn parse_named_entry(name: &str, spec: &Value) -> Result<McpServerConfig, String> {
    let m = spec
        .as_object()
        .ok_or_else(|| format!("服务「{name}」的配置必须是对象"))?;
    let command = m
        .get("command")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let url = m
        .get("url")
        .or_else(|| m.get("serverUrl"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let transport = m
        .get("transport")
        .or_else(|| m.get("type"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let args: Vec<String> = m
        .get("args")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut env = BTreeMap::new();
    if let Some(em) = m.get("env").and_then(|x| x.as_object()) {
        for (k, v) in em {
            if let Some(sv) = v.as_str() {
                env.insert(k.clone(), sv.to_string());
            } else if !v.is_null() {
                env.insert(k.clone(), v.to_string());
            }
        }
    }
    let mut headers = BTreeMap::new();
    if let Some(hm) = m.get("headers").and_then(|x| x.as_object()) {
        for (k, v) in hm {
            if let Some(sv) = v.as_str() {
                headers.insert(k.clone(), sv.to_string());
            }
        }
    }
    let cwd = m
        .get("cwd")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let disabled = m.get("disabled").and_then(|x| x.as_bool()).unwrap_or(false);
    let enabled = m
        .get("enabled")
        .and_then(|x| x.as_bool())
        .unwrap_or(!disabled);
    let require_approval = m
        .get("require_approval")
        .or_else(|| m.get("requireApproval"))
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    let display_name = m
        .get("name")
        .and_then(|x| x.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
        .to_string();

    let mut cfg = McpServerConfig {
        id: slugify(name),
        name: display_name,
        transport,
        enabled,
        command,
        args,
        env,
        cwd,
        url,
        headers,
        require_approval,
    };
    normalize_server(&mut cfg);
    validate_server(&cfg)?;
    Ok(cfg)
}

/* ================= Stdio 传输层 ================= */

use crate::platform::resolve_mcp_program as resolve_program;
use crate::platform::kill_tree as kill_process_tree;

struct StdioClient {
    pid: u32,
    child: Mutex<Child>,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    stderr_buf: Arc<Mutex<VecDeque<String>>>,
}

impl StdioClient {
    fn spawn(cfg: &McpServerConfig) -> Result<Arc<Self>, String> {
        let prog = resolve_program(&cfg.command);
        let mut cmd = crate::platform::background(&prog);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !cfg.cwd.trim().is_empty() {
            cmd.current_dir(cfg.cwd.trim());
        }
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("无法启动 MCP 进程「{}」：{e}", cfg.command))?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or("无法获取 MCP 子进程 stdin")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("无法获取 MCP 子进程 stdout")?;
        let stderr = child.stderr.take();

        let stdin_arc = Arc::new(Mutex::new(stdin));
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let stderr_buf = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_KEEP)));

        // 后台收 stderr（最多留 40 行，方便在设置页诊断启动失败原因）
        if let Some(se) = stderr {
            let buf_c = stderr_buf.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(se);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let t = line.trim().to_string();
                    line.clear();
                    if t.is_empty() {
                        continue;
                    }
                    if let Ok(mut g) = buf_c.lock() {
                        if g.len() >= STDERR_KEEP {
                            g.pop_front();
                        }
                        g.push_back(t);
                    }
                }
            });
        }

        // 后台读 stdout JSON-RPC 2.0 帧
        {
            let pending_c = pending.clone();
            let closed_c = closed.clone();
            let stdin_reply = stdin_arc.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        Ok(0) => break,
                        Ok(_) => {
                            if buf.len() > MAX_LINE_BYTES {
                                continue;
                            }
                            let line = String::from_utf8_lossy(&buf);
                            let t = line.trim();
                            if t.is_empty() || !t.starts_with('{') {
                                // 某些服务器启动时会在 stdout 打印非 JSON 提示，静默跳过
                                continue;
                            }
                            let Ok(msg) = serde_json::from_str::<Value>(t) else {
                                continue;
                            };
                            let has_method = msg.get("method").and_then(|v| v.as_str());
                            let id_val = msg.get("id");
                            // 服务器发来的 ping 请求：立刻回空对象避免超时断连
                            if let (Some("ping"), Some(id)) = (has_method, id_val) {
                                let pong = json!({"jsonrpc": "2.0", "id": id, "result": {}});
                                if let Ok(mut w) = stdin_reply.lock() {
                                    let _ = writeln!(w, "{pong}");
                                    let _ = w.flush();
                                }
                                continue;
                            }
                            if let Some(id_num) = id_val.and_then(|v| v.as_u64()) {
                                if has_method.is_some() {
                                    // 未知 server->client 请求，回方法不支持
                                    let err_resp = json!({
                                        "jsonrpc": "2.0",
                                        "id": id_num,
                                        "error": {"code": -32601, "message": "Method not supported by client"}
                                    });
                                    if let Ok(mut w) = stdin_reply.lock() {
                                        let _ = writeln!(w, "{err_resp}");
                                        let _ = w.flush();
                                    }
                                    continue;
                                }
                                let tx = pending_c.lock().ok().and_then(|mut m| m.remove(&id_num));
                                if let Some(tx) = tx {
                                    if let Some(err) = msg.get("error") {
                                        let emsg = err
                                            .get("message")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("MCP 服务返回错误");
                                        let _ = tx.send(Err(emsg.to_string()));
                                    } else {
                                        let res = msg.get("result").cloned().unwrap_or(Value::Null);
                                        let _ = tx.send(Ok(res));
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                closed_c.store(true, Ordering::Relaxed);
                if let Ok(mut m) = pending_c.lock() {
                    for (_, tx) in m.drain() {
                        let _ = tx.send(Err("MCP 服务进程已退出".into()));
                    }
                }
            });
        }

        Ok(Arc::new(StdioClient {
            pid,
            child: Mutex::new(child),
            stdin: stdin_arc,
            pending,
            next_id: AtomicU64::new(1),
            closed,
            stderr_buf,
        }))
    }

    fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::Relaxed)
    }

    fn stderr_lines(&self) -> Vec<String> {
        self.stderr_buf
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn send_raw(&self, payload: &Value) -> Result<(), String> {
        if !self.is_alive() {
            return Err("MCP 服务进程已断开".into());
        }
        let mut w = self.stdin.lock().map_err(|_| "MCP stdin 锁异常".to_string())?;
        let mut line = payload.to_string();
        line.push('\n');
        w.write_all(line.as_bytes())
            .and_then(|_| w.flush())
            .map_err(|e| format!("写入 MCP 进程失败：{e}"))
    }

    fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.send_raw(&msg)
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        if let Ok(mut m) = self.pending.lock() {
            m.insert(id, tx);
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(e) = self.send_raw(&req) {
            if let Ok(mut m) = self.pending.lock() {
                m.remove(&id);
            }
            return Err(e);
        }

        let deadline = Instant::now() + timeout;
        loop {
            if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                if let Ok(mut m) = self.pending.lock() {
                    m.remove(&id);
                }
                return Err("调用已被用户取消".into());
            }
            let now = Instant::now();
            if now >= deadline {
                if let Ok(mut m) = self.pending.lock() {
                    m.remove(&id);
                }
                let tail = self.stderr_lines();
                let hint = tail.last().map(|l| format!("（stderr: {l}）")).unwrap_or_default();
                return Err(format!("MCP 请求 `{method}` 超时（{}s）{hint}", timeout.as_secs()));
            }
            let slice = (deadline - now).min(Duration::from_millis(150));
            match rx.recv_timeout(slice) {
                Ok(res) => return res,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let tail = self.stderr_lines();
                    let hint = tail.last().map(|l| format!("（stderr: {l}）")).unwrap_or_default();
                    return Err(format!("MCP 服务意外断开{hint}"));
                }
            }
        }
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Relaxed);
        kill_process_tree(self.pid);
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/* ================= Streamable HTTP 传输层 ================= */

const MAX_HTTP_BODY_BYTES: usize = 16 << 20;

struct HttpClient {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

fn has_conflicting_rpc_fields(obj: &serde_json::Map<String, Value>) -> bool {
    !obj.contains_key("method") && obj.contains_key("result") && obj.contains_key("error")
}

fn is_matching_rpc_response(v: &Value, expect_id: Option<u64>) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    if obj.contains_key("method") || obj.contains_key("result") == obj.contains_key("error") {
        return false;
    }
    match expect_id {
        Some(want) => obj.get("id").and_then(Value::as_u64) == Some(want),
        None => true,
    }
}

fn sanitize_rpc_error(raw: &str) -> String {
    let mut out = Vec::new();
    let mut redact_next = false;
    for tok in raw.split_whitespace() {
        if redact_next {
            out.push("[已脱敏]".to_string());
            redact_next = false;
            continue;
        }
        if tok.eq_ignore_ascii_case("bearer") || tok.eq_ignore_ascii_case("basic") {
            out.push(tok.to_string());
            redact_next = true;
            continue;
        }
        if tok.starts_with("http://") || tok.starts_with("https://") {
            let clean = reqwest::Url::parse(tok)
                .ok()
                .map(|u| format!("{}{}", u.origin().ascii_serialization(), u.path()))
                .unwrap_or_else(|| "[URL]".into());
            out.push(clean);
        } else {
            out.push(tok.to_string());
        }
    }
    out.join(" ").chars().take(240).collect()
}

fn http_status_hint(code: u16) -> &'static str {
    match code {
        401 | 403 => "认证失败或拒绝访问",
        404 | 410 => "端点不存在",
        407 => "代理需要认证",
        429 => "请求过于频繁",
        500..=599 => "服务端异常",
        _ => "请求被拒绝",
    }
}

/// 单一增量 SSE 解析器：逐字节消费网络分块，兼容跨块 UTF-8、`\r\n`/`\n`/`\r` 混合换行及多行 `data:`，
/// 仅在完整事件边界严格匹配目标 JSON-RPC `id` 与 `result`/`error` 时尽早返回。
struct SseDecoder {
    expect_id: Option<u64>,
    total_bytes: usize,
    max_bytes: usize,
    first_line: bool,
    prev_cr: bool,
    line_buf: Vec<u8>,
    data_buf: String,
    has_data: bool,
}

impl SseDecoder {
    fn new(expect_id: Option<u64>, max_bytes: usize) -> Self {
        Self {
            expect_id,
            total_bytes: 0,
            max_bytes,
            first_line: true,
            prev_cr: false,
            line_buf: Vec::new(),
            data_buf: String::new(),
            has_data: false,
        }
    }

    fn flush_event(&mut self) -> Result<Option<Value>, String> {
        if !self.has_data {
            return Ok(None);
        }
        self.has_data = false;
        let raw = std::mem::take(&mut self.data_buf);
        let trimmed = raw.trim();
        if !trimmed.starts_with('{') {
            return Ok(None);
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return Ok(None);
        };
        if let Some(obj) = v.as_object() {
            let id_matches = match self.expect_id {
                Some(want) => obj.get("id").and_then(Value::as_u64) == Some(want),
                None => true,
            };
            if id_matches && has_conflicting_rpc_fields(obj) {
                return Err("MCP 响应同时包含 JSON-RPC result 与 error".into());
            }
        }
        Ok(is_matching_rpc_response(&v, self.expect_id).then_some(v))
    }

    fn process_line(&mut self) -> Result<Option<Value>, String> {
        let raw = std::mem::take(&mut self.line_buf);
        let mut line = std::str::from_utf8(&raw)
            .map_err(|_| "MCP SSE 响应包含无效的 UTF-8 文本".to_string())?;
        if self.first_line {
            self.first_line = false;
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if line.is_empty() {
            return self.flush_event();
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "data" {
            if self.has_data {
                self.data_buf.push('\n');
            }
            self.data_buf.push_str(value);
            self.has_data = true;
        }
        Ok(None)
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<Option<Value>, String> {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.total_bytes > self.max_bytes {
            return Err("MCP HTTP 响应超过 16 MiB 上限".into());
        }
        for &b in chunk {
            if self.prev_cr {
                self.prev_cr = false;
                if b == b'\n' {
                    continue;
                }
            }
            if b == b'\r' {
                self.prev_cr = true;
                if let Some(hit) = self.process_line()? {
                    return Ok(Some(hit));
                }
            } else if b == b'\n' {
                if let Some(hit) = self.process_line()? {
                    return Ok(Some(hit));
                }
            } else {
                self.line_buf.push(b);
            }
        }
        Ok(None)
    }

    fn finish(mut self) -> Result<Value, String> {
        if !self.line_buf.is_empty() {
            if let Some(hit) = self.process_line()? {
                return Ok(hit);
            }
        }
        if let Some(hit) = self.flush_event()? {
            return Ok(hit);
        }
        Err("未能从 MCP HTTP 响应中解析出匹配的 JSON-RPC 结果".into())
    }
}

impl HttpClient {
    fn new(cfg: &McpServerConfig) -> Self {
        HttpClient {
            url: cfg.url.trim().to_string(),
            headers: cfg.headers.clone(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    fn post_rpc(
        &self,
        body: &Value,
        expect_id: Option<u64>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Value>, String> {
        self.post_rpc_with_route(body, expect_id, timeout, cancel, crate::http::web_route())
    }

    fn post_rpc_with_route(
        &self,
        body: &Value,
        expect_id: Option<u64>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
        route: crate::http::Route,
    ) -> Result<Option<Value>, String> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("调用已被用户取消".into());
        }
        let parsed =
            reqwest::Url::parse(&self.url).map_err(|_| "MCP HTTP 地址无效".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.has_host()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || self.url.chars().any(char::is_control)
        {
            return Err("MCP HTTP 仅支持不含账号密码的 HTTP(S) 地址".into());
        }
        for (k, v) in &self.headers {
            if k.chars().any(char::is_control) || v.chars().any(char::is_control) {
                return Err("MCP HTTP 请求头包含非法控制字符".into());
            }
        }
        let shown = format!("{}{}", parsed.origin().ascii_serialization(), parsed.path());
        let shown_bg = shown.clone();
        let payload_bytes = body.to_string().into_bytes();
        let sid = self.session_id.lock().ok().and_then(|g| g.clone());
        let headers = self.headers.clone();

        let (tx, rx) = mpsc::sync_channel(1);
        let _pending = crate::http::Pending(crate::http::spawn(async move {
            let shown = shown_bg;
            let res: Result<(Option<String>, Option<Value>), String> = async {
                let mut active_route = route;
                let mut resp = loop {
                    let client = crate::http::mcp_client(&parsed, &headers, active_route.clone())?;
                    let mut req = client
                        .post(parsed.clone())
                        .timeout(timeout)
                        .header("Content-Type", "application/json")
                        .header("Accept", "application/json, text/event-stream");
                    if let Some(sid) = sid.as_deref() {
                        req = req.header("Mcp-Session-Id", sid);
                    }
                    for (k, v) in &headers {
                        let name = k.trim();
                        if !name.is_empty() {
                            req = req.header(name, v.trim());
                        }
                    }
                    match req.body(payload_bytes.clone()).send().await {
                        Ok(r) => break r,
                        Err(e) => {
                            if e.is_connect() && active_route.take().is_some() {
                                continue;
                            }
                            let e = e.without_url();
                            let reason = match crate::http::classify(&e) {
                                crate::http::NetError::Timeout => "连接或请求超时",
                                crate::http::NetError::Dns => "域名解析失败",
                                crate::http::NetError::Certificate
                                | crate::http::NetError::Tls => "TLS 握手或证书校验失败",
                                crate::http::NetError::ProxyAuth => "代理认证失败",
                                crate::http::NetError::Invalid => "请求头或参数无效",
                                _ => "连接失败",
                            };
                            return Err(format!("无法连接 MCP HTTP 端点（{shown}）：{reason}"));
                        }
                    }
                };

                let code = resp.status().as_u16();
                if !(200..300).contains(&code) {
                    return Err(format!("MCP HTTP 返回 {code}（{}）", http_status_hint(code)));
                }

                let next_sid = match resp.headers().get("mcp-session-id") {
                    Some(raw) => {
                        let s = raw
                            .to_str()
                            .ok()
                            .map(str::trim)
                            .filter(|s| {
                                !s.is_empty()
                                    && s.len() <= 256
                                    && s.bytes().all(|b| b.is_ascii_graphic())
                            })
                            .ok_or_else(|| "MCP HTTP 响应 Mcp-Session-Id 头格式无效".to_string())?;
                        Some(s.to_owned())
                    }
                    None => None,
                };

                // JSON-RPC 通知无需响应体，且绝不允许凭未带请求校验的通知响应替换会话 ID
                let Some(want_id) = expect_id else {
                    return Ok((None, None));
                };

                if resp
                    .content_length()
                    .is_some_and(|n| n > MAX_HTTP_BODY_BYTES as u64)
                {
                    return Err("MCP HTTP 响应超过 16 MiB 上限".into());
                }
                let mime = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();

                let read_err = |e: reqwest::Error| {
                    let e = e.without_url();
                    if e.is_timeout() {
                        format!("MCP HTTP 响应超时（{shown}）")
                    } else {
                        format!("MCP HTTP 响应传输中断（{shown}）")
                    }
                };

                let msg = if mime == "text/event-stream" {
                    let mut sse = SseDecoder::new(Some(want_id), MAX_HTTP_BODY_BYTES);
                    let mut matched = None;
                    while let Some(chunk) = resp.chunk().await.map_err(read_err)? {
                        if let Some(hit) = sse.feed(&chunk)? {
                            matched = Some(hit);
                            break;
                        }
                    }
                    match matched {
                        Some(hit) => hit,
                        None => sse.finish()?,
                    }
                } else if mime == "application/json" || mime.ends_with("+json") {
                    let mut buf = Vec::new();
                    while let Some(chunk) = resp.chunk().await.map_err(read_err)? {
                        if buf.len() + chunk.len() > MAX_HTTP_BODY_BYTES {
                            return Err("MCP HTTP 响应超过 16 MiB 上限".into());
                        }
                        buf.extend_from_slice(&chunk);
                    }
                    let payload = String::from_utf8(buf)
                        .map_err(|_| "MCP HTTP 响应不是有效 UTF-8 文本".to_string())?;
                    if payload.trim().is_empty() {
                        return Err("MCP HTTP 请求返回空响应".into());
                    }
                    parse_http_jsonrpc_body(&payload, Some(want_id))?
                } else {
                    return Err("MCP HTTP 响应缺少有效的 JSON 或 SSE Content-Type".into());
                };

                if let Some(err) = msg.get("error") {
                    let emsg = err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(sanitize_rpc_error)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "MCP HTTP 服务返回错误".into());
                    return Err(emsg);
                }
                let result = msg
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "MCP 响应缺少 JSON-RPC result".to_string())?;
                Ok((next_sid, Some(result)))
            }
            .await;
            let _ = tx.send(res);
        }));

        let deadline = Instant::now() + timeout;
        let (next_sid, result) = crate::http::blocking_wait(|| loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("调用已被用户取消".into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("MCP 请求超时（{}s）", timeout.as_secs().max(1)));
            }
            let slice = (deadline - now).min(Duration::from_millis(40));
            match rx.recv_timeout(slice.max(Duration::from_millis(1))) {
                Ok(done) => return done,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("MCP HTTP 请求异常中断（{shown}）"));
                }
            }
        })?;

        if let Some(sid) = next_sid {
            if let Ok(mut g) = self.session_id.lock() {
                *g = Some(sid);
            }
        }
        Ok(result)
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.post_rpc(&req, Some(id), timeout, cancel)?
            .ok_or_else(|| format!("MCP HTTP 请求 `{method}` 返回空响应"))
    }

    fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            msg["params"] = p;
        }
        let _ = self.post_rpc(&msg, None, Duration::from_secs(10), None)?;
        Ok(())
    }
}

/// 同时兼容 Streamable HTTP 直接返回 `application/json` 以及 `text/event-stream` SSE 事件流，
/// 所有路径均严格要求匹配 `expect_id` 且互斥包含 `result` 或 `error`。
pub fn parse_http_jsonrpc_body(body: &str, expect_id: Option<u64>) -> Result<Value, String> {
    let trimmed = body.trim().trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') {
        let v = serde_json::from_str::<Value>(trimmed)
            .map_err(|_| "MCP 响应不是合法 JSON".to_string())?;
        if v.as_object().is_some_and(has_conflicting_rpc_fields) {
            return Err("MCP 响应同时包含 JSON-RPC result 与 error".into());
        }
        return if is_matching_rpc_response(&v, expect_id) {
            Ok(v)
        } else {
            Err("MCP 响应缺少匹配的 JSON-RPC 请求 ID 或结果".into())
        };
    }
    let mut sse = SseDecoder::new(expect_id, MAX_HTTP_BODY_BYTES);
    if let Some(hit) = sse.feed(body.as_bytes())? {
        return Ok(hit);
    }
    sse.finish()
}

/* ================= 连接管理与工具调用 ================= */

enum Transport {
    Stdio(Arc<StdioClient>),
    Http(Arc<HttpClient>),
}

impl Transport {
    fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        match self {
            Transport::Stdio(c) => c.request(method, params, timeout, cancel),
            Transport::Http(c) => c.request(method, params, timeout.max(Duration::from_secs(5)), cancel),
        }
    }

    fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        match self {
            Transport::Stdio(c) => c.notify(method, params),
            Transport::Http(c) => c.notify(method, params),
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Transport::Stdio(c) => c.is_alive(),
            Transport::Http(_) => true,
        }
    }

    fn stderr_lines(&self) -> Vec<String> {
        match self {
            Transport::Stdio(c) => c.stderr_lines(),
            Transport::Http(_) => Vec::new(),
        }
    }

    fn shutdown(&self) {
        if let Transport::Stdio(c) = self {
            c.shutdown();
        }
    }
}

struct LiveServer {
    config: McpServerConfig,
    transport: Transport,
    server_info: String,
    tools: Vec<McpTool>,
}

#[derive(Clone, Debug, Default)]
struct ErrorState {
    message: String,
    stderr_tail: Vec<String>,
}

struct McpManager {
    live: Mutex<HashMap<String, Arc<LiveServer>>>,
    errors: Mutex<HashMap<String, ErrorState>>,
}

static MANAGER: LazyLock<McpManager> = LazyLock::new(|| McpManager {
    live: Mutex::new(HashMap::new()),
    errors: Mutex::new(HashMap::new()),
});

/// 执行标准 MCP 握手 + 工具发现：`initialize` -> `notifications/initialized` -> `tools/list`。
fn connect_live(cfg: &McpServerConfig) -> Result<Arc<LiveServer>, ErrorState> {
    let transport = match cfg.transport.as_str() {
        "stdio" => {
            let cli = StdioClient::spawn(cfg).map_err(|e| ErrorState {
                message: e,
                stderr_tail: Vec::new(),
            })?;
            Transport::Stdio(cli)
        }
        "http" => Transport::Http(Arc::new(HttpClient::new(cfg))),
        other => {
            return Err(ErrorState {
                message: format!("不支持的传输类型：{other}"),
                stderr_tail: Vec::new(),
            })
        }
    };

    let init_params = json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": "Qgenie", "version": env!("CARGO_PKG_VERSION") }
    });
    let init_res = match transport.request("initialize", init_params, HANDSHAKE_TIMEOUT, None) {
        Ok(v) => v,
        Err(e) => {
            let tail = transport.stderr_lines();
            transport.shutdown();
            return Err(ErrorState {
                message: format!("握手失败：{e}"),
                stderr_tail: tail,
            });
        }
    };

    let srv_name = init_res
        .pointer("/serverInfo/name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let srv_ver = init_res
        .pointer("/serverInfo/version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let server_info = match (srv_name.is_empty(), srv_ver.is_empty()) {
        (false, false) => format!("{srv_name} {srv_ver}"),
        (false, true) => srv_name.to_string(),
        _ => String::new(),
    };

    let _ = transport.notify("notifications/initialized", None);

    // 发现工具（支持 cursor 分页，最多 10 页防死循环）
    let mut tools: Vec<McpTool> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let list_res = match transport.request("tools/list", params, HANDSHAKE_TIMEOUT, None) {
            Ok(v) => v,
            Err(e) => {
                // 部分纯 resource/prompt MCP 服务不实现 tools/list（返回 Method not found）
                if e.to_ascii_lowercase().contains("method not found") {
                    break;
                }
                let tail = transport.stderr_lines();
                transport.shutdown();
                return Err(ErrorState {
                    message: format!("拉取工具清单失败：{e}"),
                    stderr_tail: tail,
                });
            }
        };
        if let Some(arr) = list_res.get("tools").and_then(|v| v.as_array()) {
            for item in arr {
                let orig = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if orig.is_empty() {
                    continue;
                }
                let desc = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let schema = normalize_input_schema(item.get("inputSchema").cloned());
                tools.push(McpTool {
                    server_id: cfg.id.clone(),
                    server_name: cfg.name.clone(),
                    orig_name: orig.to_string(),
                    exposed_name: make_exposed_name(&cfg.id, orig),
                    description: desc,
                    input_schema: schema,
                    require_approval: cfg.require_approval,
                });
            }
        }
        cursor = list_res
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if cursor.is_none() {
            break;
        }
    }

    tools.sort_by(|a, b| a.orig_name.cmp(&b.orig_name));

    Ok(Arc::new(LiveServer {
        config: cfg.clone(),
        transport,
        server_info,
        tools,
    }))
}

pub fn disconnect_server(id: &str) {
    let old = MANAGER.live.lock().ok().and_then(|mut g| g.remove(id));
    if let Some(s) = old {
        s.transport.shutdown();
    }
    if let Ok(mut e) = MANAGER.errors.lock() {
        e.remove(id);
    }
}

pub fn connect_server(cfg: &McpServerConfig) -> Result<(), String> {
    disconnect_server(&cfg.id);
    if !cfg.enabled {
        return Ok(());
    }
    match connect_live(cfg) {
        Ok(live) => {
            if let Ok(mut g) = MANAGER.live.lock() {
                g.insert(cfg.id.clone(), live);
            }
            Ok(())
        }
        Err(err) => {
            let msg = err.message.clone();
            if let Ok(mut e) = MANAGER.errors.lock() {
                e.insert(cfg.id.clone(), err);
            }
            Err(msg)
        }
    }
}

/// 应用启动时在后台拉起所有已启用的 MCP 服务（绝不阻塞主窗口现身）。
pub fn init_on_startup() {
    std::thread::spawn(|| {
        let cfg = load_config();
        for s in cfg.servers {
            if s.enabled {
                if let Err(e) = connect_server(&s) {
                    eprintln!("[mcp] 启动服务「{}」失败：{e}", s.name);
                }
            }
        }
    });
}

/// 应用退出时优雅收尾所有 MCP 子进程树。
pub fn stop_all() {
    let all: Vec<Arc<LiveServer>> = MANAGER
        .live
        .lock()
        .map(|mut g| g.drain().map(|(_, v)| v).collect())
        .unwrap_or_default();
    for s in all {
        s.transport.shutdown();
    }
}

/// 返回所有已连接 MCP 服务的工具清单（按 server_id + tool_name 稳定排序）。
pub fn active_tools() -> Vec<McpTool> {
    let mut out = Vec::new();
    if let Ok(g) = MANAGER.live.lock() {
        for srv in g.values() {
            if srv.transport.is_alive() {
                out.extend(srv.tools.iter().cloned());
            }
        }
    }
    out.sort_by(|a, b| a.exposed_name.cmp(&b.exposed_name));
    out
}

pub fn find_tool(exposed_name: &str) -> Option<McpTool> {
    if let Ok(g) = MANAGER.live.lock() {
        for srv in g.values() {
            if !srv.transport.is_alive() {
                continue;
            }
            if let Some(t) = srv.tools.iter().find(|t| t.exposed_name == exposed_name) {
                return Some(t.clone());
            }
        }
    }
    None
}

/// 给 `build_context_note` 用的简明 MCP 摘要；没有连接服务时返回空串（零 token 开销）。
pub fn context_summary() -> String {
    let mut rows: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(g) = MANAGER.live.lock() {
        for srv in g.values() {
            if !srv.transport.is_alive() || srv.tools.is_empty() {
                continue;
            }
            let names: Vec<String> = srv
                .tools
                .iter()
                .take(8)
                .map(|t| t.exposed_name.clone())
                .collect();
            let extra = if srv.tools.len() > 8 {
                format!(" 等共 {} 个工具", srv.tools.len())
            } else {
                format!("（{} 个工具）", srv.tools.len())
            };
            rows.push((srv.config.name.clone(), vec![format!("{}{extra}", names.join(", "))]));
        }
    }
    if rows.is_empty() {
        return String::new();
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from("【已连接的 MCP 扩展服务】\n");
    for (name, desc) in rows {
        out.push_str(&format!("- {name}：{}\n", desc.join("")));
    }
    out
}

/// 把 MCP `tools/call` 的 `result` 格式化为可读文本返回给大模型。
pub fn format_call_result(res: &Value) -> Result<String, String> {
    let is_err = res
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut parts: Vec<String> = Vec::new();
    if let Some(arr) = res.get("content").and_then(|v| v.as_array()) {
        for item in arr {
            let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                "image" => {
                    let mime = item.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image");
                    let len = item.get("data").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0);
                    parts.push(format!("[图片 {mime}，base64 {len} 字符]"));
                }
                "audio" => {
                    let mime = item.get("mimeType").and_then(|v| v.as_str()).unwrap_or("audio");
                    parts.push(format!("[音频 {mime}]"));
                }
                "resource" => {
                    if let Some(r) = item.get("resource") {
                        let uri = r.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                        if let Some(t) = r.get("text").and_then(|v| v.as_str()) {
                            if uri.is_empty() {
                                parts.push(t.to_string());
                            } else {
                                parts.push(format!("[资源 {uri}]\n{t}"));
                            }
                        } else if !uri.is_empty() {
                            parts.push(format!("[二进制资源 {uri}]"));
                        }
                    }
                }
                _ => {
                    parts.push(item.to_string());
                }
            }
        }
    } else if let Some(sc) = res.get("structuredContent") {
        parts.push(serde_json::to_string_pretty(sc).unwrap_or_else(|_| sc.to_string()));
    } else if !res.is_null() {
        parts.push(res.to_string());
    }

    let body = parts.join("\n").trim().to_string();
    let text = if body.is_empty() {
        "（MCP 工具执行成功，无文本输出）".to_string()
    } else {
        body
    };
    if is_err {
        Err(text)
    } else {
        Ok(text)
    }
}

/// 调用某个 MCP 服务上的工具（若 stdio 进程中途异常退出，自动重连一次再调用）。
pub fn call_tool(
    server_id: &str,
    orig_name: &str,
    args: &Value,
    timeout_secs: u64,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let mut srv = MANAGER
        .live
        .lock()
        .ok()
        .and_then(|g| g.get(server_id).cloned());

    let need_reconnect = srv.as_ref().map(|s| !s.transport.is_alive()).unwrap_or(true);
    if need_reconnect {
        let cfg = load_config()
            .servers
            .into_iter()
            .find(|s| s.id == server_id && s.enabled)
            .ok_or_else(|| format!("MCP 服务「{server_id}」未启用或不存在"))?;
        connect_server(&cfg)?;
        srv = MANAGER
            .live
            .lock()
            .ok()
            .and_then(|g| g.get(server_id).cloned());
    }

    let srv = srv.ok_or_else(|| format!("MCP 服务「{server_id}」未连接"))?;
    let arguments = if args.is_object() {
        args.clone()
    } else {
        json!({})
    };
    let timeout = Duration::from_secs(timeout_secs.clamp(10, 180).max(DEFAULT_CALL_TIMEOUT_SECS));
    let res = srv.transport.request(
        "tools/call",
        json!({ "name": orig_name, "arguments": arguments }),
        timeout,
        Some(cancel),
    )?;
    format_call_result(&res)
}

/* ================= 给前端设置页的高层命令接口 ================= */

fn view_for(cfg: &McpServerConfig) -> McpServerView {
    let live = MANAGER
        .live
        .lock()
        .ok()
        .and_then(|g| g.get(&cfg.id).cloned());
    let err = MANAGER
        .errors
        .lock()
        .ok()
        .and_then(|g| g.get(&cfg.id).cloned());

    if let Some(s) = live {
        if s.transport.is_alive() {
            return McpServerView {
                config: cfg.clone(),
                status: "connected".into(),
                server_info: s.server_info.clone(),
                tools: s
                    .tools
                    .iter()
                    .map(|t| McpToolView {
                        name: t.orig_name.clone(),
                        exposed_name: t.exposed_name.clone(),
                        description: t.description.clone(),
                    })
                    .collect(),
                last_error: None,
                stderr_tail: s.transport.stderr_lines(),
            };
        }
    }

    if !cfg.enabled {
        return McpServerView {
            config: cfg.clone(),
            status: "stopped".into(),
            server_info: String::new(),
            tools: Vec::new(),
            last_error: None,
            stderr_tail: Vec::new(),
        };
    }

    if let Some(e) = err {
        return McpServerView {
            config: cfg.clone(),
            status: "error".into(),
            server_info: String::new(),
            tools: Vec::new(),
            last_error: Some(e.message),
            stderr_tail: e.stderr_tail,
        };
    }

    McpServerView {
        config: cfg.clone(),
        status: "stopped".into(),
        server_info: String::new(),
        tools: Vec::new(),
        last_error: Some("尚未连接，点击「重连」立即握手".into()),
        stderr_tail: Vec::new(),
    }
}

pub fn list_servers() -> McpListResp {
    let cfg = load_config();
    let servers = cfg.servers.iter().map(view_for).collect();
    McpListResp {
        config_path: config_path().to_string_lossy().to_string(),
        servers,
    }
}

pub fn save_server(mut server: McpServerConfig) -> Result<McpServerView, String> {
    normalize_server(&mut server);
    validate_server(&server)?;
    let mut cfg = load_config();
    if let Some(slot) = cfg.servers.iter_mut().find(|s| s.id == server.id) {
        *slot = server.clone();
    } else {
        cfg.servers.push(server.clone());
    }
    save_config(&cfg)?;
    // 尝试连接：即使握手失败，配置也已保存，并在视图里带回具体报错与 stderr 便于排查
    let _ = connect_server(&server);
    Ok(view_for(&server))
}

pub fn delete_server(id: &str) -> Result<(), String> {
    let mut cfg = load_config();
    let before = cfg.servers.len();
    cfg.servers.retain(|s| s.id != id);
    if cfg.servers.len() == before {
        return Err(format!("找不到 MCP 服务：{id}"));
    }
    disconnect_server(id);
    save_config(&cfg)
}

pub fn set_enabled(id: &str, enabled: bool) -> Result<McpServerView, String> {
    let mut cfg = load_config();
    let srv = cfg
        .servers
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("找不到 MCP 服务：{id}"))?;
    srv.enabled = enabled;
    let target = srv.clone();
    save_config(&cfg)?;
    if enabled {
        let _ = connect_server(&target);
    } else {
        disconnect_server(id);
    }
    Ok(view_for(&target))
}

pub fn reconnect_server(id: &str) -> Result<McpServerView, String> {
    let cfg = load_config();
    let target = cfg
        .servers
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("找不到 MCP 服务：{id}"))?;
    if target.enabled {
        let _ = connect_server(&target);
    } else {
        disconnect_server(id);
    }
    Ok(view_for(&target))
}

pub fn import_json(raw: &str) -> Result<McpImportResp, String> {
    let incoming = parse_import_json(raw)?;
    let mut cfg = load_config();
    let mut added = 0usize;
    let mut updated = 0usize;

    for srv in &incoming {
        if let Some(slot) = cfg.servers.iter_mut().find(|s| s.id == srv.id) {
            *slot = srv.clone();
            updated += 1;
        } else {
            cfg.servers.push(srv.clone());
            added += 1;
        }
    }
    save_config(&cfg)?;

    for srv in &incoming {
        if srv.enabled {
            let _ = connect_server(srv);
        } else {
            disconnect_server(&srv.id);
        }
    }

    let servers = cfg.servers.iter().map(view_for).collect();
    Ok(McpImportResp {
        added,
        updated,
        servers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 暴露工具名清洗与长度上限() {
        assert_eq!(
            make_exposed_name("my-fs", "read_file"),
            "mcp__my_fs__read_file"
        );
        let long_a = make_exposed_name(
            "very_long_enterprise_mcp_server_name",
            "extremely_verbose_tool_identifier_with_lots_of_characters_a",
        );
        let long_b = make_exposed_name(
            "very_long_enterprise_mcp_server_name",
            "extremely_verbose_tool_identifier_with_lots_of_characters_b",
        );
        assert!(long_a.len() <= 64, "len={}", long_a.len());
        assert!(long_b.len() <= 64, "len={}", long_b.len());
        assert_ne!(long_a, long_b, "截断后必须带哈希防碰撞");
        assert!(long_a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    }

    #[test]
    fn 导入标准mcpservers格式兼容stdio与http() {
        let raw = r#"{
            "mcpServers": {
                "filesystem": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-filesystem", "D:/work"],
                    "env": { "DEBUG": "1" }
                },
                "remote-docs": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Bearer secret" },
                    "requireApproval": false
                }
            }
        }"#;
        let list = parse_import_json(raw).expect("应成功解析 mcpServers");
        assert_eq!(list.len(), 2);
        let fs = list.iter().find(|s| s.id == "filesystem").unwrap();
        assert_eq!(fs.transport, "stdio");
        assert_eq!(fs.command, "npx");
        assert_eq!(fs.args.len(), 3);
        assert_eq!(fs.env.get("DEBUG").map(|s| s.as_str()), Some("1"));
        assert!(fs.require_approval);

        let rd = list.iter().find(|s| s.id == "remote_docs").unwrap();
        assert_eq!(rd.transport, "http");
        assert_eq!(rd.url, "https://mcp.example.com/mcp");
        assert_eq!(
            rd.headers.get("Authorization").map(|s| s.as_str()),
            Some("Bearer secret")
        );
        assert!(!rd.require_approval);
    }

    #[test]
    fn schema归一化补齐缺失properties() {
        let s = normalize_input_schema(Some(json!({ "type": "object" })));
        assert_eq!(s["type"], "object");
        assert!(s["properties"].is_object());

        let empty = normalize_input_schema(None);
        assert_eq!(empty["type"], "object");
        assert!(empty["properties"].is_object());
    }

    #[test]
    fn 解析streamable_http的json与sse响应() {
        let direct = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#;
        let v1 = parse_http_jsonrpc_body(direct, Some(2)).unwrap();
        assert!(v1["result"]["tools"].is_array());

        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n\n";
        let v2 = parse_http_jsonrpc_body(sse, Some(7)).unwrap();
        assert_eq!(v2["id"], 7);
        assert_eq!(v2["result"]["content"][0]["text"], "ok");
    }

    #[test]
    fn 格式化tools_call内容与错误标记() {
        let ok = format_call_result(&json!({
            "content": [
                { "type": "text", "text": "hello" },
                { "type": "resource", "resource": { "uri": "file:///a.txt", "text": "body" } }
            ]
        }))
        .unwrap();
        assert!(ok.contains("hello"));
        assert!(ok.contains("[资源 file:///a.txt]"));
        assert!(ok.contains("body"));

        let err = format_call_result(&json!({
            "isError": true,
            "content": [{ "type": "text", "text": "permission denied" }]
        }))
        .unwrap_err();
        assert_eq!(err, "permission denied");
    }

    #[test]
    fn 真实stdio_mcp握手列工具并调用() {
        // 如果测试环境未装 node 则跳过，避免在纯 Rust 无 node CI 里误报
        if crate::host::background("node").arg("-v").output().is_err() {
            return;
        }
        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0', id: msg.id,
      result: { protocolVersion: '2024-11-05', capabilities: { tools: {} }, serverInfo: { name: 'mock-mcp', version: '1.0.0' } }
    }) + '\n');
  } else if (msg.method === 'tools/list') {
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0', id: msg.id,
      result: { tools: [{ name: 'echo_sum', description: 'Add two numbers', inputSchema: { type: 'object', properties: { a: { type: 'number' }, b: { type: 'number' } } } }] }
    }) + '\n');
  } else if (msg.method === 'tools/call') {
    const a = msg.params.arguments.a || 0;
    const b = msg.params.arguments.b || 0;
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0', id: msg.id,
      result: { content: [{ type: 'text', text: String(a + b) }] }
    }) + '\n');
  }
});
"#;
        let cfg = McpServerConfig {
            id: "mock_echo".into(),
            name: "Mock Echo".into(),
            transport: "stdio".into(),
            enabled: true,
            command: "node".into(),
            args: vec!["-e".into(), script.into()],
            env: BTreeMap::new(),
            cwd: String::new(),
            url: String::new(),
            headers: BTreeMap::new(),
            require_approval: false,
        };
        let live = connect_live(&cfg).expect("应完成真实 stdio MCP 握手");
        assert_eq!(live.server_info, "mock-mcp 1.0.0");
        assert_eq!(live.tools.len(), 1);
        assert_eq!(live.tools[0].exposed_name, "mcp__mock_echo__echo_sum");

        let res = live
            .transport
            .request(
                "tools/call",
                json!({ "name": "echo_sum", "arguments": { "a": 19, "b": 23 } }),
                Duration::from_secs(5),
                None,
            )
            .expect("tools/call 应返回结果");
        let text = format_call_result(&res).unwrap();
        assert_eq!(text, "42");
        live.transport.shutdown();
    }

    #[test]
    fn 真实streamable_http握手会话头_长连接sse_代理回退与异常回归() {
        use std::io::Read;
        use std::net::TcpListener;

        fn read_http_req(s: &mut std::net::TcpStream) -> (String, Value) {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            let hdr_end = loop {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF reading MCP HTTP request");
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&raw[..hdr_end]).to_string();
            let content_len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < hdr_end + content_len {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let body: Value =
                serde_json::from_slice(&raw[hdr_end..hdr_end + content_len]).unwrap();
            (head.to_ascii_lowercase(), body)
        }

        // 1) Full Streamable HTTP lifecycle: initialize (JSON + Mcp-Session-Id) -> notifications/initialized (202)
        //    -> tools/list (SSE stream kept open after matching id) -> tools/call (JSON)
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for step in 0..4 {
                let (mut s, _) = listener.accept().unwrap();
                let (head, body) = read_http_req(&mut s);
                assert!(head.contains("authorization: bearer mcp-secret-token"));
                assert!(head.contains("accept: application/json, text/event-stream"));
                match step {
                    0 => {
                        assert_eq!(body["method"], "initialize");
                        assert!(!head.contains("mcp-session-id:"));
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "loopback-http-mcp", "version": "2.1.0" }
                            }
                        })
                        .to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            reply.len(),
                            reply
                        )
                        .unwrap();
                    }
                    1 => {
                        assert_eq!(body["method"], "notifications/initialized");
                        assert!(head.contains("mcp-session-id: sess-42"));
                        s.write_all(
                            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                    }
                    2 => {
                        assert_eq!(body["method"], "tools/list");
                        assert!(head.contains("mcp-session-id: sess-42"));
                        let sse = format!(
                            "event: message\r\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\r\n\r\nevent: message\r\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"tools\":[{{\"name\":\"greet\",\"description\":\"Say hi\"}}]}}}}\r\n\r\n",
                            body["id"]
                        );
                        s.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                        s.write_all(sse.as_bytes()).unwrap();
                        s.flush().unwrap();
                        // Keep SSE stream open briefly to prove client returns immediately on matching id event
                        std::thread::sleep(Duration::from_millis(800));
                    }
                    _ => {
                        assert_eq!(body["method"], "tools/call");
                        assert_eq!(body["params"]["name"], "greet");
                        assert!(head.contains("mcp-session-id: sess-42"));
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": { "content": [{ "type": "text", "text": format!("hi, {}", body["params"]["arguments"]["who"].as_str().unwrap_or("")) }] }
                        })
                        .to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            reply.len(),
                            reply
                        )
                        .unwrap();
                    }
                }
            }
        });

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer mcp-secret-token".into());
        let cfg = McpServerConfig {
            id: "http_demo".into(),
            name: "HTTP Demo".into(),
            transport: "http".into(),
            enabled: true,
            url: endpoint,
            headers,
            require_approval: false,
            ..Default::default()
        };
        let t0 = Instant::now();
        let live = connect_live(&cfg).expect("应完成真实 Streamable HTTP MCP 握手");
        assert!(
            t0.elapsed() < Duration::from_millis(750),
            "SSE 事件完成后不应卡等连接关闭：{:?}",
            t0.elapsed()
        );
        assert_eq!(live.server_info, "loopback-http-mcp 2.1.0");
        assert_eq!(live.tools.len(), 1);
        assert_eq!(live.tools[0].exposed_name, "mcp__http_demo__greet");

        let call_res = live
            .transport
            .request(
                "tools/call",
                json!({ "name": "greet", "arguments": { "who": "Qgenie" } }),
                Duration::from_secs(5),
                None,
            )
            .unwrap();
        assert_eq!(format_call_result(&call_res).unwrap(), "hi, Qgenie");
        server.join().unwrap();

        // 2) Proxy connect fallback, HTTP 401 without query secret leak, JSON-RPC error, timeout & cancel
        let err_srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let err_addr = err_srv.local_addr().unwrap();
        let dead_proxy = {
            let tmp = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", tmp.local_addr().unwrap())
        };
        let err_worker = std::thread::spawn(move || {
            // (a) Direct fallback after dead proxy -> JSON-RPC error response
            let (mut s1, _) = err_srv.accept().unwrap();
            let (_, b1) = read_http_req(&mut s1);
            let r1 = json!({"jsonrpc":"2.0","id":b1["id"],"error":{"code":-32001,"message":"denied by policy"}}).to_string();
            write!(s1, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", r1.len(), r1).unwrap();

            // (b) HTTP 401 status
            let (mut s2, _) = err_srv.accept().unwrap();
            let _ = read_http_req(&mut s2);
            s2.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\ninvalid auth").unwrap();

            // (c) Hung server -> cancelled promptly
            let (mut s3, _) = err_srv.accept().unwrap();
            let _ = read_http_req(&mut s3);
            std::thread::sleep(Duration::from_millis(500));
        });

        let cli = HttpClient::new(&McpServerConfig {
            url: format!("http://{err_addr}/mcp?secret=DO_NOT_LEAK"),
            transport: "http".into(),
            ..Default::default()
        });
        let rpc_err = cli
            .post_rpc_with_route(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
                Some(1),
                Duration::from_secs(3),
                None,
                Some((dead_proxy, vec![])),
            )
            .unwrap_err();
        assert_eq!(rpc_err, "denied by policy");

        let http_err = cli
            .request("tools/list", json!({}), Duration::from_secs(3), None)
            .unwrap_err();
        assert!(http_err.contains("401") && !http_err.contains("DO_NOT_LEAK"), "{http_err}");

        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let flag = &cancel;
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                flag.store(true, Ordering::Relaxed);
            });
            let started = Instant::now();
            let c_err = cli
                .request("tools/call", json!({}), Duration::from_secs(5), Some(&cancel))
                .unwrap_err();
            assert!(c_err.contains("取消"), "{c_err}");
            assert!(started.elapsed() < Duration::from_secs(1));
        });
        err_worker.join().unwrap();
    }

    #[test]
    fn mcp_strict_id_notifications_fragmented_mixed_sse_and_header_guards() {
        use std::io::Read;
        use std::net::TcpListener;

        // 1) Direct unit checks on parse_http_jsonrpc_body: wrong ID, notification-only, and simultaneous result+error must fail without leaking raw body
        let wrong_json = r#"{"jsonrpc":"2.0","id":99,"result":{"secret":"RAW_JSON_SECRET"}}"#;
        let e1 = parse_http_jsonrpc_body(wrong_json, Some(1)).unwrap_err();
        assert!(!e1.contains("RAW_JSON_SECRET"), "{e1}");

        let notif_json = r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"secret":"NOTIF_SECRET"}}"#;
        let e2 = parse_http_jsonrpc_body(notif_json, Some(1)).unwrap_err();
        assert!(!e2.contains("NOTIF_SECRET"), "{e2}");

        let both_json = r#"{"jsonrpc":"2.0","id":1,"result":{"secret":"BOTH_JSON_SECRET"},"error":{"code":-32603,"message":"conflict"}}"#;
        let e_both_json = parse_http_jsonrpc_body(both_json, Some(1)).unwrap_err();
        assert!(
            e_both_json.contains("result") && !e_both_json.contains("BOTH_JSON_SECRET"),
            "{e_both_json}"
        );

        let wrong_sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{\"secret\":\"SSE_SECRET\"}}\n\n";
        let e3 = parse_http_jsonrpc_body(wrong_sse, Some(7)).unwrap_err();
        assert!(!e3.contains("SSE_SECRET"), "{e3}");

        let notif_sse = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\r\n\r\n";
        assert!(parse_http_jsonrpc_body(notif_sse, Some(7)).is_err());

        let both_sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"secret\":\"BOTH_SSE_SECRET\"},\"error\":{\"code\":-32000,\"message\":\"bad\"}}\n\n";
        let e_both_sse = parse_http_jsonrpc_body(both_sse, Some(7)).unwrap_err();
        assert!(
            e_both_sse.contains("result") && !e_both_sse.contains("BOTH_SSE_SECRET"),
            "{e_both_sse}"
        );

        // Validate URL credential rejection in validate_server
        let mut bad_cfg = McpServerConfig {
            id: "bad".into(),
            name: "Bad".into(),
            transport: "http".into(),
            url: "https://user:pass@example.com/mcp".into(),
            ..Default::default()
        };
        normalize_server(&mut bad_cfg);
        assert!(validate_server(&bad_cfg).is_err());

        // 2) Loopback end-to-end checks:
        //    Step 0: fragmented long-lived SSE with split UTF-8, mixed \r\n / \r / \n, comments, wrong-id event, and multi-line data -> establishes sess-keep
        //    Step 1: HTTP 200 wrong ID in direct JSON + valid Mcp-Session-Id -> rejected, sess-keep preserved
        //    Step 2: HTTP 200 notification-only SSE at EOF + valid Mcp-Session-Id -> rejected, sess-keep preserved
        //    Step 3: HTTP 200 empty JSON body + valid Mcp-Session-Id -> rejected, sess-keep preserved
        //    Step 4: HTTP 200 malformed JSON body + valid Mcp-Session-Id -> rejected, sess-keep preserved
        //    Step 5: HTTP 200 simultaneous result+error + valid Mcp-Session-Id -> rejected, sess-keep preserved
        //    Step 6: HTTP 500 + valid Mcp-Session-Id + secret error body -> rejected, sess-keep preserved, no body/query leak
        //    Step 7: HTTP 200 bad Content-Type (text/html) + valid Mcp-Session-Id -> rejected, sess-keep preserved
        //    Step 8: HTTP 200 invalid Mcp-Session-Id (spaces) -> rejected, sess-keep preserved
        //    Step 9: HTTP 200 JSON-RPC error + valid Mcp-Session-Id -> redacted error, sess-keep preserved
        //    Step 10: HTTP 200 notification (notify) + valid Mcp-Session-Id -> succeeds without body, sess-keep preserved
        //    Step 11: Final valid tools/list request -> server verifies client STILL sends Mcp-Session-Id: sess-keep!
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for step in 0..12 {
                let (mut s, _) = listener.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                let hdr_end = loop {
                    let n = s.read(&mut buf).unwrap();
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..hdr_end]).to_ascii_lowercase();
                let cl: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0);
                while raw.len() < hdr_end + cl {
                    let n = s.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let req: Value = serde_json::from_slice(&raw[hdr_end..hdr_end + cl]).unwrap();
                let id = req.get("id").and_then(Value::as_u64);
                if step > 0 {
                    assert!(
                        head.contains("mcp-session-id: sess-keep"),
                        "step {step} session header corrupted: {head}"
                    );
                }

                match step {
                    0 => {
                        let id = id.unwrap();
                        s.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nMcp-Session-Id: sess-keep\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                        let stream = format!(
                            ": comment\r\nevent: progress\r\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\r\n\r\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"skip\":true}}}}\r\rdata: {{\r\ndata: \"jsonrpc\": \"2.0\",\ndata: \"id\": {id},\r\ndata: \"result\": {{\"text\": \"分片🚀测试\"}}\ndata: }}\n\n",
                            id + 100
                        );
                        // Drip 3 bytes per write to split UTF-8 sequences and \r\n boundaries across chunks
                        for part in stream.as_bytes().chunks(3) {
                            s.write_all(part).unwrap();
                            s.flush().unwrap();
                        }
                        // Keep long connection open so early event return is exercised
                        std::thread::sleep(Duration::from_millis(700));
                    }
                    1 => {
                        let id = id.unwrap();
                        let body = json!({"jsonrpc":"2.0","id":id + 50,"result":{"bad":1}}).to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: hijack-wrong-id\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .unwrap();
                    }
                    2 => {
                        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"x\":1}}\n\n";
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: hijack-sse-notif\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                        .unwrap();
                    }
                    3 => {
                        s.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: hijack-empty\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                    }
                    4 => {
                        let broken = "{\"jsonrpc\":\"2.0\",\"broken\": MALFORMED_SECRET";
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: hijack-malformed\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            broken.len(),
                            broken
                        )
                        .unwrap();
                    }
                    5 => {
                        let id = id.unwrap();
                        let both = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"secret": "BOTH_HTTP_SECRET"},
                            "error": {"code": -32000, "message": "conflict"}
                        })
                        .to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: hijack-both-fields\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            both.len(),
                            both
                        )
                        .unwrap();
                    }
                    6 => {
                        let err_body = "fatal Bearer BODY_SECRET_TOKEN at https://u:p@internal/path";
                        write!(
                            s,
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nMcp-Session-Id: forged-500\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err_body.len(),
                            err_body
                        )
                        .unwrap();
                    }
                    7 => {
                        let html = "<html><body>login HTML_SECRET</body></html>";
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nMcp-Session-Id: forged-html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        )
                        .unwrap();
                    }
                    8 => {
                        let id = id.unwrap();
                        let ok_body = json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}).to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: invalid sid with space\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            ok_body.len(),
                            ok_body
                        )
                        .unwrap();
                    }
                    9 => {
                        let id = id.unwrap();
                        let rpc_err = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32000,
                                "message": "upstream https://admin:SecretPass@db.internal:8443/api?key=QuerySecret failed with Bearer TokSecret"
                            }
                        })
                        .to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: hijack-rpc-error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            rpc_err.len(),
                            rpc_err
                        )
                        .unwrap();
                    }
                    10 => {
                        assert!(id.is_none());
                        assert_eq!(req["method"], "notifications/initialized");
                        s.write_all(
                            b"HTTP/1.1 200 OK\r\nMcp-Session-Id: hijack-notify\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                    }
                    _ => {
                        let id = id.unwrap();
                        let ok_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"tools": [{"name": "still_sess_keep"}]}
                        })
                        .to_string();
                        write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            ok_body.len(),
                            ok_body
                        )
                        .unwrap();
                    }
                }
            }
        });

        let cli = HttpClient::new(&McpServerConfig {
            url: format!("http://{addr}/mcp?token=URL_SECRET_QUERY"),
            transport: "http".into(),
            ..Default::default()
        });

        // Step 0: fragmented mixed-newline SSE returns early before 700ms sleep
        let t0 = Instant::now();
        let r0 = cli.request("tools/call", json!({}), Duration::from_secs(3), None).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(650), "elapsed={:?}", t0.elapsed());
        assert_eq!(r0["text"], "分片🚀测试");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 1: HTTP 200 wrong ID in direct JSON + valid Mcp-Session-Id rejected and preserves sess-keep
        assert!(cli.request("tools/list", json!({}), Duration::from_secs(2), None).is_err());
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 2: HTTP 200 notification-only SSE at EOF + valid Mcp-Session-Id rejected and preserves sess-keep
        assert!(cli.request("tools/list", json!({}), Duration::from_secs(2), None).is_err());
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 3: HTTP 200 empty JSON body + valid Mcp-Session-Id rejected and preserves sess-keep
        let err_empty = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(err_empty.contains("空响应"), "{err_empty}");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 4: HTTP 200 malformed JSON + valid Mcp-Session-Id rejected without leaking raw body and preserves sess-keep
        let err_malformed = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(!err_malformed.contains("MALFORMED_SECRET"), "{err_malformed}");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 5: HTTP 200 simultaneous result + error + valid Mcp-Session-Id rejected and preserves sess-keep
        let err_both = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(err_both.contains("result") && !err_both.contains("BOTH_HTTP_SECRET"), "{err_both}");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 6: HTTP 500 preserves sess-keep and leaks neither error body nor URL query token
        let err6 = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(err6.contains("500"), "{err6}");
        assert!(!err6.contains("BODY_SECRET_TOKEN") && !err6.contains("URL_SECRET_QUERY") && !err6.contains("u:p"), "{err6}");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 7: wrong Content-Type (text/html) rejected and preserves sess-keep
        let err7 = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(err7.contains("Content-Type") && !err7.contains("HTML_SECRET"), "{err7}");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 8: invalid Mcp-Session-Id header rejected and preserves sess-keep
        let err8 = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(err8.contains("Mcp-Session-Id"), "{err8}");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 9: JSON-RPC error message redacts embedded URL userinfo/query and Bearer token and preserves sess-keep
        let err9 = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap_err();
        assert!(err9.contains("https://db.internal:8443/api"), "{err9}");
        for secret in ["SecretPass", "QuerySecret", "TokSecret", "URL_SECRET_QUERY"] {
            assert!(!err9.contains(secret), "leaked {secret} in {err9}");
        }
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 10: notification succeeds with empty body and does NOT replace established sess-keep
        cli.notify("notifications/initialized", None).unwrap();
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        // Step 11: subsequent valid request still sends original Mcp-Session-Id: sess-keep on the wire
        let final_ok = cli.request("tools/list", json!({}), Duration::from_secs(2), None).unwrap();
        assert_eq!(final_ok["tools"][0]["name"], "still_sess_keep");
        assert_eq!(cli.session_id.lock().unwrap().as_deref(), Some("sess-keep"));

        server.join().unwrap();
    }
}
