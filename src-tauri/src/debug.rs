//! 调试支撑：logcat、崩溃摘要、设备信息、现场快照。
//!
//! 为什么单独一个模块：这些是"看真相"的能力，和"操作设备"（点击/注入）是两回事。
//! 它们既给人看（调试面板），也给 agent 用（logs / crash 工具），
//! 所以逻辑只写一份，两处共用同一套过滤规则——避免"面板能看到、agent 看不到"的割裂。

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// 日志查询参数。全部可选，不传就是"最近 200 行、不过滤"。
#[derive(Default, Clone, Debug)]
pub struct LogQuery {
    /// 关键字（大小写不敏感，匹配整行）
    pub pattern: Option<String>,
    /// 包名：转成 pid 过滤，只看这个应用的日志
    pub pkg: Option<String>,
    /// 最低级别：V/D/I/W/E/F 之一
    pub level: Option<char>,
    /// 最多回多少行
    pub limit: usize,
    /// 缓冲区：main / crash / system
    pub buffer: Option<String>,
}

fn sh(adb: &str, serial: &str, cmd: &str) -> Result<String, String> {
    let mut c = crate::host::background(adb);
    c.args(["-s", serial, "shell", cmd]);
    crate::platform::configure(&mut c);
    let out = c.output().map_err(|e| format!("adb 调用失败: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).replace('\r', ""))
}

/// 校验包名字符，避免拼入 shell 命令时注入。
pub fn is_valid_pkg(pkg: &str) -> bool {
    let p = pkg.trim();
    !p.is_empty()
        && p.len() <= 160
        && p.contains('.')
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// 查询包名当前对应的全部进程 PID（支持多进程 App）。
pub fn pkg_pids(adb: &str, serial: &str, pkg: &str) -> Vec<String> {
    let p = pkg.trim();
    if !is_valid_pkg(p) {
        return Vec::new();
    }
    let Ok(out) = sh(adb, serial, &format!("pidof {p}")) else {
        return Vec::new();
    };
    out.split_whitespace()
        .filter(|tok| tok.chars().all(|c| c.is_ascii_digit()))
        .map(|s| s.to_string())
        .collect()
}

/* ---------- 实时流式 Logcat（开发者抽屉专用） ---------- */

const MAX_LOGCAT_LINES: usize = 3000;

#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct LogcatEntry {
    pub seq: u64,
    pub ts: String,
    pub pid: String,
    pub tid: String,
    /// V / D / I / W / E / F；续行（如堆栈缩进行）为空串
    pub level: String,
    pub tag: String,
    pub msg: String,
    pub raw: String,
    pub cont: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct LogcatPoll {
    pub running: bool,
    pub next_seq: u64,
    pub dropped: bool,
    pub entries: Vec<LogcatEntry>,
}

/// 解析一条 `adb logcat -v threadtime` 日志行：
/// `MM-DD HH:MM:SS.mmm  PID  TID L TAG : message`
/// 无法识别为标准头部的行视为续行（`cont=true`，例如 Java 异常堆栈或 `--------- beginning of ...`）。
pub fn parse_logcat_line(seq: u64, line: &str) -> LogcatEntry {
    let raw = line.trim_end_matches(&['\r', '\n'][..]).to_string();
    let bytes = raw.as_bytes();
    // 快速解析前 5 个空白分隔字段，保留 TAG 与 message 原样（TAG 里允许含空格）
    let mut idx = 0usize;
    let mut fields: [(usize, usize); 5] = [(0, 0); 5];
    let mut found = 0usize;
    while found < 5 && idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let start = idx;
        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        fields[found] = (start, idx);
        found += 1;
    }
    if found == 5 {
        let date = &raw[fields[0].0..fields[0].1];
        let time = &raw[fields[1].0..fields[1].1];
        let pid = &raw[fields[2].0..fields[2].1];
        let tid = &raw[fields[3].0..fields[3].1];
        let lv = &raw[fields[4].0..fields[4].1];
        let valid_lv = lv.len() == 1 && matches!(lv.as_bytes()[0], b'V' | b'D' | b'I' | b'W' | b'E' | b'F' | b'S');
        let valid_date = date.len() == 5 && date.as_bytes()[2] == b'-';
        let valid_pid = !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit());
        if valid_lv && valid_date && valid_pid {
            let rest = raw[fields[4].1..].trim_start();
            let (tag, msg) = if let Some(pos) = rest.find(": ") {
                (rest[..pos].trim().to_string(), rest[pos + 2..].to_string())
            } else if let Some(pos) = rest.find(':') {
                (rest[..pos].trim().to_string(), rest[pos + 1..].trim_start().to_string())
            } else {
                (String::new(), rest.to_string())
            };
            return LogcatEntry {
                seq,
                ts: format!("{date} {time}"),
                pid: pid.to_string(),
                tid: tid.to_string(),
                level: lv.to_string(),
                tag,
                msg,
                raw,
                cont: false,
            };
        }
    }
    LogcatEntry {
        seq,
        ts: String::new(),
        pid: String::new(),
        tid: String::new(),
        level: String::new(),
        tag: String::new(),
        msg: raw.clone(),
        raw,
        cont: true,
    }
}

struct LogcatSlot {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    buf: Arc<Mutex<VecDeque<LogcatEntry>>>,
    seq: Arc<AtomicU64>,
}

static LOGCAT_STREAMS: OnceLock<Mutex<HashMap<String, LogcatSlot>>> = OnceLock::new();

fn logcat_streams() -> &'static Mutex<HashMap<String, LogcatSlot>> {
    LOGCAT_STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn kill_logcat_slot(slot: &LogcatSlot) {
    slot.stop.store(true, Ordering::Relaxed);
    slot.alive.store(false, Ordering::Relaxed);
    if let Ok(mut g) = slot.child.lock() {
        if let Some(mut c) = g.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// 启动指定设备的实时 logcat 读线程（幂等：已在跑时直接复用现有流）。
pub fn logcat_stream_start(adb: &str, serial: &str) -> Result<u64, String> {
    {
        let g = logcat_streams().lock().unwrap();
        if let Some(slot) = g.get(serial) {
            if slot.alive.load(Ordering::Relaxed) && !slot.stop.load(Ordering::Relaxed) {
                return Ok(slot.seq.load(Ordering::Relaxed));
            }
        }
    }
    logcat_stream_stop(serial);

    let mut cmd = crate::host::background(adb);
    cmd.args(["-s", serial, "logcat", "-v", "threadtime", "-T", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::configure(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动实时 logcat 失败: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法读取 logcat 输出流".to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    let alive = Arc::new(AtomicBool::new(true));
    let buf = Arc::new(Mutex::new(VecDeque::<LogcatEntry>::with_capacity(512)));
    let seq = Arc::new(AtomicU64::new(0));
    let child_arc = Arc::new(Mutex::new(Some(child)));

    let slot = LogcatSlot {
        stop: stop.clone(),
        alive: alive.clone(),
        child: child_arc.clone(),
        buf: buf.clone(),
        seq: seq.clone(),
    };
    logcat_streams()
        .lock()
        .unwrap()
        .insert(serial.to_string(), slot);

    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let Ok(text) = line else { break };
            if text.trim().is_empty() {
                continue;
            }
            let next = seq.fetch_add(1, Ordering::Relaxed) + 1;
            let entry = parse_logcat_line(next, &text);
            if let Ok(mut b) = buf.lock() {
                if b.len() >= MAX_LOGCAT_LINES {
                    b.pop_front();
                }
                b.push_back(entry);
            }
        }
        alive.store(false, Ordering::Relaxed);
        if let Ok(mut g) = child_arc.lock() {
            if let Some(mut c) = g.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    });

    Ok(0)
}

/// 增量拉取指定 serial 自 `since_seq` 之后的新增日志行（纯内存读取，<0.1ms，不 fork adb）。
pub fn logcat_stream_poll(serial: &str, since_seq: u64, limit: usize) -> LogcatPoll {
    let limit = limit.clamp(1, 1500);
    let g = logcat_streams().lock().unwrap();
    let Some(slot) = g.get(serial) else {
        return LogcatPoll {
            running: false,
            next_seq: since_seq,
            dropped: false,
            entries: Vec::new(),
        };
    };
    let running = slot.alive.load(Ordering::Relaxed) && !slot.stop.load(Ordering::Relaxed);
    let cur_seq = slot.seq.load(Ordering::Relaxed);
    let b = slot.buf.lock().unwrap();
    let oldest = b.front().map(|e| e.seq).unwrap_or(cur_seq);
    let dropped = since_seq > 0 && oldest > since_seq + 1;
    let mut entries = Vec::new();
    for e in b.iter() {
        if e.seq > since_seq {
            entries.push(e.clone());
            if entries.len() >= limit {
                break;
            }
        }
    }
    let next_seq = entries.last().map(|e| e.seq).unwrap_or(cur_seq.max(since_seq));
    LogcatPoll {
        running,
        next_seq,
        dropped,
        entries,
    }
}

/// 停止指定设备的实时 logcat 流并回收子进程。
pub fn logcat_stream_stop(serial: &str) {
    let removed = logcat_streams().lock().unwrap().remove(serial);
    if let Some(slot) = removed {
        kill_logcat_slot(&slot);
    }
}

/// 退出应用时收尾全部实时 logcat 子进程，不留孤儿 adb。
pub fn stop_all_logcats() {
    let drained: Vec<LogcatSlot> = logcat_streams()
        .lock()
        .unwrap()
        .drain()
        .map(|(_, v)| v)
        .collect();
    for slot in drained {
        kill_logcat_slot(&slot);
    }
}

/// 清空设备端 logcat 环形缓冲区（`adb logcat -c`）并同步清空内存中的实时流缓存。
pub fn clear_logs(adb: &str, serial: &str) -> Result<(), String> {
    let mut c = crate::host::background(adb);
    c.args(["-s", serial, "logcat", "-c"]);
    crate::platform::configure(&mut c);
    let out = c.output().map_err(|e| format!("清空 logcat 失败: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !err.is_empty() {
            return Err(format!("清空 logcat 失败: {err}"));
        }
    }
    if let Ok(g) = logcat_streams().lock() {
        if let Some(slot) = g.get(serial) {
            if let Ok(mut b) = slot.buf.lock() {
                b.clear();
            }
        }
    }
    Ok(())
}

/// 包名 → pid。应用没在跑返回 None。
fn pid_of(adb: &str, serial: &str, pkg: &str) -> Option<String> {
    if !is_valid_pkg(pkg){return None;}
    let out = sh(adb, serial, &format!("pidof {}", pkg)).ok()?;
    let p = out.trim().split_whitespace().next()?.to_string();
    if p.is_empty() || !p.bytes().all(|b|b.is_ascii_digit()) { None } else { Some(p) }
}

/// threadtime 格式的级别字符位置：`MM-DD HH:MM:SS.mmm  PID  TID L TAG : msg`
/// 取那一列，比正则快也不用依赖正则库。
fn line_level(line: &str) -> Option<char> {
    let mut parts = line.split_whitespace();
    let _date = parts.next()?;
    let _time = parts.next()?;
    let _pid = parts.next()?;
    let _tid = parts.next()?;
    let lv = parts.next()?;
    lv.chars().next()
}

fn level_rank(c: char) -> u8 {
    match c {
        'V' => 1,
        'D' => 2,
        'I' => 3,
        'W' => 4,
        'E' => 5,
        'F' => 6,
        _ => 0,
    }
}

/// 读 logcat。
pub fn logcat(adb: &str, serial: &str, q: &LogQuery) -> Result<String, String> {
    timed_logs(adb,serial,q,None)
}
pub fn timed_logs(adb:&str,serial:&str,q:&LogQuery,since:Option<std::time::Duration>)->Result<String,String>{
    let limit = q.limit.clamp(1, 2000);
    let buf = q.buffer.clone().unwrap_or_else(|| "main".into());
    // -d 取完就退出，-t N 只要最近 N 行，-v threadtime 带时间戳和级别
    if !matches!(buf.as_str(),"main"|"system"|"events"|"crash"|"all"){return Err("未知日志缓冲区".into());}
    let mut cmd = format!("logcat -d -v threadtime -b {buf}");
    if since.is_none(){cmd.push_str(&format!(" -t {}", limit.max(200)));}
    if let Some(pkg) = q.pkg.as_ref().filter(|p| !p.trim().is_empty()) {
        match pid_of(adb, serial, pkg.trim()) {
            Some(pid) => cmd.push_str(&format!(" --pid={pid}")),
            None => {
                return Ok(format!(
                    "{pkg} 现在没在运行（拿不到 pid）。可以先启动它，或者去掉包名过滤看全局日志。"
                ))
            }
        }
    }
    if let Some(window)=since{
        cmd.push_str(&format!(" -T {} | tail -n {}",log_time(adb,serial,window)?,limit.max(500)));
    }
    let raw = sh(adb, serial, &cmd)?;
    if raw.trim().is_empty() {
        return Ok("这段缓冲区里没有日志。".into());
    }

    let min_rank = q.level.map(level_rank).unwrap_or(0);
    let needle = q
        .pattern
        .as_ref()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty());

    let mut hits: Vec<&str> = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // 续行（堆栈等）没有级别列，属于上一条，跟着上一条走
        let is_cont = line_level(line).is_none();
        if !is_cont {
            if min_rank > 0 && level_rank(line_level(line).unwrap_or('V')) < min_rank {
                continue;
            }
            if let Some(n) = needle.as_ref() {
                if !line.to_lowercase().contains(n.as_str()) {
                    continue;
                }
            }
        } else if hits.is_empty() {
            continue; // 开头就是续行，说明父行被过滤了
        }
        hits.push(line);
    }

    if hits.is_empty() {
        return Ok("没有匹配的日志。可以放宽级别或去掉关键字再试。".into());
    }
    let shown = hits.len().min(limit);
    let start = hits.len() - shown;
    let body = hits[start..].join("\n");
    Ok(format!(
        "最近 {shown} 行（共匹配 {} 行，缓冲区 {buf}）：\n{body}",
        hits.len()
    ))
}

/// 崩溃摘要：crash 缓冲区里最近的 FATAL / ANR。
pub fn crash(adb: &str, serial: &str) -> Result<String, String> {
    let raw = sh(adb, serial, "logcat -d -v threadtime -b crash -t 400")?;
    if raw.trim().is_empty() {
        return Ok("crash 缓冲区是空的——这台设备最近没有崩溃记录。".into());
    }
    /* 只保留「FATAL EXCEPTION」「ANR in」「Native crash」这些真正的死亡事件，
       连同后面紧跟的缩进行（堆栈）。crash 缓冲区里也会有普通 E 级别日志，不该混进来。 */
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in raw.lines() {
        let head = line.contains("FATAL EXCEPTION")
            || line.contains("ANR in ")
            || line.contains("Fatal signal")
            || line.contains("Native crash")
            || line.contains("Force finishing");
        if head {
            blocks.push(vec![line]);
        } else if let Some(last) = blocks.last_mut() {
            /* 崩溃之后的行全部收下——堆栈既有无缩进的 Java 帧，
               也有带级别列的 `F DEBUG : #00 pc ...`，靠缩进判断会漏掉后者。
               单次最多 40 行，避免长堆栈撑爆上下文。 */
            if last.len() < 40 {
                last.push(line);
            }
        }
    }
    if blocks.is_empty() {
        return Ok(format!(
            "crash 缓冲区里有 {} 行日志，但没有崩溃/ANR 事件。",
            raw.lines().count()
        ));
    }
    let cut = blocks.len().saturating_sub(3);
    let mut out = String::from("最近的崩溃 / ANR：\n");
    for (i, b) in blocks[cut..].iter().enumerate() {
        // 单次最多 40 行，避免一个长堆栈把上下文撑爆
        let body: Vec<&&str> = b.iter().take(40).collect();
        out.push_str(&format!(
            "\n--- 第 {} 次 ---\n{}\n",
            i + 1,
            body.iter().map(|s| **s).collect::<Vec<_>>().join("\n")
        ));
    }
    Ok(out)
}

/// 当前下载走不走代理。下载失败时第一个该确认的就是这个。
fn proxy_label() -> String {
    let cfg = crate::host::proxy_cfg();
    match cfg.mode {
        crate::host::ProxyMode::Off => "已关闭（直连）".to_string(),
        crate::host::ProxyMode::Custom => {
            let disp = crate::host::mask_proxy_url(&cfg.url);
            if disp.is_empty() {
                "自定义（未填写地址，按直连处理）".to_string()
            } else if crate::host::active_proxy().is_some() {
                format!("{disp}（自定义 · 已启用）")
            } else {
                format!("{disp}（自定义 · 端口不通，按直连处理）")
            }
        }
        crate::host::ProxyMode::Auto => {
            /* 要区分"配了"和"通了"：很多人的代理配置留着但软件没开，
               只看配置会显示"走代理"，实际全部直连——上一版就是这么误导的。 */
            match (crate::host::system_proxy(), crate::host::active_proxy()) {
                (Some((p, _)), Some(_)) => format!("{}（自动 · 已启用）", crate::host::mask_proxy_url(&p)),
                (Some((p, _)), None) => format!("{}（自动 · 端口不通，按直连处理）", crate::host::mask_proxy_url(&p)),
                (None, _) => "自动（系统未开启代理，直连）".to_string(),
            }
        }
    }
}

/// 设备画像：查问题前先知道跑在什么环境里。
pub fn info(adb: &str, serial: &str) -> Result<String, String> {
    let get = |k: &str| {
        sh(adb, serial, &format!("getprop {k}"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let model = get("ro.product.model");
    let brand = get("ro.product.brand");
    let release = get("ro.build.version.release");
    let sdk = get("ro.build.version.sdk");
    let abi = get("ro.product.cpu.abilist");
    let size = sh(adb, serial, "wm size").unwrap_or_default();
    let density = sh(adb, serial, "wm density").unwrap_or_default();
    let battery = sh(adb, serial, "dumpsys battery | grep -E 'level|status'")
        .unwrap_or_default()
        .trim()
        .replace('\n', "  ");
    let storage = sh(adb, serial, "df /data | tail -1").unwrap_or_default();

    Ok(format!(
        "型号：{brand} {model}\nAndroid：{release}（API {sdk}）\nABI：{abi}\n\
         屏幕：{} / {}\n电池：{battery}\n存储：{}
下载代理：{}
设备内代理：{}",
        size.trim(),
        density.trim(),
        storage.trim(),
        proxy_label(),
        {
            let v = sh(adb, serial, "settings get global http_proxy").unwrap_or_default();
            let v = v.trim().to_string();
            if v.is_empty() || v == "null" || v == ":0" {
                "未设置（直连）".to_string()
            } else {
                v
            }
        }
    ))
}

/// 从一个 `dumpsys package` 的输出里能挖出来的"应用画像"。
#[derive(Default, Debug, PartialEq)]
pub struct AppSurface {
    pub version_name: String,
    pub version_code: String,
    pub min_sdk: String,
    pub target_sdk: String,
    pub launcher: Option<String>,
    /// scheme → 处理它的组件（去重后）
    pub schemes: Vec<(String, Vec<String>)>,
    /// 非数据 action（MAIN / 推送 / 分享等）→ 组件
    pub actions: Vec<(String, Vec<String>)>,
    /// scheme → 该 scheme 下声明过的路径模板（GLOB），例如 /video/.*
    pub paths: Vec<(String, Vec<String>)>,
    /// 网页域名 → 该域名下声明的路径模板。这是**最通用**的入口：
    /// 模型对各家网站的 URL 结构本来就熟，比私有 scheme 好猜得多。
    pub web_hosts: Vec<(String, Vec<String>)>,
}

fn push_unique(list: &mut Vec<String>, v: &str) {
    if !list.iter().any(|x| x == v) {
        list.push(v.to_string());
    }
}

/// 解析 `dumpsys package <pkg>`。
///
/// 实测格式（Android 16）：
/// ```text
/// Activity Resolver Table:
///   Schemes:
///       bilibili:
///         2d1ade5 tv.danmaku.bili/.ui.intent.IntentHandlerActivity filter 106fb88
///           Action: "android.intent.action.VIEW"
///   Non-Data Actions:
///       android.intent.action.MAIN:
///         fe87c85 tv.danmaku.bili/.MainActivityV2 filter fcbbada
/// ```
/// 只认「活动解析表」这一段：里面是**有 intent-filter 的**组件，
/// 也就是"这个 app 能被哪些意图唤起"——正是我们要的入口清单。
pub fn parse_package_dump(text: &str) -> AppSurface {
    let mut out = AppSurface::default();
    let mut in_activity = false;
    let mut group: Option<&'static str> = None; // "scheme" | "action"
    let mut key = String::new();
    // 当前这条 filter 里攒到的域名和路径（http/https 才用得上）
    let mut cur_hosts: Vec<String> = Vec::new();
    let mut cur_paths: Vec<String> = Vec::new();
    let mut web_hosts: Vec<(String, Vec<String>)> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();

        if trimmed == "Activity Resolver Table:" {
            in_activity = true;
            continue;
        }
        if trimmed == "Receiver Resolver Table:" || trimmed == "Service Resolver Table:" {
            in_activity = false;
            continue;
        }
        if !in_activity {
            // 版本信息在后面的 Packages 段里
            if let Some(v) = trimmed.strip_prefix("versionName=") {
                out.version_name = v.trim().to_string();
            } else if let Some(v) = trimmed.strip_prefix("versionCode=") {
                let code = v.split_whitespace().next().unwrap_or("").to_string();
                out.version_code = code;
                for part in v.split_whitespace() {
                    if let Some(x) = part.strip_prefix("minSdk=") {
                        out.min_sdk = x.to_string();
                    } else if let Some(x) = part.strip_prefix("targetSdk=") {
                        out.target_sdk = x.to_string();
                    }
                }
            }
            continue;
        }

        if indent == 2 && trimmed == "Schemes:" {
            group = Some("scheme");
            continue;
        }
        if indent == 2 && trimmed == "Non-Data Actions:" {
            group = Some("action");
            continue;
        }
        // 6 空格 + 以冒号结尾 = 一个分组键（scheme 或 action 名）
        if indent == 6 && trimmed.ends_with(':') {
            key = trimmed.trim_end_matches(':').to_string();
            cur_hosts.clear();
            cur_paths.clear();
            continue;
        }
        // 域名：`          Authority: "www.bilibili.com": -1`
        if indent >= 10 && group == Some("scheme") && (key == "http" || key == "https") {
            /* 只收网页的 authority。私有 scheme 也有 authority（bilibili://search?kw= 里的 search
               就是 authority），不收的话会冒出一堆 search/space/video 这种假域名。 */
            if let Some(rest) = trimmed.strip_prefix("Authority: ") {
                if let Some(host) = rest.split('"').nth(1) {
                    let h = host.trim().to_string();
                    /* 必须是"像域名"的东西：带点、末段是 >=2 位字母的 TLD。
                       实测 B站 会在 http filter 里塞 cheese / feed / mall 这种短词
                       （大概是同一 filter 里同时声明了私有 scheme），不过滤就会冒出假域名。 */
                    let looks_like_domain = h.split('.').count() >= 2
                        && h.rsplit('.').next().map(|t| {
                            t.len() >= 2 && t.chars().all(|c| c.is_ascii_alphabetic())
                        }).unwrap_or(false);
                    if looks_like_domain && !cur_hosts.iter().any(|x| x == &h) {
                        cur_hosts.push(h);
                    }
                }
                continue;
            }
        }
        // 路径模板：`          Path: "PatternMatcher{GLOB: /video/.*}"`
        if indent >= 10 && trimmed.starts_with("Path: ") && group == Some("scheme") {
            if let Some(beg) = trimmed.find("GLOB: ") {
                let mut pat = trimmed[beg + 6..].trim().to_string();
                if let Some(end) = pat.find('}') {
                    pat.truncate(end);
                }
                let pat = pat.trim_matches('"').trim().to_string();
                if !pat.is_empty() {
                    if let Some(slot) = out.paths.iter_mut().find(|(k, _)| k == &key) {
                        push_unique(&mut slot.1, &pat);
                    } else {
                        out.paths.push((key.clone(), vec![pat.clone()]));
                    }
                    push_unique(&mut cur_paths, &pat);
                }
            }
            continue;
        }
        // 8 空格 + 带 " filter " = 一个组件条目：`<hash> <pkg>/<cls> filter <hash>`
        // 每条 filter 是独立的（自己带 scheme/authority/path），换条之前先把上一条落库
        if indent >= 8 && trimmed.contains(" filter ") {
            // 上一条 filter 收尾：把它的域名和路径配起来
            if !cur_hosts.is_empty() {
                for h in cur_hosts.drain(..) {
                    let slot = web_hosts.iter_mut().find(|(k, _)| k == &h);
                    match slot {
                        Some((_, v)) => {
                            for p in cur_paths.iter() {
                                push_unique(v, p);
                            }
                        }
                        None => web_hosts.push((h, cur_paths.clone())),
                    }
                }
            }
            cur_paths.clear();
            let mut it = trimmed.split_whitespace();
            let _hash = it.next();
            if let Some(comp) = it.next() {
                let Some(g) = group else { continue };
                let bucket = if g == "scheme" {
                    &mut out.schemes
                } else {
                    &mut out.actions
                };
                if let Some(slot) = bucket.iter_mut().find(|(k, _)| k == &key) {
                    push_unique(&mut slot.1, comp);
                } else {
                    bucket.push((key.clone(), vec![comp.to_string()]));
                }
            }
        }
    }

    /* 入口 Activity 先按 MAIN 兜底。
       注意不能只取 MAIN 组的第一个——很多应用（比如系统设置）有十几个 MAIN 入口
       （快捷方式、引导页、设置项），第一个往往不是启动器图标指向的那个。
       真正的启动页由调用方用 resolve-activity 精确查一次覆盖掉。 */
    if let Some((_, comps)) = out.actions.iter().find(|(k, _)| k == "android.intent.action.MAIN") {
        if let Some(c) = comps.first() {
            out.launcher = Some(c.clone());
        }
    }
    /* 排序原则：应用自己的、名字像人话的 scheme 最有用；
       支付回调 / 第三方 SDK 的那些（fb1158…、qwallet1009…）基本都是噪声，排到最后。 */
    // 最后一条 filter 也要落库
    if !cur_hosts.is_empty() {
        for h in cur_hosts.drain(..) {
            let slot = web_hosts.iter_mut().find(|(k, _)| k == &h);
            match slot {
                Some((_, v)) => {
                    for p in cur_paths.iter() {
                        push_unique(v, p);
                    }
                }
                None => web_hosts.push((h, cur_paths.clone())),
            }
        }
    }
    // 域名按"声明次数"没法统计，这里按路径数排，路径多的通常是主站
    web_hosts.sort_by_key(|(h, v)| (std::cmp::Reverse(v.len()), h.clone()));
    out.web_hosts = web_hosts;

    let path_count = |k: &str| -> usize {
        out.paths.iter().find(|(p, _)| p == k).map(|(_, v)| v.len()).unwrap_or(0)
    };
    out.schemes.sort_by_key(|(k, _)| {
        let web = k == "http" || k == "https";
        let hexish = k.len() >= 8 && k.chars().all(|c| c.is_ascii_hexdigit());
        let digit_heavy = k.chars().filter(|c| c.is_ascii_digit()).count() > 3 || k.len() > 14;
        // 路径模板越多越像"正经入口"：bilibili:// 有几十条，支付回调基本没有
        (web, hexish || digit_heavy, std::cmp::Reverse(path_count(k)), k.clone())
    });
    out
}

/// 这个 scheme 有没有"任意路径"兜底（`/.*` 或 `.*`）。
///
/// 意义很大：有兜底说明应用内部自己解析路径，**没写进清单的路径往往也能用**
/// （实测 `bilibili://search?keyword=美食` 直接落到搜索结果页，而它的清单里根本没有 /search）。
fn has_catch_all(paths: &[String]) -> bool {
    paths.iter().any(|p| p == "/.*" || p == ".*" || p == "/*")
}

fn short_cls(component: &str) -> String {
    // tv.danmaku.bili/.MainActivityV2 → .MainActivityV2；别的包就原样
    match component.split_once('/') {
        Some((pkg, cls)) => {
            let _ = pkg;
            cls.to_string()
        }
        None => component.to_string(),
    }
}

fn package_error(pkg: &str, success: bool, list: &str) -> &'static str {
    let mut lines = list.lines().map(str::trim).filter(|s| !s.is_empty());
    if !success || lines.any(|s| !s.starts_with("package:")) {
        "设备包管理器未就绪，请稍后重试"
    } else if list.lines().any(|s| s.trim().strip_prefix("package:") == Some(pkg)) {
        "应用已安装，但无法读取 APK 路径，请检查设备访问权限"
    } else {
        "当前用户未安装该应用，请先确认目标实例并安装指定构建，再开始测试"
    }
}

// Hash the installed base APK on-device. Never interpolate a caller-supplied filesystem path.
pub(crate) fn installed_build(adb:&str,serial:&str,pkg:&str)->Result<serde_json::Value,String>{
    if !is_valid_pkg(pkg)||pkg.trim()!=pkg||!pkg.starts_with(|c:char|c.is_ascii_alphabetic()){return Err("包名无效".into());}
    let budget = crate::ui::Budget::default();
    let query = |args: &[&str]| {
        let run = |parts: &[&str]| {
            let mut cmd = crate::host::background(adb);
            cmd.args(["-s", serial]).args(parts);
            budget.output_with_status(&mut cmd)
        };
        let output = run(&[&["shell"][..], args].concat())?;
        let text = String::from_utf8_lossy(&output.stdout);
        let checksum = args[0] == "sha256sum";
        let valid = if checksum { !text.trim().is_empty() } else { text.trim_start().starts_with("package:") };
        if output.status.success() && valid {
            return Ok(text.into_owned());
        }
        let state = run(&["get-state"])?;
        if !state.status.success() || state.stdout.trim_ascii() != b"device" {
            return Err("设备离线或未授权，请确认实例连接后重试".to_owned());
        }
        if checksum {
            return Err("设备不支持 sha256sum 或无权读取 APK，无法核对版本".into());
        }
        // pm path can exit 1 with no output for a missing package. Confirm with
        // an exact lookup before suggesting an install.
        let list = run(&["shell","pm","list","packages","--user","current",pkg])?;
        Err(package_error(pkg, list.status.success(), &String::from_utf8_lossy(&list.stdout)).to_owned())
    };
    let lookup = ["pm","path","--user","current",pkg];
    let paths=query(&lookup)?;
    let path=paths.lines().filter_map(|l|l.trim().strip_prefix("package:"))
        .find(|p|p.starts_with("/data/app/")&&p.ends_with("/base.apk")&&!p.contains("..")&&
            p.bytes().all(|c|c.is_ascii_alphanumeric()||b"/._-~=+".contains(&c))).ok_or("无法核对已安装的 APK")?;
    let result=query(&["sha256sum",path])?;
    let digest=result.split_whitespace().next().filter(|s|s.len()==64&&s.bytes().all(|c|c.is_ascii_hexdigit())).ok_or("设备无法读取 APK 摘要")?;
    if paths!=query(&lookup)?{return Err("核对期间安装版本变化".into());}
    Ok(serde_json::json!({"package":pkg,"sha256":digest,"artifact":crate::workshop::match_apk(pkg,digest)}))
}

/// 把应用画像整理成一段给模型读的文本。
pub fn app_info(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    let pkg = pkg.trim();
    if pkg.is_empty() {
        return Err("app_info 需要包名".into());
    }
    if !is_valid_pkg(pkg){return Err("需要合法包名".into());}
    let raw = sh(adb, serial, &format!("dumpsys package {}", pkg))?;
    if raw.trim().is_empty() || raw.contains("Unable to find package") {
        // 顺手给个候选，省得它靠猜包名
        let like = sh(
            adb,
            serial,
            &format!("pm list packages | grep -i {} | head -5", pkg),
        )
        .unwrap_or_default();
        let hint = if like.trim().is_empty() {
            "这台设备上没装这个包。包名可能写错了——用 check apps 加关键词查一下真实包名。".to_string()
        } else {
            format!("没找到 {pkg}，相近的有：\n{}", like.trim().replace("package:", "  "))
        };
        return Err(hint);
    }

    let mut s = parse_package_dump(&raw);
    // 用系统解析器问一次"点图标会开哪个"，比从 MAIN 组里猜准
    if let Ok(v) = sh(
        adb,
        serial,
        &format!(
            "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER {}",
            pkg
        ),
    ) {
        if let Some(line) = v.lines().rev().find(|l| l.contains('/')) {
            let comp = line.trim().to_string();
            if !comp.is_empty() {
                s.launcher = Some(comp);
            }
        }
    }
    if s.version_name.is_empty() && s.schemes.is_empty() && s.actions.is_empty() {
        return Err(format!("读到了 {pkg} 的信息，但没解析出入口（dumpsys 格式可能变了）"));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "{pkg}  {}\n",
        if s.version_name.is_empty() {
            "（版本未知）".to_string()
        } else {
            format!(
                "{}（code {}，minSdk {}，target {}）",
                s.version_name, s.version_code, s.min_sdk, s.target_sdk
            )
        }
    ));
    let granted=raw.lines().filter_map(|line|{
        let (name,rest)=line.trim().split_once(": granted=true")?;
        (name.starts_with("android.permission.") && !rest.contains("INSTALL_GRANTED")).then_some(name.trim_start_matches("android.permission."))
    }).take(18).collect::<Vec<_>>();
    if !granted.is_empty(){out.push_str(&format!("已授予（节选）：{}\n",granted.join("、")));}
    if let Some(l) = s.launcher.as_ref() {
        out.push_str(&format!("启动入口：{}\n", short_cls(l)));
    }

    let own: Vec<&(String, Vec<String>)> =
        s.schemes.iter().filter(|(k, _)| k != "http" && k != "https").collect();
    if !own.is_empty() {
        out.push_str("\n自有 scheme（可以直接跳转，比一层层点快）：\n");
        for (sch, comps) in own.iter().take(3) {
            let cls: Vec<String> = comps.iter().take(2).map(|c| short_cls(c)).collect();
            // 带几条路径模板，"视频详情"这类具体入口才拿得到
            let pats: Vec<String> = s
                .paths
                .iter()
                .find(|(k, _)| k == sch)
                .map(|(_, v)| {
                    let mut ps: Vec<&String> = v.iter().filter(|p| p.as_str() != "/.*").collect();
                    if ps.is_empty() {
                        ps = v.iter().collect();
                    }
                    ps.iter().take(4).map(|p| p.replace(".*", "…")).collect()
                })
                .unwrap_or_default();
            let tail = if pats.is_empty() {
                String::new()
            } else {
                format!("   路径：{}", pats.join("  "))
            };
            out.push_str(&format!("  {sch}://…  → {}{}\n", cls.join(", "), tail));
        }
        // 兜底路径要单独说：这是"清单之外也能试"的许可
        let catch_all: Vec<&str> = own
            .iter()
            .take(3)
            .filter(|(sch, _)| {
                s.paths
                    .iter()
                    .find(|(k, _)| k == sch)
                    .map(|(_, v)| has_catch_all(v))
                    .unwrap_or(false)
            })
            .map(|(sch, _)| sch.as_str())
            .collect();
        if !catch_all.is_empty() {
            out.push_str(&format!(
                "  （{} 有任意路径兜底：清单里没列出的路径通常也能用，比如 `{}://search?keyword=关键词`、`{}://space/数字id`，open 试一下就知道）\n",
                catch_all.join(" / "),
                catch_all[0],
                catch_all[0]
            ));
        }
        if own.len() > 3 {
            let rest: Vec<&str> = own.iter().skip(3).map(|(k, _)| k.as_str()).collect();
            out.push_str(&format!(
                "  另有 {} 个（多为支付/SDK 回调，一般用不到）：{}\n",
                rest.len(),
                rest.iter().take(4).cloned().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    let web: Vec<&(String, Vec<String>)> =
        s.schemes.iter().filter(|(k, _)| k == "http" || k == "https").collect();
    if !web.is_empty() {
        /* 这里给的是**域名 + 路径样例**，而不是干巴巴一句"支持 http"。
           理由：模型对各站 URL 长什么样本来就熟（b站视频是 /video/BV号），
           有了域名它自己就能拼链接——这比私有 scheme 通用得多，
           尤其是那些没声明任何自有 scheme 的应用。 */
        out.push_str("\n网页链接（点开直接落到应用内页面，最容易构造的一种入口）：\n");
        for (host, paths) in s.web_hosts.iter().take(3) {
            let ex: Vec<String> = paths
                .iter()
                .filter(|p| p.as_str() != "/.*" && p.as_str() != ".*")
                .take(2)
                .map(|p| p.replace(".*", "…"))
                .collect();
            if ex.is_empty() {
                out.push_str(&format!("  https://{host}/…\n"));
            } else {
                out.push_str(&format!("  https://{host} 例如 {}\n", ex.join("  ")));
            }
        }
        if s.web_hosts.len() > 3 {
            let rest: Vec<&str> = s.web_hosts.iter().skip(3).map(|(h, _)| h.as_str()).collect();
            out.push_str(&format!("  另有 {} 个域名：{}\n", rest.len(), rest.join(", ")));
        }
    }
    if !s.actions.is_empty() {
        out.push_str(&format!(
            "\n可被唤起的 action：{} 个（MAIN 是启动，其余多为推送/分享）\n",
            s.actions.len()
        ));
    }
    if let Some((sch, _)) = own.first() {
        // 不拼具体 URL：路径模板里带通配符，硬拼出来是 "bilibili:///detail/…/…" 这种看着能用、
        // 实际打不开的东西。不如把规则说清楚，让模型自己把通配符换成具体值。
        out.push_str(&format!(
            "\n用法（按这个顺序试，成本从低到高）：\n  1) 有网页链接就用 https（你对各站 URL 结构最熟）\n  2) 用 `{sch}://` 加上面某条路径模板（把 … 换成具体值）\n  3) 有兜底就自己猜路径，open 之后看一眼落到哪，不对再退回界面点"
        ));
    } else {
        out.push_str("\n用法：用 open 打开上面列出的 scheme 或网页链接。");
    }
    Ok(out)
}

/// 现场快照：把"当时发生了什么"打包成一段能直接贴出去的 Markdown。
///
/// 截图单独存成 png（Markdown 里给路径），文本部分包含设备、页面、日志、崩溃。
pub fn snapshot(adb: &str, serial: &str, dir: &std::path::Path) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
    /* 时间戳用**宿主时间**，不用设备时间：
       设备可能停在不同时区（这台就比本机慢 8 小时），拿设备时间当文件名会让人对不上。
       自己算一下，省一个日期库。 */
    let stamp = host_stamp();
    let png = dir.join(format!("snapshot-{stamp}.png"));
    let shot = crate::host::background(adb)
        .args(["-s", serial, "exec-out", "screencap", "-p"])
        .output()
        .map_err(|e| format!("截图失败: {e}"))?;
    if !shot.status.success() || shot.stdout.is_empty() {
        return Err("截图失败".into());
    }
    std::fs::write(&png, &shot.stdout).map_err(|e| format!("写截图失败: {e}"))?;

    let activity = sh(adb, serial, "dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' | head -2")
        .unwrap_or_default();
    let logs = logcat(
        adb,
        serial,
        &LogQuery {
            level: Some('W'),
            limit: 60,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| e);
    let crashes = crash(adb, serial).unwrap_or_else(|e| e);
    let dev = info(adb, serial).unwrap_or_default();

    let md = format!(
        "# 现场快照 {stamp}\n\n\
         ## 设备\n{dev}\n\n\
         ## 当前页面\n{}\n\n\
         ## 最近日志（W 及以上）\n```\n{logs}\n```\n\n\
         ## 崩溃\n{crashes}\n\n\
         截图：{}\n",
        activity.trim(),
        png.display()
    );
    let md_path = dir.join(format!("snapshot-{stamp}.md"));
    std::fs::write(&md_path, &md).map_err(|e| format!("写快照失败: {e}"))?;
    Ok(format!("{md}\n已保存：{}", md_path.display()))
}

/// 宿主时间戳 `YYYYMMDD-HHMMSS`（东八区）。
///
/// 自己算日期是为了不引 chrono：从 Unix 天数推到年月日用的是
/// Howard Hinnant 的 civil_from_days 算法，十几行、无依赖、可测。
fn host_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + 8 * 3600; // 目标时区偏移：东八区
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, mi, se) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{se:02}")
}

/* ============================================================================
 * 通用设备执行底座：增强崩溃汇总、完整设备文件管理、智能分级 Shell 与模拟器控制台
 * ============================================================================ */

/// POSIX 单引号安全转义（传给 `adb shell` 拼接参数时使用）。
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// 从原始 tombstone 文本中抽取最核心的崩溃头与前 25 帧回溯，去掉冗长寄存器/内存转储。
pub(crate) fn extract_tombstone_summary(raw: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut in_bt = false;
    let mut bt_lines = 0usize;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("Build fingerprint:")
            || t.starts_with("ABI:")
            || t.starts_with("Timestamp:")
            || t.starts_with("pid:")
            || t.starts_with("Cmdline:")
            || t.starts_with("signal ")
            || t.starts_with("Abort message:")
            || t.starts_with("Cause:")
        {
            out.push(line);
            continue;
        }
        if t == "backtrace:" {
            in_bt = true;
            out.push(line);
            continue;
        }
        if in_bt {
            if t.starts_with('#') && bt_lines < 25 {
                out.push(line);
                bt_lines += 1;
            } else if !t.is_empty() {
                in_bt = false;
            }
        }
    }
    if out.is_empty() {
        raw.lines().take(35).collect::<Vec<_>>().join("\n")
    } else {
        out.join("\n")
    }
}

/// 统一崩溃与 ANR 检查：`all`（默认：Java 崩溃 + 原生 Tombstone + ANR）/ `java` / `native` / `anr`。
pub fn crash_ex(adb: &str, serial: &str, kind: &str) -> Result<String, String> {
    let k = kind.trim().to_ascii_lowercase();
    let k = if k.is_empty() { "all" } else { k.as_str() };
    if !matches!(k, "all" | "java" | "native" | "anr") {
        return Err("kind 仅支持 all / java / native / anr".into());
    }

    let mut sections: Vec<String> = Vec::new();

    if matches!(k, "all" | "java") {
        match crash(adb, serial) {
            Ok(txt) => {
                if k == "java" || !txt.contains("没有发现") {
                    sections.push(format!("【Java 崩溃 / 日志摘要】\n{}", txt.trim()));
                }
            }
            Err(e) => {
                if k == "java" {
                    return Err(e);
                }
            }
        }
    }

    if matches!(k, "all" | "native") {
        let latest = sh(
            adb,
            serial,
            "ls -t /data/tombstones/tombstone_* 2>/dev/null | grep -v '\\.pb$' | head -n 2",
        )
        .unwrap_or_default();
        let files: Vec<&str> = latest
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && l.starts_with("/data/tombstones/"))
            .collect();
        if files.is_empty() {
            if k == "native" {
                sections.push("【原生崩溃 Tombstones】目录为空（最近无 Native Crash 或无 root 权限）。".into());
            }
        } else {
            for f in files {
                let raw = sh(adb, serial, &format!("head -n 160 {}", shell_quote(f))).unwrap_or_default();
                sections.push(format!("【Native Tombstone: {f}】\n{}", extract_tombstone_summary(&raw)));
            }
        }
    }

    if matches!(k, "all" | "anr") {
        let latest = sh(adb, serial, "ls -t /data/anr/* 2>/dev/null | head -n 1").unwrap_or_default();
        let file = latest.lines().next().map(|l| l.trim()).unwrap_or("");
        if file.is_empty() || !file.starts_with("/data/anr/") {
            if k == "anr" {
                sections.push("【ANR Traces】目录为空（最近无 ANR 现场文件）。".into());
            }
        } else {
            let raw = sh(adb, serial, &format!("head -n 80 {}", shell_quote(file))).unwrap_or_default();
            sections.push(format!("【ANR: {file}（前 80 行）】\n{}", raw.trim()));
        }
    }

    if sections.is_empty() {
        Ok("最近没有发现 Java 崩溃、原生 Tombstone 或 ANR 记录。".into())
    } else {
        Ok(sections.join("\n\n"))
    }
}

pub(crate) fn apk_package(sdk_root: &str, file: &str) -> Option<String> {
    apk_identity(sdk_root,file).map(|p|p.0)
}

pub(crate) fn apk_identity(sdk_root:&str,file:&str)->Option<(String,String)> {
    let mut cmd = Command::new(find_aapt_tool(sdk_root)?);
    cmd.args(["dump", "badging", file]);
    crate::platform::configure(&mut cmd);
    let bytes = crate::ui::Budget::default().output(&mut cmd).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let package = text.lines().find_map(|s| s.strip_prefix("package: name='"))?.split_once('\'')?.0;
    let version=text.lines().find(|s|s.starts_with("package: "))?.split("versionName='").nth(1).and_then(|s|s.split_once('\'')).map(|s|s.0).unwrap_or("");
    is_valid_pkg(package).then(|| (package.to_string(),version.chars().take(48).collect()))
}

fn find_aapt_tool(sdk_root: &str) -> Option<std::path::PathBuf> {
    if let Some(path) = crate::downloads::android::developer::active_aapt() {
        return Some(path);
    }
    let mut roots = vec![sdk_root.to_string()];
    for key in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Ok(root) = std::env::var(key) { roots.push(root); }
    }
    if let Ok(dir) = std::env::var("LOCALAPPDATA") {
        roots.push(format!("{dir}/Android/Sdk"));
    }
    // 开发机的模拟器和 helper 可能各自使用独立 SDK。发布版不读取开发目录。
    #[cfg(debug_assertions)]
    if let Ok(text) = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../helper/local.properties")
    ) {
        if let Some(root) = text.lines().find_map(|l| l.trim().strip_prefix("sdk.dir=")) {
            roots.push(root.replace("\\:", ":").replace("\\\\", "\\"));
        }
    }
    roots.into_iter().find_map(|root| aapt_in_sdk(&root))
}

fn aapt_in_sdk(sdk_root: &str) -> Option<std::path::PathBuf> {
    if sdk_root.trim().is_empty() {
        return None;
    }
    let bt = std::path::Path::new(sdk_root).join("build-tools");
    let mut vers: Vec<std::path::PathBuf> = std::fs::read_dir(&bt)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    vers.sort();
    vers.reverse();
    let names = ["aapt2","aapt"].map(crate::platform::executable);
    for v in vers {
        for n in &names {
            let cand = v.join(n);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn apk_compatibility(
    abis: &[String],
    libs: &std::collections::BTreeMap<String, usize>,
    bridge: &str,
) -> (&'static str, String) {
    if libs.is_empty() {
        return ("通用", "未发现分架构的原生库".into());
    }
    let Some(primary) = abis.first() else {
        return ("未知", "未读取到设备 ABI".into());
    };
    let arm = |s: &str| s.starts_with("arm");
    let x86 = |s: &str| s.starts_with("x86");
    let selected = crate::pick_install_abi(abis, libs)
        .map(|x| x.0)
        .or_else(|| abis.iter().find(|abi| libs.contains_key(*abi)).cloned());
    let Some(chosen) = selected else {
        return ("不兼容", "安装包与设备没有匹配的 ABI".into());
    };
    if (x86(primary) && arm(&chosen)) || (arm(primary) && x86(&chosen)) {
        let info = if matches!(bridge, "" | "0" | "none") {
            "未确认翻译层可用"
        } else {
            "存在翻译层，启动仍可能闪退"
        };
        return ("依赖翻译", format!("{primary} 运行 {chosen}，{info}"));
    }
    ("原生兼容", chosen)
}

fn apk_signature(aapt: &std::path::Path, file: &std::path::Path) -> Result<String, String> {
    let signer = aapt.with_file_name("lib").join("apksigner.jar");
    if !signer.is_file() {
        return Err("签名未验证：缺少 apksigner".into());
    }
    let java = crate::downloads::android::developer::active_jdk()
        .or_else(|| std::env::var_os("JAVA_HOME").map(std::path::PathBuf::from))
        .map(|p| {
            p.join("bin")
                .join(crate::platform::executable("java"))
        })
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("java"));
    let out = crate::host::background(java)
        .args(["-Xmx384m", "-jar"])
        .arg(signer)
        .args(["verify", "--print-certs"])
        .arg(file)
        .output()
        .map_err(|_| "签名未验证：无法启动 Java")?;
    if !out.status.success() {
        return Err("签名未通过验证，请检查安装包或 Java 环境，勿继续安装".into());
    }
    let certs: Vec<_> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once(" certificate SHA-256 digest: "))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .collect();
    if certs.is_empty() {
        return Err("未取得签名证书指纹，不能确认安装包签名".into());
    }
    Ok(format!("签名已验证，证书 SHA-256：{}", certs.join(", ")))
}

/// 静态分析工作区 APK。包名、签名、权限和架构分别报告，缺少 SDK 时保留可用信息。
pub fn inspect_apk(
    adb: &str,
    serial: &str,
    sdk_root: &str,
    local_path: &std::path::Path,
) -> Result<String, String> {
    if !local_path.is_file() {
        return Err(format!("文件不存在：{}", local_path.display()));
    }
    let size = std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
    let apk_abis = crate::apk_abi_counts(local_path);
    let dev_abilist = sh(adb, serial, "getprop ro.product.cpu.abilist")
        .unwrap_or_default()
        .trim()
        .to_string();
    let dev_abis: Vec<String> = dev_abilist
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut lines: Vec<String> = Vec::new();
    let fname = local_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| local_path.to_string_lossy().to_string());
    lines.push(format!("文件：{fname}（{}）", crate::host::human_size(size)));
    lines.push(format!(
        "设备支持 ABI：{}",
        if dev_abilist.is_empty() { "未知" } else { &dev_abilist }
    ));

    let bridge = if apk_abis.is_empty() {
        String::new()
    } else {
        let desc: Vec<String> = apk_abis.iter().map(|(k, v)| format!("{k}({v} 个 .so)")).collect();
        lines.push(format!("安装包原生库：{}", desc.join("，")));
        sh(adb, serial, "getprop ro.dalvik.vm.native.bridge").unwrap_or_default()
    };
    let (level, note) = apk_compatibility(&dev_abis, &apk_abis, bridge.trim());
    lines.push(format!("架构判断：{level}（{note}）"));

    if let Some(aapt) = find_aapt_tool(sdk_root) {
        lines.push(apk_signature(&aapt, local_path).unwrap_or_else(|why| why));
        match crate::host::background(&aapt)
            .args(["dump", "badging"])
            .arg(local_path)
            .output()
        {
            Ok(out) if out.status.success() => {
                let txt = String::from_utf8_lossy(&out.stdout).replace('\r', "");
                let mut perms: Vec<String> = Vec::new();
                for l in txt.lines() {
                    if l.starts_with("package:")
                        || l.starts_with("minSdkVersion:")
                        || l.starts_with("sdkVersion:")
                        || l.starts_with("targetSdkVersion:")
                        || l.starts_with("launchable-activity:")
                        || l.starts_with("application-label:")
                    {
                        lines.push(l.trim().to_string());
                    } else if let Some(rest) = l.strip_prefix("uses-permission: name='") {
                        if let Some(p) = rest.strip_suffix('\'') {
                            perms.push(p.to_string());
                        }
                    }
                }
                if !perms.is_empty() {
                    let preview: Vec<String> = perms.iter().take(20).cloned().collect();
                    lines.push(format!(
                        "声明权限（共 {} 项{}）：{}",
                        perms.len(),
                        if perms.len() > 20 { "，仅列前 20" } else { "" },
                        preview.join(", ")
                    ));
                }
            }
            _ => lines.push("无法读取 APK 包信息，请检查文件和 SDK 工具。".into()),
        }
    } else {
        lines.push("未找到 SDK Build Tools，无法核对包名或签名。".into());
    }

    Ok(lines.join("\n"))
}

fn valid_device_path(dp: &str) -> Result<&str, String> {
    let t = dp.trim();
    if !t.starts_with('/') || t.contains("..") || t.chars().any(|c| c.is_control()) {
        return Err(format!("设备路径必须是以 / 开头的绝对路径且不能含 ..：{dp:?}"));
    }
    Ok(t)
}

/// 保护关键系统根路径与整个用户存储根，防止 `device_fs(rm)` 误删系统或清空整张卡。
pub fn is_safe_rm_path(dp: &str) -> bool {
    let norm = dp.trim().trim_end_matches('/');
    if norm.is_empty() || !norm.starts_with('/') || norm.contains("..") {
        return false;
    }
    const FORBIDDEN_EXACT: &[&str] = &[
        "",
        "/",
        "/system",
        "/system_ext",
        "/vendor",
        "/product",
        "/odm",
        "/apex",
        "/data",
        "/data/system",
        "/data/app",
        "/data/data",
        "/data/user",
        "/data/user/0",
        "/sdcard",
        "/storage",
        "/storage/emulated",
        "/storage/emulated/0",
        "/proc",
        "/sys",
        "/dev",
        "/etc",
        "/mnt",
    ];
    if FORBIDDEN_EXACT.contains(&norm) {
        return false;
    }
    // 系统只读分区下的路径一律禁止删
    for sys_prefix in ["/system/", "/vendor/", "/product/", "/apex/", "/proc/", "/sys/", "/dev/"] {
        if norm.starts_with(sys_prefix) {
            return false;
        }
    }
    true
}

/// 完整设备文件管理：`ls` / `cat` / `write` / `mkdir` / `mv` / `rm` / `pull` / `push`。
pub fn device_fs(
    adb: &str,
    serial: &str,
    action: &str,
    device_path: &str,
    workspace_rel: Option<&str>,
    content: Option<&str>,
    dest_path: Option<&str>,
) -> Result<String, String> {
    let dp = valid_device_path(device_path)?;
    match action.trim() {
        "ls" => {
            let out = sh(adb, serial, &format!("ls -la {} 2>&1 | head -n 100", shell_quote(dp)))?;
            Ok(format!("设备目录 {dp}：\n{}", out.trim()))
        }
        "cat" => {
            let out = sh(adb, serial, &format!("head -c 16384 {} 2>&1", shell_quote(dp)))?;
            Ok(format!("设备文件 {dp}（最多 16 KB）：\n{out}"))
        }
        "write" => {
            let text = content.ok_or("write 需要 content（要写入的文本内容）")?;
            if text.len() > 256 * 1024 {
                return Err("单次 write 内容不能超过 256 KB；大文件请先存工作区再用 push".into());
            }
            if let Some((parent, _)) = dp.rsplit_once('/') {
                if !parent.is_empty() {
                    let _ = sh(adb, serial, &format!("mkdir -p {} 2>&1", shell_quote(parent)));
                }
            }
            let tmp = std::env::temp_dir().join(format!(
                "qgenie-devwrite-{}-{}.tmp",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("写临时文件失败: {e}"))?;
            let out = crate::host::background(adb)
                .args(["-s", serial, "push"])
                .arg(&tmp)
                .arg(dp)
                .output()
                .map_err(|e| format!("adb push 失败: {e}"));
            let _ = std::fs::remove_file(&tmp);
            let out = out?;
            let msg = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if out.status.success() {
                Ok(format!("已写入设备文件 {dp}（{} 字节）。", text.len()))
            } else {
                Err(format!("写入 {dp} 失败：{}", msg.trim()))
            }
        }
        "mkdir" => {
            let out = sh(adb, serial, &format!("mkdir -p {} 2>&1", shell_quote(dp)))?;
            if out.trim().is_empty() {
                Ok(format!("已创建设备目录 {dp}。"))
            } else {
                Err(format!("创建目录失败：{}", out.trim()))
            }
        }
        "mv" => {
            let dst = dest_path
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or("mv 需要 dest_path（目标绝对路径）")?;
            let dst = valid_device_path(dst)?;
            let out = sh(
                adb,
                serial,
                &format!("mv {} {} 2>&1", shell_quote(dp), shell_quote(dst)),
            )?;
            if out.trim().is_empty() {
                Ok(format!("已将 {dp} 移动/重命名为 {dst}。"))
            } else {
                Err(format!("移动/重命名失败：{}", out.trim()))
            }
        }
        "rm" => {
            if !is_safe_rm_path(dp) {
                return Err(format!("安全策略禁止删除系统或根路径：{dp}"));
            }
            let out = sh(adb, serial, &format!("rm -rf {} 2>&1", shell_quote(dp)))?;
            if out.trim().is_empty() {
                Ok(format!("已删除设备路径 {dp}。"))
            } else {
                Err(format!("删除失败：{}", out.trim()))
            }
        }
        "pull" => {
            let rel = workspace_rel
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or("pull 需要 workspace_path（保存到工作区的相对路径）")?;
            let local = crate::host::path_in_work(rel)?;
            if let Some(parent) = local.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let out = crate::host::background(adb)
                .args(["-s", serial, "pull", dp])
                .arg(&local)
                .output()
                .map_err(|e| format!("adb pull 失败: {e}"))?;
            let msg = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if out.status.success() {
                Ok(format!("已拉取 {dp} → 工作区 {rel}：{}", msg.trim()))
            } else {
                Err(format!("拉取失败：{}", msg.trim()))
            }
        }
        "push" => {
            let rel = workspace_rel
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or("push 需要 workspace_path（工作区中的源文件路径）")?;
            let local = crate::host::path_in_work(rel)?;
            if !local.is_file() {
                return Err(format!("工作区里不存在文件：{rel}"));
            }
            let out = crate::host::background(adb)
                .args(["-s", serial, "push"])
                .arg(&local)
                .arg(dp)
                .output()
                .map_err(|e| format!("adb push 失败: {e}"))?;
            let msg = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if out.status.success() {
                Ok(format!("已推送工作区 {rel} → {dp}：{}", msg.trim()))
            } else {
                Err(format!("推送失败：{}", msg.trim()))
            }
        }
        other => Err(format!(
            "不支持的 device_fs action「{other}」（可用 ls / cat / write / mkdir / mv / rm / pull / push）"
        )),
    }
}

/// 智能命令风险分级结果（供 `runner::gate` 决定是否自动放行或弹审批）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellRisk {
    Read,
    Mutate,
    Destructive,
}

/// 不允许通过 `settings put` / `settings delete` 篡改的高危/自毁系统设置键。
const PROTECTED_SETTINGS: &[(&str, &str)] = &[
    ("enabled_accessibility_services", "改掉它会关停读屏服务，agent 等于自废双眼"),
    ("accessibility_enabled", "改掉它会关停无障碍感知"),
    ("accessibility_", "无障碍相关设置会直接影响 agent 的感知能力"),
    ("adb_enabled", "调试通道开关属于整机级改动，不能通过 shell 修改"),
    ("adb_wifi_enabled", "调试通道开关属于整机级改动"),
    ("development_settings_enabled", "开发者选项开关属于整机级改动"),
    ("install_non_market_apps", "涉及安装来源安全边界"),
    ("package_verifier", "涉及安装校验安全边界"),
    ("lockscreen", "锁屏/密码相关，改错会把设备锁死"),
    ("password", "密码相关"),
    ("user_setup_complete", "首次开机标记，改掉会让系统重走引导流程"),
    ("device_provisioned", "首次开机标记"),
    ("android_id", "设备唯一标识，改掉会牵连已登录的应用"),
    ("default_input_method", "换输入法会让后续中文输入失效"),
    ("autofill_service", "自动填充服务涉及凭据"),
    ("display_density_forced", "请改用可逆的 `wm density` 而非直接改底层设置键"),
    ("display_size_forced", "请改用可逆的 `wm size` 而非直接改底层设置键"),
];

/// 按顶层管道/分号/逻辑连接符切分命令段（保留单双引号内文本不被误切）。
fn split_shell_segments(cmd: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut in_s = false;
    let mut in_d = false;
    let mut esc = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if esc {
            cur.push(ch);
            esc = false;
            i += 1;
            continue;
        }
        if ch == '\\' && !in_s {
            cur.push(ch);
            esc = true;
            i += 1;
            continue;
        }
        if ch == '\'' && !in_d {
            in_s = !in_s;
            cur.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_s {
            in_d = !in_d;
            cur.push(ch);
            i += 1;
            continue;
        }
        if !in_s && !in_d {
            if ch == ';' {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    segs.push(t);
                }
                cur.clear();
                i += 1;
                continue;
            }
            if (ch == '|' || ch == '&') && i + 1 < chars.len() && chars[i + 1] == ch {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    segs.push(t);
                }
                cur.clear();
                i += 2;
                continue;
            }
            if ch == '|' {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    segs.push(t);
                }
                cur.clear();
                i += 1;
                continue;
            }
        }
        cur.push(ch);
        i += 1;
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        segs.push(t);
    }
    segs
}

/// 受控 `device_shell` 硬性安全拦截：禁止擦除系统、破坏分区、重启设备、挂起 logcat、破坏无障碍/输入法/helper。
pub fn check_shell_safety(cmd: &str) -> Result<(), String> {
    Ok(shell_check(cmd)?)
}

use crate::host::CommandIssue;
const SHELL_BYTES: usize = 8 * 1024;
fn shell_check(cmd: &str) -> Result<(), CommandIssue> {
    let raw = cmd.trim();
    if raw.is_empty() || raw.contains('\0') {
        return Err(CommandIssue::Invalid("命令不能为空或包含 NUL".into()));
    }
    if raw.len() > SHELL_BYTES {
        return Err(CommandIssue::TooLarge{ bytes:raw.len(), limit:SHELL_BYTES });
    }
    shell_policy(raw)
}
fn shell_policy(raw: &str) -> Result<(), CommandIssue> {
    let low = raw.to_ascii_lowercase();
    const BLOCKED: &[(&str, &str)] = &[
        ("rm -rf /", "禁止根目录或系统目录递归删除"),
        ("rm -fr /", "禁止根目录或系统目录递归删除"),
        ("mkfs", "禁止格式化分区"),
        ("mke2fs", "禁止格式化分区"),
        ("dd if=", "禁止底层块设备写入"),
        ("of=/dev/", "禁止直接写块设备"),
        ("reboot", "禁止通过 shell 重启设备"),
        ("shutdown", "禁止通过 shell 关闭设备"),
        ("svc power shutdown", "禁止通过 shell 关闭设备"),
        ("recovery --wipe", "禁止恢复出厂"),
        ("ctl.stop", "禁止停止核心系统服务"),
        ("flash_image", "禁止刷写镜像"),
        ("fastboot", "禁止调用 fastboot"),
        ("setenforce 0", "禁止通过 shell 修改 SELinux 强制模式"),
    ];
    for (pat, why) in BLOCKED {
        if low.contains(pat) {
            return Err(CommandIssue::Denied(format!("命令被安全策略拒绝：{why}（命中 `{pat}`）")));
        }
    }

    // 保护 Qgenie 自身无障碍/输入法助手不被卸载/停用
    if low.contains("com.qgenie.helper")
        && (low.contains("uninstall")
            || low.contains("disable")
            || low.contains("force-stop")
            || low.contains("pm clear"))
    {
        return Err(CommandIssue::Denied("安全策略禁止卸载、禁用或强杀 Qgenie 无障碍助手（com.qgenie.helper）".into()));
    }

    for seg in split_shell_segments(raw) {
        let seg_low = seg.to_ascii_lowercase();
        let toks: Vec<&str> = seg_low.split_whitespace().collect();
        if toks.is_empty() {
            continue;
        }
        if toks[0].rsplit('/').next() == Some("logcat") && toks.iter().any(|t| *t == "--clear" || (t.starts_with('-') && !t.starts_with("--") && t.contains('c'))) {
            return Err(CommandIssue::Denied("清空日志会丢失诊断证据，请在调试界面手动操作".into()));
        }
        // 拦截未限制输出的流式 logcat（会永久挂死直到超时）
        if toks[0] == "logcat"
            && !toks.iter().any(|t| matches!(*t, "-d" | "-h" | "--help" | "-g"))
        {
            return Err(CommandIssue::Invalid("logcat 未带 -d 会一直阻塞直到超时，请改用内置 `logs` 工具或在命令中加 `-d -t 100`".into()));
        }
        // 吸收原 setting_set 的黑名单防护：禁止修改自毁/整机安全设置键
        if toks[0] == "settings"
            && toks.get(1).copied().map(|a| a == "put" || a == "delete").unwrap_or(false)
        {
            if let Some(key) = toks.get(3).copied() {
                for (pat, why) in PROTECTED_SETTINGS {
                    if key.contains(pat) {
                        return Err(CommandIssue::Denied(format!("不允许修改受保护的系统设置 `{key}`：{why}")));
                    }
                }
            }
        }
    }
    Ok(())
}

fn segment_is_readonly(seg: &str) -> bool {
    let low = seg.trim().to_ascii_lowercase();
    if low.is_empty() {
        return true;
    }
    // 包含重定向或命令替换的段落不视作纯只读
    if low.contains('>') || low.contains("$(") || low.contains('`') {
        return false;
    }
    let toks: Vec<&str> = low.split_whitespace().collect();
    if toks.is_empty() {
        return true;
    }
    let head = toks[0];
    match head {
        "ls" | "cat" | "head" | "tail" | "stat" | "file" | "find" | "wc" | "du" | "df"
        | "pwd" | "id" | "whoami" | "uname" | "uptime" | "which" | "echo" | "printf"
        | "grep" | "egrep" | "fgrep" | "awk" | "cut" | "sort" | "uniq" | "tr" | "getprop"
        | "ps" | "top" | "pidof" | "netstat" | "ss" | "ifconfig" | "ping" | "ping6"
        | "readlink" | "realpath" | "basename" | "dirname" | "md5sum" | "sha256sum" => true,
        "sed" => !toks.iter().any(|t| *t == "-i" || t.starts_with("-i")),
        "ip" => toks
            .get(1)
            .map(|a| matches!(*a, "addr" | "a" | "route" | "r" | "link" | "neigh" | "-4" | "-6"))
            .unwrap_or(true),
        "logcat" => toks.iter().any(|t| *t == "-d" || *t == "-g"),
        "settings" => matches!(toks.get(1).copied(), Some("get" | "list")),
        "pm" => matches!(toks.get(1).copied(), Some("list" | "path" | "dump" | "resolve-activity")),
        "ime" => matches!(toks.get(1).copied(), Some("list")),
        "wm" => toks.len() == 2 && matches!(toks[1], "size" | "density"),
        "date" => toks.len() == 1 || toks[1..].iter().all(|t| t.starts_with('+') || t.starts_with("\"+\"") || t.starts_with("'+") || t.starts_with("\"+") || *t == "-u"),
        "dumpsys" => !toks.iter().any(|t| {
            matches!(
                *t,
                "set" | "reset" | "unplug" | "enable" | "disable" | "kill" | "clear" | "force-idle" | "unforce"
            )
        }),
        "cmd" => {
            matches!(
                (toks.get(1).copied(), toks.get(2).copied()),
                (Some("package"), Some("resolve-activity" | "list" | "path" | "dump"))
                    | (Some("activity"), Some("get-current-user"))
                    | (Some("connectivity"), Some("airplane-mode"))
            ) && toks.len() <= 5
        }
        _ => false,
    }
}

fn segment_is_destructive(seg: &str) -> bool {
    let low = seg.trim().to_ascii_lowercase();
    let toks: Vec<&str> = low.split_whitespace().collect();
    if toks.is_empty() {
        return false;
    }
    let head = toks[0];
    if matches!(
        head,
        "rm" | "rmdir" | "su" | "mount" | "umount" | "remount" | "chmod" | "chown" | "chcon"
            | "kill" | "killall" | "pkill" | "dd" | "wipe"
    ) {
        return true;
    }
    if head == "pm"
        && matches!(
            toks.get(1).copied(),
            Some("uninstall" | "clear" | "disable" | "disable-user" | "hide")
        )
    {
        return true;
    }
    if head == "settings" && toks.get(1).copied() == Some("delete") {
        return true;
    }
    // 重定向写文件：写到 /sdcard/ 或 /data/local/tmp/ 属于常规 Mutate，其余路径视作高危
    if let Some((_, rhs)) = low.split_once('>') {
        let target = rhs.trim_start_matches('>').trim();
        let safe_dir = target.starts_with("/sdcard/")
            || target.starts_with("'/sdcard/")
            || target.starts_with("\"/sdcard/")
            || target.starts_with("/data/local/tmp/")
            || target.starts_with("'/data/local/tmp/")
            || target.starts_with("\"/data/local/tmp/")
            || target.starts_with("/dev/null");
        if !safe_dir {
            return true;
        }
    }
    false
}

/// 智能分级：`Read`（免审批）/ `Mutate`（常规可逆改动）/ `Destructive`（高危必确认）。
pub fn classify_shell_cmd(cmd: &str, as_root: bool) -> Result<ShellRisk, CommandIssue> {
    shell_check(cmd)?;
    let segs = split_shell_segments(cmd);
    if segs.is_empty() {
        return Err(CommandIssue::Invalid("命令不能为空".into()));
    }
    if segs.iter().any(|s| segment_is_destructive(s)) {
        return Ok(ShellRisk::Destructive);
    }
    if as_root {
        // 提权运行即使无破坏动词，也至少按 device_mutate 级对待
        return Ok(ShellRisk::Mutate);
    }
    if segs.iter().all(|s| segment_is_readonly(s)) {
        return Ok(ShellRisk::Read);
    }
    Ok(ShellRisk::Mutate)
}

/// 执行受控 ADB Shell 命令。超时只终止本地客户端，不重放命令。
pub fn device_shell(adb: &str, serial: &str, cmd: &str, as_root: bool, timeout: u64) -> Result<(i32, String), String> {
    let cmd=cmd.trim();
    check_shell_safety(cmd)?;
    let timeout=timeout.clamp(1,120);
    let final_cmd = if as_root {
        let q = shell_quote(cmd.trim());
        format!(
            "if [ \"$(id -u)\" = \"0\" ]; then sh -c {q}; \
             elif command -v su >/dev/null 2>&1; then su 0 sh -c {q}; \
             else echo '__NO_ROOT__' >&2; exit 126; fi"
        )
    } else {
        cmd.trim().to_string()
    };

    let mut command = crate::host::background(adb);
    command.args(["-s", serial, "shell", &final_cmd]);
    crate::platform::configure(&mut command);
    // 复用限时双管道读取，避免大输出写满管道后 adb 与宿主互相等待。
    let budget = crate::ui::Budget {
        end: std::time::Instant::now() + std::time::Duration::from_secs(timeout),
        ..Default::default()
    };
    let out = budget.output_with_status(&mut command).map_err(|e| {
        if e == "设备读取超时" {
            format!("命令执行超时（{timeout} 秒），已停止本地 adb。设备端结果未知，请先核对状态，勿直接重试。")
        } else {
            format!("执行 adb shell 失败: {e}")
        }
    })?;
    let mut body = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    let err = String::from_utf8_lossy(&out.stderr).replace('\r', "");
    let code = out.status.code().unwrap_or(-1);
    if as_root && code == 126 && err.lines().any(|s| s.trim() == "__NO_ROOT__") {
        crate::access::no_root(adb, serial);
        return Err(crate::access::ROOT_LIMIT.into());
    }
    if !err.trim().is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str("[stderr] ");
        body.push_str(err.trim());
    }
    let text = if body.trim().is_empty() {
        format!("退出码 {code}（无输出）。")
    } else {
        format!("退出码 {code}：\n{}", body.trim())
    };
    Ok((code, text))
}

/// 切分 `adb emu <args...>` 命令行参数（支持单/双引号包裹短信内容）。
pub fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_s = false;
    let mut in_d = false;
    let mut esc = false;
    for ch in input.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        if ch == '\\' && !in_s {
            esc = true;
            continue;
        }
        if ch == '\'' && !in_d {
            in_s = !in_s;
            continue;
        }
        if ch == '"' && !in_s {
            in_d = !in_d;
            continue;
        }
        if ch.is_whitespace() && !in_s && !in_d {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(ch);
    }
    if in_s || in_d {
        return Err("命令引号未闭合".into());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

/// 校验并分级本地模拟器控制台命令（`adb emu <cmd>`）。
pub fn classify_emu_cmd(cmd: &str) -> Result<ShellRisk, CommandIssue> {
    let words = split_shell_words(cmd).map_err(CommandIssue::Invalid)?;
    if words.is_empty() {
        return Err(CommandIssue::Invalid("emu_ctl 命令不能为空".into()));
    }
    let w0 = words[0].to_ascii_lowercase();
    let w1 = words.get(1).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let w2 = words.get(2).map(|s| s.to_ascii_lowercase()).unwrap_or_default();

    if matches!(w0.as_str(), "kill" | "crash" | "restart" | "quit" | "exit")
        || (w0 == "avd" && w1 == "snapshot" && w2 == "delete")
    {
        return Err(CommandIssue::Denied(format!("安全策略禁止通过 emu_ctl 执行破坏性生命周期命令 `{cmd}`")));
    }

    let is_read = matches!(
        (w0.as_str(), w1.as_str()),
        ("power", "display")
            | ("network", "status")
            | ("sensor", "status" | "get")
            | ("avd", "name" | "status" | "path")
            | ("gsm", "list")
            | ("help", _)
    );
    Ok(if is_read {
        ShellRisk::Read
    } else {
        ShellRisk::Mutate
    })
}

/// 执行本地 Android Emulator 控制台命令（`adb -s <serial> emu <args...>`）。
pub fn emu_ctl(adb: &str, serial: &str, cmd: &str) -> Result<String, String> {
    if !serial.starts_with("emulator-") {
        return Err(format!(
            "当前设备（{serial}）不是本地 Android Emulator，不支持 `adb emu` 控制台；改电量/系统设置请改用 `device_shell`（如 `dumpsys battery set level 50`）。"
        ));
    }
    classify_emu_cmd(cmd)?;
    let words = split_shell_words(cmd)?;
    let mut command = crate::host::background(adb);
    command
        .args(["-s", serial, "emu"])
        .args(&words)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::platform::configure(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动 adb emu 失败: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("adb emu 命令超时（15 秒）。".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(format!("等待 adb emu 失败: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("读取 adb emu 输出失败: {e}"))?;
    let body = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    let err = String::from_utf8_lossy(&out.stderr).replace('\r', "");
    if out.status.success() {
        Ok(format!("emu `{cmd}`：\n{}", body.trim()))
    } else {
        Err(format!("emu `{cmd}` 失败：{}\n{}", body.trim(), err.trim()).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_package_needs_a_successful_exact_lookup() {
        for list in ["", "package:a.b.extra\n"] {
            assert!(package_error("a.b",true,list).contains("未安装"));
        }
        assert!(package_error("a.b",true,"package:a.b\r\n").contains("已安装"));
        assert!(package_error("a.b",false,"").contains("未就绪"));
        assert!(package_error("a.b",true,"Error: unavailable").contains("未就绪"));
    }

    #[test]
    fn 翻译层不能当作原生支持() {
        let arm = std::collections::BTreeMap::from([("arm64-v8a".into(), 61)]);
        let translated = ["x86_64".into(), "x86".into(), "arm64-v8a".into()];
        assert_eq!(apk_compatibility(&translated, &arm, "libnb.so").0, "依赖翻译");
        assert_eq!(apk_compatibility(&["x86_64".into()], &arm, "").0, "不兼容");
        assert_eq!(apk_compatibility(&["arm64-v8a".into()], &arm, "").0, "原生兼容");
        assert_eq!(apk_compatibility(&[], &arm, "").0, "未知");
        assert_eq!(apk_compatibility(&[], &std::collections::BTreeMap::new(), "").0, "通用");
    }

    #[test]
    #[ignore = "需 Android SDK Build Tools 和 Java，只读检查随包 APK"]
    fn 工作区通用验签实测() {
        let apk = std::env::var_os("QG_INSPECT_APK").map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../runtime/helper.apk"));
        let canonical = std::fs::canonicalize(&apk).unwrap();
        let package = apk_package("", &canonical.to_string_lossy()).unwrap();
        if std::env::var_os("QG_INSPECT_APK").is_none() {
            assert_eq!(package, "com.qgenie.helper");
        }
        let text = inspect_apk("unavailable-adb-for-test", "", "", &apk).unwrap();
        assert!(text.contains(&format!("package: name='{package}'")) && text.contains("签名已验证"), "{text}");
        let aapt = find_aapt_tool("").unwrap();
        assert!(apk_signature(&aapt, &apk.with_file_name("missing.apk")).is_err());
    }

    #[test]
    fn 级别解析() {
        let l = "11-26 20:00:00.123  1234  5678 E ActivityManager: crash";
        assert_eq!(line_level(l), Some('E'));
        // 续行（堆栈）没有级别列
        let c = "        at com.foo.Bar(Bar.java:10)";
        assert_eq!(line_level(c), None);
    }

    #[test]
    fn 时间戳格式正确() {
        let t = host_stamp();
        assert_eq!(t.len(), 15, "应为 YYYYMMDD-HHMMSS，实际 {t}");
        assert_eq!(&t[8..9], "-");
        assert!(t[..8].chars().all(|c| c.is_ascii_digit()));
        // 年份应该在合理区间（防止时区/天数算错跑飞）
        let y: i32 = t[..4].parse().unwrap();
        assert!((2020..2100).contains(&y), "年份异常: {y}");
    }

    #[test]
    fn 网页域名和路径要配对() {
        let dump = r#"Activity Resolver Table:
  Schemes:
      http:
        111aaa tv.danmaku.bili/.MainActivityV2 filter 111
          Action: "android.intent.action.VIEW"
          Scheme: "http"
          Scheme: "https"
          Authority: "www.bilibili.com": -1
          Path: "PatternMatcher{GLOB: /video/.*}"
          Path: "PatternMatcher{GLOB: /bangumi/play/.*}"
        222bbb tv.danmaku.bili/.LiveActivity filter 222
          Scheme: "https"
          Authority: "live.bilibili.com": -1
          Path: "PatternMatcher{GLOB: /.*}"
    Receiver Resolver Table:
"#;
        let s = parse_package_dump(dump);
        assert_eq!(s.web_hosts.len(), 2, "两个域名: {:?}", s.web_hosts);        let www = s.web_hosts.iter().find(|(h, _)| h == "www.bilibili.com").expect("缺 www");
        assert!(www.1.iter().any(|p| p.contains("/video/")), "路径要配到对的域名: {:?}", www);
        let live = s.web_hosts.iter().find(|(h, _)| h == "live.bilibili.com").expect("缺 live");
        // live 只有一个兜底路径，不该把 www 的路径串过来
        assert!(!live.1.iter().any(|p| p.contains("/video/")), "路径串了: {:?}", live);
    }

    #[test]
    fn 私有scheme的authority不算网页域名() {
        let dump = r#"Activity Resolver Table:
  Schemes:
      bilibili:
        111aaa tv.danmaku.bili/.IntentHandler filter 111
          Scheme: "bilibili"
          Authority: "search": -1
          Authority: "space": -1
      http:
        222bbb tv.danmaku.bili/.MainActivityV2 filter 222
          Scheme: "https"
          Authority: "www.bilibili.com": -1
          Path: "PatternMatcher{GLOB: /video/.*}"
    Receiver Resolver Table:
"#;
        let s = parse_package_dump(dump);
        let hosts: Vec<&str> = s.web_hosts.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(hosts, vec!["www.bilibili.com"], "只该收网页域名: {:?}", hosts);
    }

    #[test]
    fn 兜底路径要能识别() {
        assert!(has_catch_all(&["/.*".to_string()]));
        assert!(has_catch_all(&[".*".to_string()]));
        assert!(!has_catch_all(&["/detail/.*".to_string(), "/season.*".to_string()]));
        assert!(!has_catch_all(&[]));
    }

    #[test]
    fn 解析dumpsys的入口与scheme() {
        let dump = r#"Activity Resolver Table:
  Schemes:
      bilibili:
        2d1ade5 tv.danmaku.bili/.ui.intent.IntentHandlerActivity filter 106fb88
          Action: "android.intent.action.VIEW"
          Scheme: "bilibili"
      http:
        8bc68fd tv.danmaku.bili/com.facebook.CustomTabActivity filter 8bc68fd
          Scheme: "http"
  Non-Data Actions:
      android.intent.action.MAIN:
        fe87c85 tv.danmaku.bili/.MainActivityV2 filter fcbbada
          Category: "android.intent.category.LAUNCHER"
    Receiver Resolver Table:
  Packages:
    versionName=9.20.0
    versionCode=9200300 minSdk=24 targetSdk=35
"#;
        let s = parse_package_dump(dump);
        assert_eq!(s.version_name, "9.20.0");
        assert_eq!(s.version_code, "9200300");
        assert_eq!(s.min_sdk, "24");
        assert_eq!(s.target_sdk, "35");
        assert_eq!(s.launcher.as_deref(), Some("tv.danmaku.bili/.MainActivityV2"));
        // 自有 scheme 排前面
        assert_eq!(s.schemes[0].0, "bilibili");
        assert_eq!(s.schemes[0].1[0], "tv.danmaku.bili/.ui.intent.IntentHandlerActivity");
        assert_eq!(short_cls("tv.danmaku.bili/.MainActivityV2"), ".MainActivityV2");
    }

    #[test]
    fn 级别排序() {
        assert!(level_rank('E') > level_rank('W'));
        assert!(level_rank('W') > level_rank('I'));
        assert_eq!(level_rank('?'), 0);
    }

    #[test]
    fn 通用shell智能分级与安全护栏() {
        // 硬性拦截：删根、重启、改无障碍/输入法、阻塞 logcat、卸 helper
        assert!(check_shell_safety("rm -rf /data").is_err());
        assert!(check_shell_safety("reboot").is_err());
        assert!(check_shell_safety("dd if=/dev/zero of=/dev/block/sda").is_err());
        assert!(check_shell_safety("settings put secure enabled_accessibility_services foo").is_err());
        assert!(check_shell_safety("settings put global adb_enabled 0").is_err());
        assert!(check_shell_safety("settings put secure default_input_method x").is_err());
        assert!(check_shell_safety("pm uninstall com.qgenie.helper").is_err());
        assert!(check_shell_safety("logcat").is_err());
        assert!(check_shell_safety("logcat -d -t 50").is_ok());

        // 只读分级（免审批）
        assert_eq!(classify_shell_cmd("ps -A | grep bili", false).unwrap(), ShellRisk::Read);
        assert_eq!(classify_shell_cmd("getprop ro.product.cpu.abilist", false).unwrap(), ShellRisk::Read);
        assert_eq!(classify_shell_cmd("settings get system screen_brightness", false).unwrap(), ShellRisk::Read);
        assert_eq!(classify_shell_cmd("dumpsys battery", false).unwrap(), ShellRisk::Read);
        assert_eq!(classify_shell_cmd("wm size", false).unwrap(), ShellRisk::Read);
        assert_eq!(classify_shell_cmd("date", false).unwrap(), ShellRisk::Read);

        // 常规可逆改动（device_mutate）
        assert_eq!(classify_shell_cmd("dumpsys battery set level 35", false).unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_shell_cmd("dumpsys battery reset", false).unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_shell_cmd("settings put system screen_brightness 128", false).unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_shell_cmd("mkdir -p /sdcard/demo && mv /sdcard/a.txt /sdcard/b.txt", false).unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_shell_cmd("am force-stop tv.danmaku.bili", false).unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_shell_cmd("date 120818302026.00", true).unwrap(), ShellRisk::Mutate);

        // 高危破坏（destructive，必人工确认）
        assert_eq!(classify_shell_cmd("pm clear tv.danmaku.bili", false).unwrap(), ShellRisk::Destructive);
        assert_eq!(classify_shell_cmd("pm uninstall com.example.foo", false).unwrap(), ShellRisk::Destructive);
        assert_eq!(classify_shell_cmd("rm /sdcard/a.txt", false).unwrap(), ShellRisk::Destructive);
        assert_eq!(classify_shell_cmd("rm /data/local/tmp/x", true).unwrap(), ShellRisk::Destructive);

        // emu_ctl 分级与拦截
        assert_eq!(classify_emu_cmd("power display").unwrap(), ShellRisk::Read);
        assert_eq!(classify_emu_cmd("power capacity 42").unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_emu_cmd("geo fix 116.40 39.90").unwrap(), ShellRisk::Mutate);
        assert_eq!(classify_emu_cmd("sms send 10086 \"验证码 123456\"").unwrap(), ShellRisk::Mutate);
        assert!(classify_emu_cmd("kill").is_err());
        assert!(classify_emu_cmd("avd snapshot delete snap1").is_err());

        // device_fs rm 安全边界
        assert!(!is_safe_rm_path("/"));
        assert!(!is_safe_rm_path("/sdcard"));
        assert!(!is_safe_rm_path("/sdcard/"));
        assert!(!is_safe_rm_path("/data/data"));
        assert!(!is_safe_rm_path("/system/bin/sh"));
        assert!(is_safe_rm_path("/sdcard/Download/test.txt"));
        assert!(is_safe_rm_path("/data/local/tmp/foo"));
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn tombstone摘要能提取关键信号与回溯帧() {
        let sample = "\
Build fingerprint: 'google/sdk_gphone64_x86_64/emu64xa:16/BE2A'
ABI: 'arm64'
pid: 4512, tid: 4512, name: main  >>> tv.danmaku.bili <<<
signal 11 (SIGSEGV), code 1 (SEGV_MAPERR), fault addr 0x0000000000000010
Cause: null pointer dereference
    x0  0000000000000000  x1  0000007b12345678
backtrace:
    #00 pc 0000000000012340  /data/app/libbili.so (init+16)
    #01 pc 0000000000056780  /system/lib64/libart.so
stack:
    0000007f00001000  0000000000000000
";
        let sum = extract_tombstone_summary(sample);
        assert!(sum.contains("SIGSEGV"));
        assert!(sum.contains("Cause: null pointer dereference"));
        assert!(sum.contains("#00 pc"));
        assert!(!sum.contains("0000007f00001000"), "不应混入冗长原始栈内存转储");
    }

    #[test]
    fn 实时logcat解析threadtime行与续行堆栈及包名校验() {
        let e = parse_logcat_line(
            7,
            "12-08 23:01:05.412  4512  4588 E AndroidRuntime: FATAL EXCEPTION: main",
        );
        assert_eq!(e.seq, 7);
        assert!(!e.cont);
        assert_eq!(e.ts, "12-08 23:01:05.412");
        assert_eq!(e.pid, "4512");
        assert_eq!(e.tid, "4588");
        assert_eq!(e.level, "E");
        assert_eq!(e.tag, "AndroidRuntime");
        assert_eq!(e.msg, "FATAL EXCEPTION: main");

        let stack = parse_logcat_line(8, "    at com.demo.MainActivity.onCreate(MainActivity.kt:42)");
        assert!(stack.cont);
        assert_eq!(stack.level, "");
        assert!(stack.raw.contains("MainActivity.kt:42"));

        assert!(is_valid_pkg("tv.danmaku.bili"));
        assert!(!is_valid_pkg("bad; rm -rf /"));
        assert!(!is_valid_pkg("singleword"));
    }
}

pub(crate) fn resolve_label(entries:Vec<(String,String)>,query:&str)->Result<String,String>{
    let q=query.trim().to_lowercase();
    if q.is_empty(){return Err("请输入应用名".into());}
    let mut matches=entries.into_iter().filter(|(name,p)|is_valid_pkg(p)&&name.trim().to_lowercase().contains(&q)).collect::<Vec<_>>();
    let exact=matches.iter().filter(|(name,_)|name.trim().to_lowercase()==q).collect::<Vec<_>>();
    if let [entry]=exact.as_slice(){return Ok(entry.1.clone());}
    matches.truncate(8);
    Err(if matches.is_empty(){"未找到精确匹配的可启动应用，请用 check apps 确认包名".into()}else{
        format!("应用名不唯一或仅部分匹配，请指定包名：{}",matches.into_iter().map(|(s,p)|format!("{s} ({p})")).collect::<Vec<_>>().join("、"))
    })
}
#[test]
fn app_labels_require_unique_exact_match(){
 let list=vec![("示例".into(),"com.example.one".into()),("示例".into(),"com.example.two".into())];
 assert!(resolve_label(list.clone(),"示例").is_err());
 assert!(resolve_label(list.clone(),"示").is_err());
 assert_eq!(resolve_label(list[..1].to_vec(),"示例").unwrap(),"com.example.one");
}

fn log_time(adb:&str,serial:&str,elapsed:std::time::Duration)->Result<String,String>{
    let raw=sh(adb,serial,"date +%s.%N")?;
    let seconds=raw.trim().split_once('.').and_then(|(s,n)|{
        let sec=s.parse::<u64>().ok()?;
        let ms=n.get(..3).and_then(|v|v.parse::<u64>().ok()).unwrap_or(0);
        sec.checked_mul(1000)?.checked_add(ms)
    }).ok_or("设备未返回有效时钟")?;
    let start=seconds.saturating_sub(elapsed.as_millis() as u64);
    Ok(format!("{}.{:03}",start/1000,start%1000))
}

pub fn recent_crash(adb:&str,serial:&str,kind:&str,pkg:Option<&str>,elapsed:Option<std::time::Duration>)->Result<String,String>{
    if pkg.is_some_and(|s|!is_valid_pkg(s)){return Err("请提供完整包名".into());}
    let from=match elapsed{Some(d)=>format!("-T {}",log_time(adb,serial,d)?),None=>"-t 1500".into()};
    let txt=sh(adb,serial,&format!("logcat -d -v threadtime -b crash -b events {from} | tail -n 1500"))?;
    Ok(crash_blocks(&txt,kind,pkg))
}
fn crash_blocks(text:&str,kind:&str,pkg:Option<&str>)->String{
    let mut blocks:Vec<(&str,String)>=vec![];
    for line in text.lines(){
        let category=if line.contains("am_anr")||line.contains("ANR in "){"anr"}
            else if line.contains("Fatal signal")||line.contains(">>> "){"native"}
            else if line.contains("FATAL EXCEPTION")||line.contains("am_crash"){"java"}else{""};
        if !category.is_empty(){blocks.push((category,format!("{line}\n")));continue;}
        if let Some((_,b))=blocks.last_mut(){
            if b.len()<5000 && (line.contains("AndroidRuntime")||line.contains(" DEBUG ")||line.starts_with("    ")){b.push_str(line);b.push('\n');}
        }
    }
    let hits=blocks.into_iter().rev().filter(|(k,b)| (kind=="all"||*k==kind)&&pkg.is_none_or(|p|b.split(|c:char| !c.is_ascii_alphanumeric() && !matches!(c,'.'|'_')).any(|s|s==p))).take(4).map(|(_,s)|s).collect::<Vec<_>>();
    if hits.is_empty(){"选定日志范围内未匹配崩溃或 ANR（仅查 crash/events 最近 1500 行，不能据此证明运行正常）".into()}
    else{format!("crash/events 最近匹配：\n{}",hits.join("\n"))}
}
#[test]fn scoped_crashes(){
 let log="FATAL EXCEPTION: main\n E AndroidRuntime: Process: com.demo, PID: 1\nam_anr: [com.demo.other]\n";
 let got=crash_blocks(log,"all",Some("com.demo"));assert!(got.contains("FATAL")&&!got.contains("am_anr"));
}
