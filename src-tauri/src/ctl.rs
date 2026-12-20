//! 对外开放 Qgenie 热通道：`qgenie ctl` 轻量 CLI + 外部 Coding Agent `SKILL.md` 一键导出器。
//!
//! 设计思路（借鉴 ego-lite，零额外 crate）：
//!   1. Qgenie 运行时自动在 127.0.0.1 随机空闲端口拉起本地热通道并写入 `data/config/ctl.json`；
//!   2. 外部 Agent（Claude Code / Cursor / Codex / DeepSeek Harness / 反重力）通过终端调用
//!      `Qgenie.exe ctl <subcommand>`，经本机回环 HTTP 直连正在运行的 Qgenie 进程（<2ms RTT），
//!      复用 25ms 控件树、实时 Logcat、真机/模拟器会话，不初始化 GUI、零常驻上下文占用；
//!   3. 内置 `qgenie-android/SKILL.md` 与 `scripts/qgenie-ctl.cmd`，可在设置页一键导出到五大外部 Agent。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SKILL_SLUG: &str = "qgenie-android";
pub const SKILL_VERSION: &str = "2.0.0";

/// 本地热通道发现文件（`data/config/ctl.json`）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CtlEndpoint {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    #[serde(default)]
    pub exe: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub started_at: u64,
}

pub fn ctl_file_path() -> PathBuf {
    if let Some(p) = std::env::var_os("QGENIE_CTL_FILE") {
        let pb = PathBuf::from(p);
        if !pb.as_os_str().is_empty() {
            return pb;
        }
    }
    crate::paths::config().join("ctl.json")
}

pub fn write_ctl_endpoint(port: u16, token: &str) -> Result<CtlEndpoint, String> {
    let ep = CtlEndpoint {
        pid: std::process::id(),
        port,
        token: token.to_string(),
        exe: current_exe_display(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let p = ctl_file_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建 ctl.json 目录失败: {e}"))?;
    }
    let body = serde_json::to_string_pretty(&ep).map_err(|e| e.to_string())?;
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, &body).map_err(|e| format!("写临时 ctl.json 失败: {e}"))?;
    if fs::rename(&tmp, &p).is_err() {
        fs::write(&p, &body).map_err(|e| format!("写 ctl.json 失败: {e}"))?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(ep)
}

pub fn remove_ctl_endpoint_if_mine() {
    let p = ctl_file_path();
    if let Ok(txt) = fs::read_to_string(&p) {
        if let Ok(ep) = serde_json::from_str::<CtlEndpoint>(&txt) {
            if ep.pid == std::process::id() {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

pub fn read_ctl_endpoint() -> Option<CtlEndpoint> {
    let txt = fs::read_to_string(ctl_file_path()).ok()?;
    let ep: CtlEndpoint = serde_json::from_str(&txt).ok()?;
    if ep.port == 0 || ep.token.is_empty() {
        return None;
    }
    Some(ep)
}

pub fn current_exe_display() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "Qgenie.exe".to_string())
}

/* ================= 外部 Agent SKILL.md 导出 ================= */

#[derive(Clone, Debug, Serialize)]
pub struct ExportTargetInfo {
    pub id: String,
    pub name: String,
    pub badge: String,
    pub skill_dir: String,
    pub skill_file: String,
    pub installed: bool,
    pub hint: String,
}

fn user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

fn target_root_dir(id: &str) -> Option<(&'static str, &'static str, &'static str, PathBuf)> {
    let home = user_home_dir();
    match id {
        "claude" => Some((
            "Claude Code",
            "~/.claude/skills",
            "Anthropic Claude Code 全局技能目录",
            home.join(".claude").join("skills"),
        )),
        "cursor" => Some((
            "Cursor",
            "~/.cursor/skills",
            "Cursor Agent 全局技能目录",
            home.join(".cursor").join("skills"),
        )),
        "codex" => {
            let base = std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| home.join(".agents"));
            Some((
                "Codex",
            "~/.agents/skills",
            "OpenAI Codex / 通用 Agent 技能目录（自动识别 CODEX_HOME）",
                base.join("skills"),
            ))
        }
        "dsh" => {
            let base = std::env::var_os("DSH_HOME")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| home.join(".dsh"));
            Some((
                "DeepSeek Harness",
                "~/.dsh/skills",
                "DeepSeek Harness (dsh) 本地技能根目录（自动识别 DSH_HOME）",
                base.join("skills"),
            ))
        }
        "antigravity" => Some((
            "反重力 (Antigravity)",
            "~/.gemini/config/skills",
            "Google Antigravity 全局技能目录（~/.gemini/config/skills）",
            home.join(".gemini").join("config").join("skills"),
        )),
        _ => None,
    }
}

pub const ALL_EXPORT_TARGET_IDS: &[&str] = &["claude", "cursor", "codex", "dsh", "antigravity"];

pub fn list_export_targets() -> Vec<ExportTargetInfo> {
    ALL_EXPORT_TARGET_IDS
        .iter()
        .filter_map(|id| {
            let (name, badge, hint, root) = target_root_dir(id)?;
            let dir = root.join(SKILL_SLUG);
            let file = dir.join("SKILL.md");
            Some(ExportTargetInfo {
                id: (*id).to_string(),
                name: name.to_string(),
                badge: badge.to_string(),
                skill_dir: dir.to_string_lossy().to_string(),
                skill_file: file.to_string_lossy().to_string(),
                installed: file.is_file(),
                hint: hint.to_string(),
            })
        })
        .collect()
}

/// 生成标准 `qgenie-android/SKILL.md`（兼容 Claude Code / Cursor / Codex / DeepSeek Harness / Antigravity）。
pub fn render_external_skill_md(exe_path: &str) -> String {
    let exe_clean = exe_path.trim().replace('\\', "/");
    let exe_cmd = if exe_clean.is_empty() {
        "Qgenie.exe".to_string()
    } else {
        exe_clean
    };
    format!(
        r#"---
name: {SKILL_SLUG}
description: Control and debug Android devices managed by a running Qgenie instance through the `qgenie ctl` device channel, with verified UI actions, screenshots, logs, APK install, and safe shell.
whenToUse: Use whenever the user asks to inspect, control, test, install APKs on, capture screenshots from, or debug Android apps, emulators, or connected physical Android phones through Qgenie.
---

# Qgenie Android Control (`qgenie ctl`) · Skill {SKILL_VERSION}

Use Qgenie's running hot channel to inspect and drive Android devices. Load `references/interaction.md` or `references/debugging.md` only for the task at hand. The hot channel is a device capability bridge, not a second chat agent.

## Binary & Invocation

- **Qgenie executable**: `"{exe_cmd}"`
- **Wrapper script** (located next to this file): `./scripts/qgenie-ctl.cmd <subcommand> [args...]`
- **Auto-discovery**: `ctl` automatically discovers the running local Qgenie hot channel via `data/config/ctl.json` (no WebUI password or port setup required).
- **Remote Qgenie**: pass `--url http://<host>:<port> --token <token>` or set `QGENIE_URL` and `QGENIE_TOKEN`.
- **Target device**: use `-s <serial-or-instance>` to select a device. Omission reuses the bound device or requires a single online device. Set QGENIE_SESSION per conversation.
- **Machine output**: append `--json` to any command for structured JSON output.
- **Capability discovery**: run `"{exe_cmd}" ctl capabilities --json` before using optional operations.

## Quick Command Reference

| Task | Command |
| :--- | :--- |
| Check hot channel | `"{exe_cmd}" ctl ping` |
| List online devices (emulator / USB / Wi-Fi / remote) | `"{exe_cmd}" ctl devices` (add `--all` for offline AVDs) |
| Current foreground package & Activity | `"{exe_cmd}" ctl activity` |
| Read 25ms UI tree (auto falls back to uiautomator) | `"{exe_cmd}" ctl screen [--max 200] [--cached]` |
| Find element by text / desc / resource-id | `"{exe_cmd}" ctl find "登录"` |
| Tap by text label or coordinates | `"{exe_cmd}" ctl tap --text "登录"` or `ctl tap 540 1200` |
| Wait for visible text | `"{exe_cmd}" ctl wait "登录"` |
| Swipe / scroll | `"{exe_cmd}" ctl swipe 540 1600 540 500 300` |
| Input text (ASCII & Chinese UTF-8) | `"{exe_cmd}" ctl type "你好 Qgenie"` |
| Press key (`back`, `home`, `recents`, `enter`, `power`, `KEYCODE_*`) | `"{exe_cmd}" ctl key back` |
| Launch app package or DeepLink URI | `"{exe_cmd}" ctl open com.example.app` |
| Capture PNG screenshot (prints local file path) | `"{exe_cmd}" ctl shot [output.png]` |
| Install local APK (`-r -t -d`) | `"{exe_cmd}" ctl install ./app-debug.apk` |
| Read filtered Logcat | `"{exe_cmd}" ctl logs [--pkg com.example.app] [--level W] [--pattern Exception] [--limit 120]` |
| Inspect recent Crashes / ANRs | `"{exe_cmd}" ctl crash` |
| Run checked steps | `"{exe_cmd}" ctl batch actions.json` |
| Execute safe device shell command | `"{exe_cmd}" ctl shell "pm list packages -3"` |
| Toggle physical phone screen power (keeps mirroring alive) | `"{exe_cmd}" ctl screen-power off` / `on` |

Device control needs desktop approval for five minutes. Installation, device shell and sensitive taps need separate approval. Respect takeover or rejection. Never replay an action just because page_changed is false or null.

## Recommended Workflow

1. **Discover devices**: run `ctl devices` to confirm the target emulator or physical phone is online (note its `serial` if multiple devices are connected).
2. **Read before acting**: run `ctl screen` (25ms) or `ctl activity` instead of blindly guessing coordinates.
3. **Prefer semantic targeting**: use `ctl tap --text "<label>"` or pick the exact `center=(x,y)` returned by `ctl screen` / `ctl find`.
4. **Verify visually or via tree**: after UI actions, re-run `ctl screen` or `ctl shot` when visual verification is needed.
5. **Debug crashes & logs fast**: run `ctl crash` and `ctl logs --pkg <pkg> --level W` immediately on launch failures or ANRs.
6. **If Qgenie is not running**: tell the user to launch Qgenie (desktop or `Qgenie.exe --web --headless`) so the hot channel is available.
"#
    )
}

fn render_wrapper_cmd(exe_path: &str) -> String {
    let exe_win = exe_path.trim().replace('/', "\\");
    format!("@echo off\r\n\"{exe_win}\" ctl %*\r\n")
}

/// 将 `qgenie-android/SKILL.md` + `scripts/qgenie-ctl.cmd` 写入指定技能根目录（例如 `~/.claude/skills`）。
pub fn export_skill_to_root(skills_root: &Path, exe_path: &str) -> Result<PathBuf, String> {
    let dir = if skills_root
        .file_name()
        .map(|n| n.to_string_lossy().eq_ignore_ascii_case(SKILL_SLUG))
        .unwrap_or(false)
    {
        skills_root.to_path_buf()
    } else {
        skills_root.join(SKILL_SLUG)
    };
    let scripts_dir = dir.join("scripts");
    fs::create_dir_all(&scripts_dir).map_err(|e| format!("创建技能目录失败（{}）: {e}", dir.display()))?;

    let md = render_external_skill_md(exe_path);
    let md_path = dir.join("SKILL.md");
    fs::write(&md_path, md.as_bytes()).map_err(|e| format!("写入 SKILL.md 失败: {e}"))?;

    let cmd_path = scripts_dir.join("qgenie-ctl.cmd");
    let _ = fs::write(&cmd_path, render_wrapper_cmd(exe_path).as_bytes());
    let refs = dir.join("references");
    fs::create_dir_all(&refs).map_err(|e| format!("创建技能参考目录失败: {e}"))?;
    fs::write(dir.join("VERSION"), format!("{SKILL_VERSION}\n")).map_err(|e| format!("写入技能版本失败: {e}"))?;
    fs::write(refs.join("interaction.md"), render_skill_reference("interaction").as_bytes()).map_err(|e| format!("写入交互指引失败: {e}"))?;
    fs::write(refs.join("debugging.md"), render_skill_reference("debugging").as_bytes()).map_err(|e| format!("写入调试指引失败: {e}"))?;

    Ok(md_path)
}

fn render_skill_reference(kind: &str) -> String {
    match kind {
        "debugging" => "# Debugging\n\nUse `ctl activity`, `ctl logs`, `ctl crash`, and `ctl screen` together. Keep the device session explicit and verify the foreground app after a repair.\n\nFor long output use `--json` and save only the needed result. Never repeat an action only because `page_changed` is null.\n".into(),
        _ => "# Interaction\n\nRead `ctl screen` before acting. Prefer `ctl find` or `ctl tap --text` when a unique semantic target exists. Use `ctl wait` after a navigation action. A batch file contains at most 32 objects with `cmd` and `args`, and every step is checked independently.\n".into(),
    }
}

pub fn export_skill_to_target(target_id: &str) -> Result<ExportTargetInfo, String> {
    let (_, _, _, root) = target_root_dir(target_id)
        .ok_or_else(|| format!("不支持的导出目标：{target_id}"))?;
    let exe = current_exe_display();
    export_skill_to_root(&root, &exe)?;
    list_export_targets()
        .into_iter()
        .find(|t| t.id == target_id)
        .ok_or_else(|| "导出完成但读取状态失败".to_string())
}

pub fn export_skill_to_all() -> Result<Vec<ExportTargetInfo>, String> {
    let exe = current_exe_display();
    for id in ALL_EXPORT_TARGET_IDS {
        if let Some((_, _, _, root)) = target_root_dir(id) {
            export_skill_to_root(&root, &exe)?;
        }
    }
    Ok(list_export_targets())
}

pub fn remove_skill_from_target(target_id: &str) -> Result<ExportTargetInfo, String> {
    let (_, _, _, root) = target_root_dir(target_id)
        .ok_or_else(|| format!("不支持的目标：{target_id}"))?;
    let dir = root.join(SKILL_SLUG);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("删除技能目录失败: {e}"))?;
    }
    list_export_targets()
        .into_iter()
        .find(|t| t.id == target_id)
        .ok_or_else(|| "卸载完成但读取状态失败".to_string())
}

/* ================= 纯 std 极简 HTTP/1.1 客户端（零新增 crate） ================= */

pub(crate) fn parse_http_url(raw: &str) -> Result<(String, u16, String), String> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("HTTP://"))
        .ok_or_else(|| format!("目前仅支持 http:// 地址：{s}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        return Err("URL 缺少主机名".into());
    }
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']').ok_or("IPv6 地址缺少 ]")?;
        let h = &authority[..=end];
        let after = &authority[end + 1..];
        let p = if let Some(ps) = after.strip_prefix(':') {
            ps.parse::<u16>().map_err(|_| format!("无效端口: {ps}"))?
        } else {
            80
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = authority.rsplit_once(':') {
        let p = ps.parse::<u16>().map_err(|_| format!("无效端口: {ps}"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80)
    };
    Ok((host, port, path))
}

fn http_post_json(base_url: &str, path: &str, token: &str, payload: &Value) -> Result<(u16, Value), String> {
    let (host, port, _) = parse_http_url(base_url)?;
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("无法连接 Qgenie 热通道 ({addr})：{e}。请确认 Qgenie 正在运行。"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let mut req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    if !token.is_empty() {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).map_err(|e| format!("发送请求失败: {e}"))?;
    stream.write_all(&body).map_err(|e| format!("发送请求体失败: {e}"))?;
    stream.flush().ok();

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).map_err(|e| format!("读取响应失败: {e}"))?;
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "收到不完整的 HTTP 响应".to_string())?;
    let head = String::from_utf8_lossy(&resp[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body_bytes = &resp[split + 4..];
    let json_val: Value = serde_json::from_slice(body_bytes).unwrap_or_else(|_| {
        json!({ "ok": false, "error": String::from_utf8_lossy(body_bytes).trim().to_string() })
    });
    Ok((status, json_val))
}

struct CtlClient {
    base_url: String,
    token: String,
}

impl CtlClient {
    fn resolve(url_override: Option<String>, token_override: Option<String>) -> Result<Self, String> {
        if let Some(u) = url_override.filter(|s| !s.trim().is_empty()) {
            let tok = token_override
                .or_else(|| std::env::var("QGENIE_TOKEN").ok())
                .unwrap_or_default();
            return Ok(Self { base_url: u.trim_end_matches('/').to_string(), token: tok });
        }
        if let Ok(u) = std::env::var("QGENIE_URL") {
            if !u.trim().is_empty() {
                let tok = token_override
                    .or_else(|| std::env::var("QGENIE_TOKEN").ok())
                    .unwrap_or_default();
                return Ok(Self { base_url: u.trim().trim_end_matches('/').to_string(), token: tok });
            }
        }
        if let Some(ep) = read_ctl_endpoint() {
            return Ok(Self {
                base_url: format!("http://127.0.0.1:{}", ep.port),
                token: token_override.unwrap_or(ep.token),
            });
        }
        // 兜底检查已启用的 WebUI 配置
        let wcfg = crate::webui::load_config();
        if wcfg.enabled && wcfg.port >= 1024 {
            return Ok(Self {
                base_url: format!("http://127.0.0.1:{}", wcfg.port),
                token: token_override.unwrap_or(wcfg.token),
            });
        }
        Err("未检测到运行中的 Qgenie 实例。请先启动 Qgenie（或指定 --url http://host:port --token ...）。".into())
    }

    fn invoke(&self, cmd: &str, mut args: Value) -> Result<Value, String> {
        let path = format!("/api/ctl/{cmd}");
        if let Ok(id) = std::env::var("QGENIE_SESSION") { args["session"] = json!(id); }
        let (status, resp) = http_post_json(&self.base_url, &path, &self.token, &args)?;
        if status == 401 {
            return Err("热通道鉴权失败（Token 不匹配或 Qgenie 已重启）".into());
        }
        if status >= 400 {
            let err = resp
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("HTTP 错误");
            return Err(format!("HTTP {status}: {err}"));
        }
        if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(resp.get("data").cloned().unwrap_or(Value::Null))
        } else {
            let err = resp
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("命令执行失败");
            Err(err.to_string())
        }
    }

}

/* ================= `qgenie ctl` 参数解析与执行 ================= */

#[derive(Debug, Default)]
pub(crate) struct ParsedCli {
    pub serial: Option<String>,
    pub url: Option<String>,
    pub token: Option<String>,
    pub json_out: bool,
    pub subcmd: String,
    pub rest: Vec<String>,
}

pub(crate) fn parse_cli_args(args: &[String]) -> ParsedCli {
    let mut out = ParsedCli::default();
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if (a == "-s" || a == "--serial") && i + 1 < args.len() {
            out.serial = Some(args[i + 1].clone());
            i += 2;
        } else if a == "--url" && i + 1 < args.len() {
            out.url = Some(args[i + 1].clone());
            i += 2;
        } else if a == "--token" && i + 1 < args.len() {
            out.token = Some(args[i + 1].clone());
            i += 2;
        } else if a == "--json" {
            out.json_out = true;
            i += 1;
        } else if out.subcmd.is_empty() && !a.starts_with('-') {
            out.subcmd = a.to_ascii_lowercase();
            i += 1;
        } else {
            out.rest.push(a.clone());
            i += 1;
        }
    }
    if out.subcmd.is_empty() {
        out.subcmd = "help".into();
    }
    out
}

/// 将友好按键别名映射到标准 Android `KEYCODE_*`。
pub fn normalize_keycode(raw: &str) -> String {
    let t = raw.trim();
    if t.to_ascii_uppercase().starts_with("KEYCODE_") || t.chars().all(|c| c.is_ascii_digit()) {
        return t.to_ascii_uppercase();
    }
    match t.to_ascii_lowercase().as_str() {
        "back" | "b" => "KEYCODE_BACK",
        "home" | "h" => "KEYCODE_HOME",
        "recents" | "recent" | "overview" | "app_switch" => "KEYCODE_APP_SWITCH",
        "enter" | "return" | "ok" => "KEYCODE_ENTER",
        "esc" | "escape" => "KEYCODE_ESCAPE",
        "del" | "backspace" => "KEYCODE_DEL",
        "tab" => "KEYCODE_TAB",
        "space" => "KEYCODE_SPACE",
        "power" => "KEYCODE_POWER",
        "wakeup" | "wake" => "KEYCODE_WAKEUP",
        "sleep" => "KEYCODE_SLEEP",
        "up" => "KEYCODE_DPAD_UP",
        "down" => "KEYCODE_DPAD_DOWN",
        "left" => "KEYCODE_DPAD_LEFT",
        "right" => "KEYCODE_DPAD_RIGHT",
        "volup" | "volume_up" => "KEYCODE_VOLUME_UP",
        "voldown" | "volume_down" => "KEYCODE_VOLUME_DOWN",
        "mute" => "KEYCODE_VOLUME_MUTE",
        "menu" => "KEYCODE_MENU",
        "search" => "KEYCODE_SEARCH",
        other => return format!("KEYCODE_{}", other.to_ascii_uppercase()),
    }
    .to_string()
}

fn flag_val(args: &[String], names: &[&str]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if names.iter().any(|n| args[i] == *n) && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|a| names.iter().any(|n| a == *n))
}

fn positional_args(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if value_flags.iter().any(|f| a == *f) {
            i += 2;
            continue;
        }
        if a.starts_with("--") {
            i += 1;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    out
}

fn format_ui_tree_compact(v: &Value) -> String {
    let nodes = v.get("nodes").and_then(|x| x.as_array());
    let src = v.get("source").and_then(|x| x.as_str()).unwrap_or("?");
    let rtt = v.get("rtt_ms").and_then(|x| x.as_u64()).unwrap_or(0);
    let total = v.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
    let mut lines = vec![format!("UI Tree ({total} nodes, {rtt}ms via {src}):")];
    if let Some(arr) = nodes {
        let mut shown = 0usize;
        for n in arr {
            let t = n.get("t").and_then(|x| x.as_str()).unwrap_or("");
            let d = n.get("d").and_then(|x| x.as_str()).unwrap_or("");
            let id = n.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let c = n.get("c").and_then(|x| x.as_str()).unwrap_or("View");
            let clk = n.get("clk").and_then(|x| x.as_bool()).unwrap_or(false);
            let edt = n.get("edt").and_then(|x| x.as_bool()).unwrap_or(false);
            let scr = n.get("scr").and_then(|x| x.as_bool()).unwrap_or(false);
            if t.is_empty() && d.is_empty() && id.is_empty() && !clk && !edt {
                continue;
            }
            let b = n.get("b").and_then(|x| x.as_array());
            let (l, top, r, bot) = b
                .filter(|a| a.len() >= 4)
                .map(|a| {
                    (
                        a[0].as_i64().unwrap_or(0),
                        a[1].as_i64().unwrap_or(0),
                        a[2].as_i64().unwrap_or(0),
                        a[3].as_i64().unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0, 0, 0));
            let cx = (l + r) / 2;
            let cy = (top + bot) / 2;
            shown += 1;
            let mut flags = Vec::new();
            if clk { flags.push("clk"); }
            if edt { flags.push("edt"); }
            if scr { flags.push("scr"); }
            let mut parts = vec![format!("[#{shown}] {c}")];
            if !t.is_empty() { parts.push(format!("\"{t}\"")); }
            if !d.is_empty() && d != t { parts.push(format!("desc=\"{d}\"")); }
            if !id.is_empty() { parts.push(format!("id={id}")); }
            if !flags.is_empty() { parts.push(format!("[{}]", flags.join(","))); }
            parts.push(format!("bounds=[{l},{top}][{r},{bot}] center=({cx},{cy})"));
            lines.push(parts.join(" "));
        }
    }
    lines.join("\n")
}

fn print_help() {
    println!(
        r#"Qgenie CLI — 直连运行中的 Qgenie 热通道操控模拟器与真机

用法:
  Qgenie ctl [全局选项] <子命令> [参数...]

全局选项:
  -s, --serial <serial>   指定序列号或实例名（省略时沿用绑定或仅有的在线设备）
  --url <http://h:p>      指定远程 Qgenie 地址（默认自动读取本地 ctl.json）
  --token <token>         指定访问令牌（或设环境变量 QGENIE_TOKEN）
  --json                  输出原始 JSON

子命令:
  ping / status           检查 Qgenie 热通道状态
  devices [--all]         列出在线设备（--all 含离线 AVD）
  capabilities             查看外部接口能力和确认规则
  batch <file.json>        按顺序执行一组已声明的 ctl RPC（每步仍单独校验）
  activity                查看当前前台 package/Activity
  wait <文本>             等待界面出现文字（最多 10 秒）
  screen [--max N] [--cached]   读取 25ms 控件树（自动 uiautomator 兜底）
  find <text>             按文本/描述/id 查找控件及点击中心坐标
  tap <x> <y>             点击坐标（或 tap --text "<文字>" 按文本点击）
  swipe <x1> <y1> <x2> <y2> [ms]  滑动手势
  type <text>             输入文本（支持中英文）
  key <name|KEYCODE_*>    发送按键（back/home/recents/enter/power/...）
  open <pkg|uri>          启动应用包名或深链 URI
  shot [out.png]          截取 PNG 截图并输出保存路径
  install <app.apk>       安装本地 APK（-r -t -d）
  logs [--pkg P] [--level W|E] [--pattern K] [--limit N]  查看 Logcat
  crash                   查看最近崩溃 / ANR
  shell <cmd...>          在设备执行安全 Shell 命令
  screen-power <on|off>   切换真机物理屏幕开关（投屏继续）"#
    );
}

#[cfg(windows)]
fn attach_parent_console_if_needed() {
    extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> isize;
        fn AttachConsole(dwProcessId: u32) -> i32;
    }
    unsafe {
        const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h == 0 || h == -1 {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// CLI 入口（在 `main()` 最开头调用，不初始化 Tauri 窗口，直接退出并返回退出码）。
pub fn run_cli(args: &[String]) -> i32 {
    #[cfg(windows)]
    attach_parent_console_if_needed();

    let parsed = parse_cli_args(args);
    if matches!(parsed.subcmd.as_str(), "help" | "-h" | "--help") {
        print_help();
        return 0;
    }
    match exec_cli(&parsed) {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn exec_cli(p: &ParsedCli) -> Result<String, String> {
    let client = CtlClient::resolve(p.url.clone(), p.token.clone())?;
    let emit_val = |v: Value| -> String {
        if p.json_out {
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
        } else if let Some(s) = v.as_str() {
            s.to_string()
        } else {
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
        }
    };

    match p.subcmd.as_str() {
        "capabilities" | "caps" => {
            let v = client.invoke("external_capabilities", json!({}))?;
            Ok(emit_val(v))
        }
        "batch" => {
            let file = p.rest.first().ok_or("用法: Qgenie ctl batch actions.json")?;
            let raw = std::fs::read_to_string(file).map_err(|e| format!("读取批处理文件失败：{e}"))?;
            let actions: Vec<Value> = serde_json::from_str(&raw).map_err(|e| format!("批处理 JSON 无效：{e}"))?;
            if actions.is_empty() || actions.len() > 32 { return Err("批处理需要 1–32 个步骤".into()); }
            let mut results = Vec::with_capacity(actions.len());
            for (i, mut action) in actions.into_iter().enumerate() {
                let obj = action.as_object_mut().ok_or_else(|| format!("第 {} 步必须是对象", i + 1))?;
                let cmd = obj.remove("cmd").or_else(|| obj.remove("command")).and_then(|v| v.as_str().map(str::to_owned)).ok_or_else(|| format!("第 {} 步缺少 cmd", i + 1))?;
                let args = obj.remove("args").unwrap_or_else(|| Value::Object(obj.clone()));
                let mut args = args.as_object().cloned().ok_or_else(|| format!("第 {} 步 args 必须是对象", i + 1))?;
                if let Some(s) = p.serial.as_deref() { if !s.is_empty() { args.entry("serial").or_insert_with(|| json!(s)); } }
                if let Ok(s) = std::env::var("QGENIE_SESSION") { if !s.is_empty() { args.entry("session").or_insert_with(|| json!(s)); } }
                let value = client.invoke(&cmd, Value::Object(args))?;
                results.push(json!({"step": i + 1, "cmd": cmd, "result": value}));
            }
            Ok(emit_val(json!({"ok":true,"steps":results})))
        }
        "ping" | "status" => {
            let devs = client.invoke("list_devices", json!({}))?;
            let online = devs
                .as_array()
                .map(|a| a.iter().filter(|d| d.get("state").and_then(|x| x.as_str()) == Some("device")).count())
                .unwrap_or(0);
            let out = json!({
                "ok": true,
                "url": client.base_url,
                "version": env!("CARGO_PKG_VERSION"),
                "online_devices": online,
            });
            if p.json_out {
                Ok(serde_json::to_string_pretty(&out).unwrap_or_default())
            } else {
                Ok(format!("Qgenie v{} ready at {} ({online} device(s) online)", env!("CARGO_PKG_VERSION"), client.base_url))
            }
        }
        "devices" | "ls" => {
            let devs = client.invoke("list_devices", json!({}))?;
            let show_all = has_flag(&p.rest, &["--all", "-a"]);
            if p.json_out {
                if show_all {
                    let avds = client.invoke("list_avds", json!({})).unwrap_or(json!([]));
                    return Ok(serde_json::to_string_pretty(&json!({ "devices": devs, "avds": avds })).unwrap_or_default());
                }
                return Ok(serde_json::to_string_pretty(&devs).unwrap_or_default());
            }
            let mut lines = Vec::new();
            if let Some(arr) = devs.as_array() {
                for d in arr {
                    let ser = d.get("serial").and_then(|v| v.as_str()).unwrap_or("");
                    let st = d.get("state").and_then(|v| v.as_str()).unwrap_or("");
                    let kind = d.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    let name = d.get("avd").and_then(|v| v.as_str()).unwrap_or("");
                    let api = d.get("api").and_then(|v| v.as_str()).unwrap_or("");
                    let w = d.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                    let h = d.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                    let mut extra = Vec::new();
                    if !kind.is_empty() { extra.push(kind.to_string()); }
                    if !name.is_empty() { extra.push(name.to_string()); }
                    if !api.is_empty() { extra.push(format!("Android {api}")); }
                    if w > 0 && h > 0 { extra.push(format!("{w}x{h}")); }
                    lines.push(format!("{ser}\t{st}\t{}", extra.join(" · ")));
                }
            }
            if lines.is_empty() {
                lines.push("(no online devices)".into());
            }
            if show_all {
                if let Ok(avds) = client.invoke("list_avds", json!({})) {
                    if let Some(arr) = avds.as_array() {
                        lines.push(String::new());
                        lines.push("Configured AVDs / Remotes:".into());
                        for a in arr {
                            let nm = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let kd = a.get("kind").and_then(|v| v.as_str()).unwrap_or("local");
                            let api = a.get("api").and_then(|v| v.as_str()).unwrap_or("");
                            lines.push(format!("  - {nm} ({kd}, API {api})"));
                        }
                    }
                }
            }
            Ok(lines.join("\n"))
        }
        "activity" | "act" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let v = client.invoke("debug_activity", json!({ "serial": serial }))?;
            Ok(emit_val(v))
        }
        "screen" | "tree" | "ui" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let max = flag_val(&p.rest, &["--max"])
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(200);
            let fresh = !has_flag(&p.rest, &["--cached"]);
            let v = client.invoke("ui_tree", json!({ "serial": serial, "max": max, "fresh": fresh }))?;
            if p.json_out {
                Ok(serde_json::to_string_pretty(&v).unwrap_or_default())
            } else {
                Ok(format_ui_tree_compact(&v))
            }
        }
        "wait" => {
            let text = p.rest.join(" ");
            let v = client.invoke("ctl_wait", json!({"serial": p.serial, "text":text}))?;
            Ok(emit_val(v))
        }
        "find" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let text = p.rest.join(" ").trim().to_string();
            if text.is_empty() {
                return Err("用法: Qgenie ctl find <文本/描述/id>".into());
            }
            let v = client.invoke("ui_find", json!({ "serial": serial, "text": text }))?;
            Ok(emit_val(v))
        }
        "tap" | "click" => {
            let serial = p.serial.as_deref().unwrap_or("");
            if let Some(txt) = flag_val(&p.rest, &["--text", "-t"]) {
                let v = client.invoke("ctl_tap", json!({ "serial": serial, "text": txt }))?;
                return Ok(emit_val(v));
            }
            let pos = positional_args(&p.rest, &["--text", "-t"]);
            if pos.len() < 2 {
                return Err("用法: Qgenie ctl tap <x> <y>  或  Qgenie ctl tap --text \"登录\"".into());
            }
            let x: i32 = pos[0].parse().map_err(|_| format!("无效 x 坐标: {}", pos[0]))?;
            let y: i32 = pos[1].parse().map_err(|_| format!("无效 y 坐标: {}", pos[1]))?;
            let v = client.invoke("ctl_tap", json!({ "serial": serial, "x": x, "y": y }))?;
            Ok(emit_val(v))
        }
        "swipe" | "scroll" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let pos = positional_args(&p.rest, &[]);
            if pos.len() < 4 {
                return Err("用法: Qgenie ctl swipe <x1> <y1> <x2> <y2> [duration_ms]".into());
            }
            let x1: i32 = pos[0].parse().map_err(|_| "无效 x1")?;
            let y1: i32 = pos[1].parse().map_err(|_| "无效 y1")?;
            let x2: i32 = pos[2].parse().map_err(|_| "无效 x2")?;
            let y2: i32 = pos[3].parse().map_err(|_| "无效 y2")?;
            let ms: u32 = pos.get(4).and_then(|s| s.parse().ok()).unwrap_or(300);
            let v = client.invoke(
                "ctl_swipe",
                json!({ "serial": serial, "x1": x1, "y1": y1, "x2": x2, "y2": y2, "ms": ms }),
            )?;
            Ok(emit_val(v))
        }
        "type" | "input" | "text" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let text = p.rest.join(" ");
            if text.is_empty() {
                return Err("用法: Qgenie ctl type <要输入的文字>".into());
            }
            let v = client.invoke("ctl_type", json!({ "serial": serial, "text": text }))?;
            Ok(emit_val(v))
        }
        "key" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let raw = p.rest.first().ok_or("用法: Qgenie ctl key <back|home|recents|enter|KEYCODE_*>")?;
            let code = normalize_keycode(raw);
            let _ = client.invoke("device_action", json!({ "serial": serial, "action": "key", "arg": code }))?;
            if p.json_out {
                Ok(json!({ "ok": true, "key": code }).to_string())
            } else {
                Ok(format!("sent {code}"))
            }
        }
        "open" | "launch" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let target = p.rest.join(" ").trim().to_string();
            if target.is_empty() {
                return Err("用法: Qgenie ctl open <包名 或 deeplink URI>".into());
            }
            let v = client.invoke("ctl_open", json!({ "serial": serial, "target": target }))?;
            Ok(emit_val(v))
        }
        "shot" | "screenshot" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let out_path = p.rest.first().cloned();
            let v = client.invoke("ctl_shot", json!({ "serial": serial, "path": out_path }))?;
            Ok(emit_val(v))
        }
        "install" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let apk = p.rest.join(" ").trim().to_string();
            if apk.is_empty() {
                return Err("用法: Qgenie ctl install <本地.apk路径>".into());
            }
            let abs = Path::new(&apk)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(&apk));
            let v = client.invoke(
                "ctl_install",
                json!({ "serial": serial, "path": abs.to_string_lossy().to_string() }),
            )?;
            Ok(emit_val(v))
        }
        "logs" | "logcat" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let pkg = flag_val(&p.rest, &["--pkg", "-p"]);
            let level = flag_val(&p.rest, &["--level", "-l"]);
            let pattern = flag_val(&p.rest, &["--pattern", "--grep", "-g"]);
            let limit = flag_val(&p.rest, &["--limit", "-n"])
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(120);
            let v = client.invoke(
                "debug_logs",
                json!({
                    "serial": serial,
                    "pkg": pkg,
                    "level": level,
                    "pattern": pattern,
                    "limit": limit,
                }),
            )?;
            Ok(emit_val(v))
        }
        "crash" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let v = client.invoke("debug_crash", json!({ "serial": serial }))?;
            Ok(emit_val(v))
        }
        "shell" | "sh" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let cmd = p.rest.join(" ").trim().to_string();
            if cmd.is_empty() {
                return Err("用法: Qgenie ctl shell <设备命令>".into());
            }
            let v = client.invoke("ctl_shell", json!({ "serial": serial, "cmd": cmd }))?;
            Ok(emit_val(v))
        }
        "screen-power" | "screenpower" => {
            let serial = p.serial.as_deref().unwrap_or("");
            let mode = p.rest.first().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            let on = match mode.as_str() {
                "on" | "1" | "true" | "wake" => true,
                "off" | "0" | "false" | "sleep" => false,
                _ => return Err("用法: Qgenie ctl screen-power <on|off>".into()),
            };
            let _ = client.invoke("device_screen_power", json!({ "serial": serial, "on": on }))?;
            Ok(if on { "display power ON".into() } else { "display power OFF".into() })
        }
        other => Err(format!("未知子命令 `{other}`。运行 `Qgenie ctl help` 查看可用命令。")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli参数与按键别名解析正确() {
        let args: Vec<String> = vec![
            "-s", "R5CW123", "--json", "tap", "--text", "登录",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let p = parse_cli_args(&args);
        assert_eq!(p.serial.as_deref(), Some("R5CW123"));
        assert!(p.json_out);
        assert_eq!(p.subcmd, "tap");
        assert_eq!(p.rest, vec!["--text", "登录"]);

        assert_eq!(normalize_keycode("back"), "KEYCODE_BACK");
        assert_eq!(normalize_keycode("home"), "KEYCODE_HOME");
        assert_eq!(normalize_keycode("recents"), "KEYCODE_APP_SWITCH");
        assert_eq!(normalize_keycode("KEYCODE_ENTER"), "KEYCODE_ENTER");
        assert_eq!(parse_http_url("http://127.0.0.1:8765/mcp").unwrap(), ("127.0.0.1".into(), 8765, "/mcp".into()));
    }

    #[test]
    fn 五大外部agent导出路径完整且写入skill_md与脚本() {
        let targets = list_export_targets();
        let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["claude", "cursor", "codex", "dsh", "antigravity"]);
        assert!(targets[0].skill_file.contains(".claude"));
        assert!(targets[1].skill_file.contains(".cursor"));
        assert!(targets[2].skill_file.contains("skills"));
        assert!(targets[3].skill_file.contains("skills"));
        assert!(targets[4].skill_file.contains(".gemini"));

        let tmp = std::env::temp_dir().join(format!("qgenie-export-skill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let md_path = export_skill_to_root(&tmp, "D:/tools/Qgenie.exe").expect("应成功导出 SKILL.md");
        let content = fs::read_to_string(&md_path).unwrap();
        assert!(content.contains("name: qgenie-android"));
        assert!(content.contains("whenToUse:"));
        assert!(content.contains("D:/tools/Qgenie.exe"));
        assert!(content.contains("ctl screen"));
        assert!(tmp.join("qgenie-android").join("scripts").join("qgenie-ctl.cmd").is_file());
        let _ = fs::remove_dir_all(&tmp);
    }
}
