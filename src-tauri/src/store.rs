//! 会话日志：磁盘上的 append-only JSONL 是唯一真相，内存的 `Session` 只是它折叠出来的投影。
//!
//! 为什么要这一层（原来的设计是纯内存，重启就没了）：
//!   · 用户要求「重启后对话还在」。内存 `Session` 一关就归零，没有别的副本。
//!   · 但直接「把 Session 整个序列化存盘」不行：轮询时它每 800ms 就被读一次，
//!     而落盘是追加写，两者节奏对不上；而且崩溃时写一半的文件会毁掉整份记录。
//!   · 追加日志天生解决这两点：一步一行，写完就 flush，崩溃最多丢最后半行。
//!
//! 三个读者读同一条序列（见 README 的架构图）：
//!   磁盘 current.jsonl / 内存投影 Session / 前端游标（seq 先留着，暂未接）
//!
//! 格式（每行一个 JSON 对象，`t` 是类型标签；不认识的行直接跳过，向前兼容）：
//!   {"t":"turn_start","v":1,"at":1699999999999,"serial":"emulator-5554","turn":"1a2b-3","goal":"打开 WLAN"}
//!   {"t":"step","v":1,"at":...,"turn":"1a2b-3","n":0,"index":0,"kind":"perceive","title":"看屏幕",
//!    "status":"done","ms":41,"detail":{...},"nodes_ref":"nodes/1a2b-3-0.json"}
//!   {"t":"approval","v":1,"at":...,"turn":"1a2b-3","risk":"device_mutate","title":...,"impact":...,"code":...}
//!   {"t":"turn_end","v":1,"at":...,"turn":"1a2b-3","reply":"已打开","finished":"done","total_ms":5200,"steps":1}
//!
//! 落盘纪律：
//!   · **只写终态步骤**（done / failed / rejected）。running / pending 是瞬态，崩溃丢了就丢了，
//!     反正那一步也没跑完，写进去反而会让重放出现「永远在跑」的幽灵步骤。
//!   · 控件树快照（每步最多 40 个节点、约 6.7 KB）不进日志正文，拆成 `nodes/` 下的独立文件，
//!     日志里只留 `nodes_ref`。这是把单轮体积从 100 KB 压到几 KB 的关键。
//!   · 每次 append 都 flush。进程崩溃不会丢（数据已交给 OS），只有断电才可能丢。

use crate::runner::{Session, Step, StepKind, StepState, Turn};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 当前格式版本。读到更大的版本就跳过那一行，避免新格式的行被旧代码误解。
pub const LOG_VERSION: u32 = 1;

/// 日志事件。`tag = "t"` 让每行自带类型，fold 时不用看上下文。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Event {
    TurnStart {
        v: u32,
        at: u64,
        serial: String,
        turn: String,
        goal: String,
    },
    Step {
        v: u32,
        at: u64,
        turn: String,
        /// 本轮内第几条（从 0 起，只用于给 nodes 文件起唯一名字）
        n: usize,
        index: usize,
        kind: StepKind,
        title: String,
        status: StepState,
        #[serde(default)]
        ms: Option<u64>,
        #[serde(default)]
        detail: Map<String, Value>,
        /// 相对 `nodes/` 的路径。没有控件树（动作步、校验步）时为空。
        #[serde(default)]
        nodes_ref: Option<String>,
    },
    Approval {
        v: u32,
        at: u64,
        turn: String,
        risk: String,
        title: String,
        impact: String,
        code: String,
    },
    TurnEnd {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        attachments: String,
        v: u32,
        at: u64,
        turn: String,
        #[serde(default)]
        reply: Option<String>,
        finished: String,
        total_ms: u64,
        steps: usize,
        /// 用户随这一轮发来的文件名。老日志没有这个字段，读出来就是空。
        #[serde(default)]
        files: Vec<String>,
    },
}

impl Event {
    fn version(&self) -> u32 {
        match self {
            Event::TurnStart { v, .. }
            | Event::Step { v, .. }
            | Event::Approval { v, .. }
            | Event::TurnEnd { v, .. } => *v,
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 单轮代号。用十六进制是为了直接当文件名用（nodes/<turn>-<n>.json）。
pub fn new_turn_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!("{:x}-{:x}", now_ms(), SEQ.fetch_add(1, Ordering::Relaxed))
}

/* ===================== 路径 =====================
放在 data/agent/sessions。
删除/解绑实例时通过 `purge()` 同步清理该实例目录，避免新建同名实例时恢复旧历史。
QGENIE_SESSIONS_DIR 只给测试和排查用。 */

pub fn sessions_root() -> PathBuf {
    if let Some(p) = std::env::var_os("QGENIE_SESSIONS_DIR") {
        return PathBuf::from(p);
    }
    crate::paths::agent().join("sessions")
}

/// AVD 名直接当目录名，必须过滤掉路径分隔符和 Windows 保留字符。
fn safe_key(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

pub fn dir_for(key: &str) -> PathBuf {
    sessions_root().join(safe_key(key))
}

/// 仅在首次探测真机时检查旧目录。既不搬动日志，也不猜测混合记录的归属。
pub fn physical_key(id: &str, aliases: &[String]) -> String {
    // 固定 FNV-1a，避免设备地址包含路径字符，也不依赖标准库哈希版本。
    let hash = id.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    let key = format!("physical-{hash:016x}");
    if !dir_for(&key).exists() {
        for alias in aliases {
            if !alias.chars().all(|c| c == '.') && owned_logs(&dir_for(alias), id) {
                return alias.clone();
            }
        }
    }
    key
}

fn owned_logs(dir: &std::path::Path, id: &str) -> bool {
    let mut paths = vec![dir.join("current.jsonl")];
    if let Ok(entries) = fs::read_dir(dir.join("archive")) {
        for entry in entries {
            let Ok(entry) = entry else { return false };
            let path = entry.path();
            if path.extension().is_some_and(|x| x == "jsonl") {
                paths.push(path);
            }
        }
    }
    let mut found = false;
    for path in paths {
        if !path.exists() {
            continue;
        }
        let Ok(file) = File::open(path) else {
            return false;
        };
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { return false };
            if !line.contains("\"turn_start\"") {
                continue;
            }
            match serde_json::from_str(&line) {
                Ok(Event::TurnStart { serial, .. }) if serial == id => found = true,
                _ => return false,
            }
        }
    }
    found
}

fn log_path(key: &str) -> PathBuf {
    dir_for(key).join("current.jsonl")
}

fn context_path(key: &str) -> PathBuf {
    dir_for(key).join("context.json")
}

/* ===================== 写 ===================== */

/// 一条会话的写句柄。持着文件句柄，避免每步都 open/close。
pub struct SessionLog {
    dir: PathBuf,
    turn: String,
    file: File,
    /// 本轮已经写了多少条 step，用作 nodes 文件名的唯一后缀
    written: usize,
    /// 本轮是否已经写过 turn_end。防止 bump() 反复触发时重复收尾。
    ended: bool,
}

impl SessionLog {
    /// 开一条日志并写 turn_start。
    ///
    /// `key` 是 AVD 名（决定落在哪个目录），`serial` 只是这次运行的实际设备端口，
    /// 记在事件里方便排查「这一轮是谁在跑」。两者分开是有意的：
    /// 目录必须稳（AVD 名），诊断信息要准（serial）。
    ///
    /// 失败返回 None：日志写不了不该让任务跑不起来，调用方按「没有日志」继续。
    pub fn open(key: &str, serial: &str, goal: &str) -> Option<SessionLog> {
        let dir = dir_for(key);
        fs::create_dir_all(&dir).ok()?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("current.jsonl"))
            .ok()?;
        let turn = new_turn_id();
        let mut log = SessionLog {
            dir,
            turn,
            file,
            written: 0,
            ended: false,
        };
        let ev = Event::TurnStart {
            v: LOG_VERSION,
            at: now_ms(),
            serial: serial.to_string(),
            turn: log.turn.clone(),
            goal: goal.to_string(),
        };
        if !log.write(&ev) {
            return None;
        }
        Some(log)
    }

    fn write(&mut self, ev: &Event) -> bool {
        let mut line = match serde_json::to_string(ev) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[store] 事件序列化失败: {e}");
                return false;
            }
        };
        line.push('\n');
        match self.file.write_all(line.as_bytes()) {
            Ok(()) => {
                // 进程崩溃不会丢（已在 OS 里），这里 flush 只是尽快把错误暴露出来
                let _ = self.file.flush();
                true
            }
            Err(e) => {
                eprintln!("[store] 写日志失败: {e}");
                false
            }
        }
    }

    /// 追加一条终态步骤。nodes 会先落到独立文件。
    pub fn step(&mut self, st: &Step) -> bool {
        let nodes_ref = st
            .nodes
            .as_ref()
            .filter(|n| !n.is_empty())
            .and_then(|n| self.write_nodes(self.written, n));
        let ev = Event::Step {
            v: LOG_VERSION,
            at: now_ms(),
            turn: self.turn.clone(),
            n: self.written,
            index: st.index,
            kind: st.kind.clone(),
            title: st.title.clone(),
            status: st.status.clone(),
            ms: st.ms,
            detail: st.detail.clone(),
            nodes_ref,
        };
        let ok = self.write(&ev);
        if ok {
            self.written += 1;
        }
        ok
    }

    /// 审批事件：只记不 fold。重启后旧审批卡必须作废（nonce 本来就一次性），
    /// 所以它纯粹是给「这一轮为什么停下」留证据。
    pub fn approval(&mut self, risk: &str, title: &str, impact: &str, code: &str) -> bool {
        let ev = Event::Approval {
            v: LOG_VERSION,
            at: now_ms(),
            turn: self.turn.clone(),
            risk: risk.to_string(),
            title: title.to_string(),
            impact: impact.to_string(),
            code: code.to_string(),
        };
        self.write(&ev)
    }

    /// 收尾。幂等：同一轮重复调用只写一次。
    pub fn turn_end(
        &mut self,
        reply: Option<String>,
        finished: &str,
        total_ms: u64,
        steps: usize,
        files: &[String],
        attachments: String,
    ) -> bool {
        if self.ended {
            return false;
        }
        let ev = Event::TurnEnd {
            attachments,
            v: LOG_VERSION,
            at: now_ms(),
            turn: self.turn.clone(),
            reply,
            finished: finished.to_string(),
            total_ms,
            steps,
            files: files.to_vec(),
        };
        let ok = self.write(&ev);
        if ok {
            self.ended = true;
        }
        ok
    }

    pub fn is_ended(&self) -> bool {
        self.ended
    }

    /// 控件树单独存：一轮 4 次感知 × 6.7 KB ≈ 27 KB，塞进日志正文会让文件迅速失控。
    fn write_nodes(&self, n: usize, nodes: &[Value]) -> Option<String> {
        let sub = self.dir.join("nodes");
        fs::create_dir_all(&sub).ok()?;
        let name = format!("{}-{}.json", self.turn, n);
        let txt = serde_json::to_string(nodes).ok()?;
        match fs::write(sub.join(&name), txt) {
            Ok(()) => Some(format!("nodes/{name}")),
            Err(e) => {
                eprintln!("[store] 写控件树失败: {e}");
                None
            }
        }
    }
}

/* ===================== 读（fold） ===================== */

/// 折叠中的「当前轮」。
#[derive(Default)]
struct OpenTurn {
    attachments: String,
    goal: String,
    steps: Vec<Step>,
    reply: Option<String>,
    finished: Option<String>,
    total_ms: u64,
    files: Vec<String>,
}

impl OpenTurn {
    fn is_empty(&self) -> bool {
        self.goal.trim().is_empty()
    }

    fn rounds(&self) -> usize {
        let mut seen: Vec<usize> = self.steps.iter().map(|s| s.index).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }

    fn into_turn(self) -> Turn {
        // 先算轮数再移动字段：rounds() 借用 self，放到后面就借不到已移走的字段了
        let steps = self.rounds();
        Turn {
            goal: self.goal,
            files: self.files,
            reply: self.reply,
            attachments: self.attachments,
            // 一轮有 turn_end 才有 finished；没有的话 fold 会补 "interrupted"
            finished: self.finished,
            steps,
            // 明细跟着走，历史轮才能展开看。fold 出来的步骤本来就没带控件树，
            // 体积和归档时剥过的一致。
            detail: self.steps,
            total_ms: self.total_ms,
            thinking: None,
            thinking_ms: 0,
        }
    }
}

/// 把日志文本折叠成 Session。纯函数，不碰文件系统，方便单测。
///
/// 归档语义和内存侧一致（`Runtime::settle_turn`）：
///   · 有 `turn_end` 的轮 → 进 `turns`
///   · 没有 `turn_end` 的轮（崩溃 / 被强杀）→ 留在「当前轮」位置，标 `interrupted`，
///     步骤明细保留，用户能看到上次停在哪一步
/// 于是「当前轮」永远是「没有结论的那一轮」，历史轮永远有结论。
pub fn fold(text: &str) -> Session {
    fold_log(text, false)
}

fn fold_log(text: &str, archived: bool) -> Session {
    let mut turns: Vec<Turn> = Vec::new();
    let mut cur = OpenTurn::default();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let ev: Event = match serde_json::from_str(line) {
            Ok(e) => e,
            // 崩溃时会留下半行，或将来格式变了。跳过，不让一行毁掉整份记录。
            Err(_) => continue,
        };
        if ev.version() > LOG_VERSION {
            continue;
        }

        match ev {
            Event::TurnStart { goal, .. } => {
                // 上一轮还没收到 turn_end（崩溃/断电）就开了新轮：先把它归档，
                // 标记成中断。否则它的步骤会被这一轮的 turn_start 直接覆盖掉。
                if !cur.is_empty() {
                    let mut t = cur;
                    if t.finished.is_none() {
                        t.finished = Some("interrupted".into());
                    }
                    turns.push(t.into_turn());
                }
                cur = OpenTurn {
                    goal,
                    ..Default::default()
                };
            }
            Event::Step {
                index,
                kind,
                title,
                status,
                ms,
                detail,
                nodes_ref,
                ..
            } => {
                cur.steps.push(Step {
                    index,
                    kind,
                    title,
                    status,
                    ms,
                    detail,
                    // 控件树本体不在日志里，只留引用；回放时按需读文件。
                    // 以前这里连引用一起丢了，结果历史轮永远看不到"当时那一屏"。
                    nodes: None,
                    nodes_ref,
                    // 已经在盘上了，别再写一遍
                    logged: true,
                });
            }
            Event::Approval { .. } => {
                // 旧审批卡不可恢复，故意忽略
            }
            Event::TurnEnd {
                attachments, reply,
                finished,
                total_ms,
                files,
                ..
            } => {
                cur.files = files;
                cur.reply = reply;
                cur.attachments = attachments;
                cur.finished = Some(finished);
                cur.total_ms = total_ms;
                // 有 turn_end 就是「已归档」，立刻搬进 turns——和内存里的
                // Runtime::settle_turn 保持同一套语义：当前轮只留给没跑完的那一轮。
                // 这样重启后每一轮走的是同一条渲染路径，形态和关掉前完全一致。
                if !cur.is_empty() {
                    turns.push(std::mem::take(&mut cur).into_turn());
                }
            }
        }
    }

    // 崩溃在跑一半：有 goal 但没 turn_end。保留现场（步骤还在），标成中断，
    // 这样用户能看到「上次跑到哪一步」而不是一片空白。
    if !cur.is_empty() && cur.finished.is_none() {
        cur.finished = Some("interrupted".into());
        // 归档没有运行中的「当前轮」，最后一轮即使未完成也要能复盘。
        if archived {
            turns.push(std::mem::take(&mut cur).into_turn());
        }
    }

    Session {
        // key 由 `load` 填（fold 只看得到文本，看不到这是哪个 AVD 的目录）
        key: String::new(),
        goal: cur.goal,
        files: cur.files,
        turns,
        running: false,
        steps: cur.steps,
        approval: None,
        finished: cur.finished,
        final_result: cur.reply,
        attachments: cur.attachments,
        total_ms: cur.total_ms,
        ..Default::default()
    }
}

/// 读某个 AVD 的日志并折叠。没有日志返回 None（新装 / 已清空）。
///
/// `key` 是 AVD 名。key 必须写回 Session——前端用 `if (!v.key)` 判「没有会话」
/// 然后整块清屏，少了这一句等于什么都没读到。
/// 历史恢复时，把只写着"第 N 轮"的占位步骤换成**具体动作**。
///
/// 日志是追加写的：标题在 push 那一刻就落盘了。运行时虽然会把标题改成
/// "第 1 轮 · 点按「搜索栏」"，但重开软件读历史时又会变回"第 1 轮"。
/// 折完事件后统一补一次，"看到的"和"存下的"才对得上。
fn retitle_rounds(steps: &mut [crate::runner::Step]) {
    for i in 0..steps.len() {
        let t = steps[i].title.trim().to_string();
        let is_placeholder = t.starts_with("第 ") && t.ends_with(" 轮") && t.chars().count() <= 8;
        if !is_placeholder {
            continue;
        }
        let idx = steps[i].index;
        let acts: Vec<String> = steps[i + 1..]
            .iter()
            .take_while(|s| s.index == idx)
            .filter(|s| !s.title.starts_with("第 "))
            .map(|s| s.title.clone())
            .collect();
        if acts.is_empty() {
            continue;
        }
        let head = if acts.len() == 1 {
            acts[0].clone()
        } else {
            format!("{} 等 {} 步", acts[0], acts.len())
        };
        steps[i].title = format!("{t} · {head}");
    }
}

pub fn load(key: &str) -> Option<Session> {
    let txt = fs::read_to_string(log_path(key)).ok()?;
    if txt.trim().is_empty() {
        return None;
    }
    let mut s = fold(&txt);
    retitle_rounds(&mut s.steps);
    s.key = key.to_string();
    Some(s)
}

/// 按引用读回一步的控件树快照。回放用：历史轮只带 `nodes_ref`，节点本体在
/// `nodes/<turn>-<n>.json`。引用是宿主自己写出来的，仍然要挡 `..`——
/// 这个函数将来可能被别的入口调用，路径校验不能靠"调用方一定可信"。
pub fn read_nodes(key: &str, reference: &str) -> Result<Vec<Value>, String> {
    let rel = reference
        .strip_prefix("nodes/")
        .ok_or("快照引用必须以 nodes/ 开头")?;
    if rel.is_empty()
        || rel.contains("..")
        || rel.contains('/')
        || rel.contains('\\')
        || rel.contains(':')
    {
        return Err("快照引用不合法".into());
    }
    let path = dir_for(key).join("nodes").join(rel);
    let txt = fs::read_to_string(&path).map_err(|e| format!("读不到快照：{e}"))?;
    serde_json::from_str::<Vec<Value>>(&txt).map_err(|e| format!("快照不是合法 JSON：{e}"))
}

/// 读某个 AVD 持久化的统一会话上下文（不含 system 消息）。
/// 损坏或不存在返回 None，调用方会回退成从 `turns` 补建。
pub fn load_context(key: &str) -> Option<Vec<Value>> {
    let txt = fs::read_to_string(context_path(key)).ok()?;
    if txt.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Vec<Value>>(&txt).ok()
}

/// 原子写某个 AVD 的统一会话上下文（每轮收尾写一次，避免半截 JSON 破坏下次对话）。
pub fn save_context(key: &str, messages: &[Value]) -> bool {
    let dir = dir_for(key);
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let path = context_path(key);
    let tmp = dir.join("context.json.tmp");
    let txt = match serde_json::to_string(messages) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[store] 序列化会话上下文失败: {e}");
            return false;
        }
    };
    if let Err(e) = fs::write(&tmp, txt) {
        eprintln!("[store] 写会话上下文失败: {e}");
        return false;
    }
    match fs::rename(&tmp, &path) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("[store] 替换会话上下文失败: {e}");
            let _ = fs::remove_file(&tmp);
            false
        }
    }
}

/// 日志、模型上下文、工作区一起轮换。目标预读成功后才移动文件，失败按相反顺序回退。
pub fn switch_session(
    key: &str,
    target: Option<&str>,
) -> Result<(Session, Option<String>), String> {
    let dir = archive_dir(key)?;
    if dir.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        return Err("会话目录无效".into());
    }
    let mut next = Session::default();
    if let Some(id) = target {
        archive_time(id).ok_or("无效的会话标识")?;
        let path = dir.join(format!("{id}.jsonl"));
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Err("会话不存在或已切换".into());
        }
        let data = fs::read_to_string(path).map_err(|e| format!("会话读取失败：{e}"))?;
        next = fold_log(&data, true);
        if next.turns.is_empty() {
            return Err("没有可恢复的对话".into());
        }
    }
    next.key = key.into();
    let out = new_turn_id();
    let current = log_path(key);
    let saved = current.is_file().then(|| out.clone());
    let mut moves = vec![];
    for (file, suffix) in [
        (context_path(key), "context.json"),
        (crate::runner::extensions::path(key), "workspace.json"),
        (current, "jsonl"),
    ] {
        let archived = |id: &str| dir.join(format!("{id}.{suffix}"));
        let regular = |p: &std::path::Path| match p.symlink_metadata() {
            Ok(m) if m.is_file() => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            _ => Err("会话文件无效或无法访问"),
        };
        if regular(&file)? {
            if regular(&archived(&out))? {
                return Err("会话标识冲突，请重试".into());
            }
            moves.push((file.clone(), archived(&out)));
        }
        if let Some(id) = target {
            if regular(&archived(id))? {
                moves.push((archived(id), file));
            }
        }
    }
    if !moves.is_empty() {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    for (i, (src, dst)) in moves.iter().enumerate() {
        if let Err(e) = fs::rename(src, dst) {
            for (from, to) in moves[..i].iter().rev() {
                fs::rename(to, from)
                    .map_err(|err| format!("会话切换回退失败，请检查会话目录：{err}"))?;
            }
            return Err(format!("会话切换失败，原会话已保留：{e}"));
        }
    }
    Ok((next, saved))
}

#[cfg(test)]
fn archive(key: &str) -> Option<PathBuf> {
    let (_, id) = switch_session(key, None).unwrap();
    Some(archive_dir(key).unwrap().join(format!("{}.jsonl", id?)))
}

#[derive(Serialize)]
pub struct ArchiveEntry {
    id: String,
    archived_at: u64,
    goals: Vec<String>,
}

// 归档 ID 只接受 new_turn_id 生成的两个十六进制字段，前端不能指定路径。
fn archive_time(id: &str) -> Option<u64> {
    let (stamp, seq) = id.split_once('-')?;
    if ![stamp, seq]
        .iter()
        .all(|s| !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    u64::from_str_radix(stamp, 16)
        .ok()
        .filter(|&ms| ms <= 8_640_000_000_000_000)
}

fn archive_dir(key: &str) -> Result<PathBuf, String> {
    if key.trim().is_empty() || key.chars().all(|c| c == '.') {
        return Err("请选择实例".into());
    }
    Ok(dir_for(key).join("archive"))
}

/// 打开窗口时只提取任务标题。跳过占绝大多数的步骤行，不加载上下文和控件树。
pub fn list_archives(key: &str) -> Result<Vec<ArchiveEntry>, String> {
    let entries = match fs::read_dir(archive_dir(key)?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("无法读取归档目录：{e}")),
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        let Some(archived_at) = archive_time(id) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let mut goals = Vec::new();
        if let Ok(file) = File::open(entry.path()) {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if !line.contains("\"turn_start\"") {
                    continue;
                }
                if let Ok(Event::TurnStart { v, goal, .. }) = serde_json::from_str(&line) {
                    if v <= LOG_VERSION && !goal.trim().is_empty() {
                        goals.push(goal);
                    }
                }
            }
        }
        list.push(ArchiveEntry {
            id: id.into(),
            archived_at,
            goals,
        });
    }
    list.sort_unstable_by_key(|item| std::cmp::Reverse(item.archived_at));
    Ok(list)
}

/// 时间轴拖动时反复取节点，只缓存最近一份只读日志。每次先检查文件仍存在。
pub fn archived_turns(key: &str, id: &str) -> Result<Arc<Vec<Turn>>, String> {
    struct Cached {
        path: PathBuf,
        modified: std::time::SystemTime,
        size: u64,
        turns: Arc<Vec<Turn>>,
    }
    static LAST: Mutex<Option<Cached>> = Mutex::new(None);
    archive_time(id).ok_or("无效的归档标识")?;
    let path = archive_dir(key)?.join(format!("{id}.jsonl"));
    let meta = fs::symlink_metadata(&path).map_err(|_| "归档不存在或无法访问")?;
    if !meta.is_file() {
        return Err("无效的归档文件".into());
    }
    let modified = meta.modified().map_err(|_| "无法读取归档时间")?;
    let mut cache = LAST.lock().map_err(|_| "无法访问归档缓存")?;
    if let Some(c) = cache.as_ref() {
        if c.path == path && c.modified == modified && c.size == meta.len() {
            return Ok(Arc::clone(&c.turns));
        }
    }
    let text = fs::read_to_string(&path).map_err(|_| "无法读取归档内容")?;
    let mut turns = fold_log(&text, true).turns;
    if turns.is_empty() {
        return Err("这份归档没有可读取的对话".into());
    }
    for turn in &mut turns {
        retitle_rounds(&mut turn.detail);
    }
    let turns = Arc::new(turns);
    *cache = Some(Cached {
        path,
        modified,
        size: meta.len(),
        turns: Arc::clone(&turns),
    });
    Ok(turns)
}

/// 彻底删除某个实例的全部会话记录（日志、统一上下文、控件树快照与归档）。
/// 用于删除/解绑实例（以及新建同名实例前兜底清理遗留目录），避免旧对话复活。
pub fn purge(key: &str) -> bool {
    if key.trim().is_empty() {
        return false;
    }
    let root = sessions_root();
    let dir = dir_for(key);
    if dir == root || !dir.exists() {
        return false;
    }
    match fs::remove_dir_all(&dir) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("[store] 删除会话目录失败 ({}): {e}", dir.display());
            false
        }
    }
}

#[test]
fn 历史里的轮次占位要补成动作() {
    use crate::runner::{Step, StepKind};
    let mut steps = vec![
        Step::new(0, StepKind::Act, "第 1 轮".to_string()),
        Step::new(0, StepKind::Act, "跳到设置页：battery".to_string()),
        Step::new(0, StepKind::Act, "页面已切换".to_string()),
        Step::new(1, StepKind::Act, "第 2 轮".to_string()),
        Step::new(1, StepKind::Perceive, "读取屏幕".to_string()),
    ];
    retitle_rounds(&mut steps);
    assert_eq!(steps[0].title, "第 1 轮 · 跳到设置页：battery 等 2 步");
    assert_eq!(steps[3].title, "第 2 轮 · 读取屏幕");
}

#[cfg(test)]
mod tests {
    #[test]
    fn 同型号真机分开且仅沿用归属明确的旧日志() {
        assert_ne!(physical_key("one", &[]), physical_key("two", &[]));
        let dir = std::env::temp_dir().join(new_turn_id());
        fs::create_dir_all(dir.join("archive")).unwrap();
        let log = r#"{"t":"turn_start","v":1,"at":1,"serial":"one","turn":"T","goal":"示例"}"#;
        fs::write(dir.join("current.jsonl"), log).unwrap();
        assert!(owned_logs(&dir, "one"));
        assert!(!owned_logs(&dir, "two"));
        fs::write(dir.join("archive/1-1.jsonl"), log.replace("one", "two")).unwrap();
        assert!(!owned_logs(&dir, "one"));
        fs::remove_dir_all(dir).unwrap();
    }

    use super::*;

    fn step_line(n: usize, index: usize, kind: &str, status: &str) -> String {
        format!(
            r#"{{"t":"step","v":1,"at":1,"turn":"T","n":{n},"index":{index},"kind":"{kind}","title":"s{n}","status":"{status}","ms":10,"detail":{{}}}}"#
        )
    }

    #[test]
    fn 正常的一轮能原样折叠回来() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T","goal":"打开 WLAN"}"#.to_string(),
            step_line(0, 0, "perceive", "done"),
            step_line(1, 0, "act", "done"),
            step_line(2, 1, "perceive", "done"),
            step_line(3, 1, "verify", "done"),
            r#"{"t":"turn_end","v":1,"at":9,"turn":"T","reply":"已打开","finished":"done","total_ms":5200,"steps":2}"#.to_string(),
        ]
        .join("\n");

        let s = fold(&txt);
        // fold 只看文本，key 由 load 填；这里只验内容
        assert!(s.key.is_empty());
        // 有 turn_end 就算归档，所以这一轮在 turns 里，当前轮是空的
        assert_eq!(s.turns.len(), 1);
        assert_eq!(s.turns[0].goal, "打开 WLAN");
        assert!(s.goal.is_empty());
        assert!(s.steps.is_empty());
        // 明细跟着轮次走，历史轮才能展开看
        assert_eq!(s.turns[0].detail.len(), 4);
        assert_eq!(s.turns[0].steps, 2);
        assert_eq!(s.turns[0].finished.as_deref(), Some("done"));
        assert_eq!(s.turns[0].reply.as_deref(), Some("已打开"));
        assert_eq!(s.turns[0].total_ms, 5200);
        assert!(!s.running);
        // 从盘上来的步骤不该再被当成「待落盘」
        assert!(s.turns[0].detail.iter().all(|x| x.logged));
    }

    #[test]
    fn 第二轮开始会把第一轮归档() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T1","goal":"第一条"}"#.to_string(),
            step_line(0, 0, "perceive", "done"),
            r#"{"t":"turn_end","v":1,"at":9,"turn":"T1","reply":"好","finished":"done","total_ms":1000,"steps":1}"#.to_string(),
            r#"{"t":"turn_start","v":1,"at":10,"serial":"emu-1","turn":"T2","goal":"第二条"}"#.to_string(),
            step_line(1, 0, "perceive", "done"),
        ]
        .join("\n");

        let s = fold(&txt);
        assert_eq!(s.turns.len(), 1);
        assert_eq!(s.turns[0].goal, "第一条");
        assert_eq!(s.turns[0].steps, 1);
        assert_eq!(s.turns[0].reply.as_deref(), Some("好"));
        // 当前轮是第二条
        assert_eq!(s.goal, "第二条");
        assert_eq!(s.steps.len(), 1);
    }

    #[test]
    fn 崩溃留下的半行不影响前面() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T","goal":"目标"}"#
                .to_string(),
            step_line(0, 0, "perceive", "done"),
            r#"{"t":"step","v":1,"at":2,"turn":"T","n":1,"index":0,"kin"#.to_string(), // 截断
        ]
        .join("\n");

        let s = fold(&txt);
        assert_eq!(s.steps.len(), 1);
        assert_eq!(s.goal, "目标");
    }

    #[test]
    fn 没有_turn_end_的轮标成中断且保留现场() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T","goal":"跑到一半崩了"}"#
                .to_string(),
            step_line(0, 0, "perceive", "done"),
            step_line(1, 0, "act", "done"),
        ]
        .join("\n");

        let s = fold(&txt);
        assert_eq!(s.finished.as_deref(), Some("interrupted"));
        // 现场不丢：还能看到崩之前跑了两步
        assert_eq!(s.steps.len(), 2);
        assert_eq!(s.goal, "跑到一半崩了");
    }

    #[test]
    fn 未来版本的行被跳过而不是误解() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T","goal":"目标"}"#.to_string(),
            r#"{"t":"step","v":99,"at":2,"turn":"T","n":0,"index":0,"kind":"act","title":"新格式","status":"done"}"#.to_string(),
        ]
        .join("\n");

        let s = fold(&txt);
        assert_eq!(s.steps.len(), 0);
        assert_eq!(s.goal, "目标");
    }

    #[test]
    fn 未知事件类型被忽略() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T","goal":"目标"}"#
                .to_string(),
            r#"{"t":"whatever_future_event","v":1,"at":2,"blob":"..."}"#.to_string(),
            step_line(0, 0, "perceive", "done"),
        ]
        .join("\n");

        let s = fold(&txt);
        assert_eq!(s.steps.len(), 1);
    }

    #[test]
    fn 审批事件不恢复成待审批() {
        let txt = [
            r#"{"t":"turn_start","v":1,"at":1,"serial":"emu-1","turn":"T","goal":"改设置"}"#.to_string(),
            r#"{"t":"approval","v":1,"at":2,"turn":"T","risk":"device_mutate","title":"关闭 WLAN","impact":"会断网","code":"tap"}"#.to_string(),
        ]
        .join("\n");

        let s = fold(&txt);
        // 重启后不该冒出一张旧审批卡（nonce 早就失效了）
        assert!(s.approval.is_none());
    }

    #[test]
    fn 会话键被过滤成安全目录名() {
        assert_eq!(safe_key("Pixel_8_API_34"), "Pixel_8_API_34");
        assert_eq!(safe_key("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(safe_key("a b/c"), "a_b_c");
        assert_eq!(safe_key(""), "unknown");
    }

    #[test]
    fn 空日志折叠成空会话() {
        let s = fold("");
        assert!(s.key.is_empty());
        assert!(s.goal.is_empty());
        assert!(s.turns.is_empty());
        assert!(s.steps.is_empty());
        assert!(s.finished.is_none());
    }

    /* ---- 真实落盘闭环：Runtime 写 → 进程重开后 load 读回 ----
    这两个测试要改进程级环境变量 QGENIE_SESSIONS_DIR，并行跑会互相踩，
    所以用一把锁串起来。纯 fold 的测试不读环境变量，不受影响。 */

    static FS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn fs_test_lock() -> std::sync::MutexGuard<'static, ()> {
        // 上一个测试 panic 会让锁中毒，这里直接取回内部值继续，不要连坐
        FS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn 闭环_跑完一轮后重开能读回完整对话() {
        use crate::runner::{Runtime, StepKind, StepState};

        let _guard = fs_test_lock();
        let dir = std::env::temp_dir().join(format!("qgenie-test-{}", new_turn_id()));
        std::env::set_var("QGENIE_SESSIONS_DIR", &dir);

        {
            let rt = Runtime::new();
            // 相当于 agent_run：开日志 + 把会话置成「在跑」
            *rt.log.lock().unwrap() =
                SessionLog::open("Pixel_8_API_34", "emulator-5554", "帮我打开 WLAN");
            {
                let mut s = rt.session.lock().unwrap();
                s.key = "Pixel_8_API_34".into();
                s.goal = "帮我打开 WLAN".into();
                s.running = true;
            }
            rt.bump();

            // 感知步：先 pending，此刻不该落盘
            rt.push_step(Step::new(0, StepKind::Perceive, "看屏幕"));
            // 变成终态并带上控件树
            rt.patch_last(|s| {
                s.status = StepState::Done;
                s.ms = Some(41);
                s.nodes = Some(vec![
                    serde_json::json!({"c":"TextView","t":"WLAN","b":[0,10,100,60]}),
                ]);
            });
            // 动作步：故意停在 running，验证瞬态不落盘
            rt.push_step(Step::new(0, StepKind::Act, "思考下一步"));

            // 收尾（相当于 run() 最后一个 block）
            {
                let mut s = rt.session.lock().unwrap();
                s.running = false;
                s.finished = Some("done".into());
                s.final_result = Some("已经打开了".into());
                s.total_ms = 1200;
            }
            rt.bump();

            // 这一条断言盯着那个 bug：一轮跑完必须**立刻**归档。
            // 拖到下次发送才归档的话，这里 turns 会是空的、goal 还在，
            // 前端发送时就会把这一轮先清掉再等轮询补回来（用户看到的「被覆盖又恢复」）。
            let snap = rt.snapshot();
            assert_eq!(snap.turns.len(), 1, "跑完就该归档");
            assert_eq!(snap.turns[0].goal, "帮我打开 WLAN");
            assert!(snap.goal.is_empty(), "归档后当前轮必须清空");
            assert!(snap.steps.is_empty(), "步骤已经搬到 turns 里");
            assert_eq!(snap.turns[0].detail.len(), 1);
            /* 归档**必须**保留控件树：回放读的就是它。
            以前这里断言的是 is_none()，那条断言把 bug 当成规格钉死了——
            刚跑完的轮次既没 nodes 也没 nodes_ref，回放显示"没有快照"。 */
            assert!(
                snap.turns[0].detail[0].nodes.as_ref().map(|n| n.len()) == Some(1),
                "归档后要保留控件树，否则回放看不到这一屏"
            );
        }

        // 模拟「关掉程序再打开」：只剩磁盘
        let s = load("Pixel_8_API_34").expect("应该能从日志里读回会话");
        assert_eq!(s.key, "Pixel_8_API_34");
        // 跑完就归档：这一轮在 turns 里，当前轮是空的
        assert!(s.goal.is_empty());
        assert!(s.steps.is_empty());
        assert_eq!(s.turns.len(), 1);
        let t = &s.turns[0];
        assert_eq!(t.goal, "帮我打开 WLAN");
        // 只有那条终态的感知步；running 中的动作步被丢掉了
        assert_eq!(t.detail.len(), 1);
        assert_eq!(t.detail[0].title, "看屏幕");
        assert_eq!(t.detail[0].ms, Some(41));
        assert_eq!(t.finished.as_deref(), Some("done"));
        assert_eq!(t.reply.as_deref(), Some("已经打开了"));
        assert_eq!(t.total_ms, 1200);
        assert!(!s.running);

        // 控件树被拆到独立文件，没混进日志正文
        let nodes_dir = dir.join("Pixel_8_API_34").join("nodes");
        let n = std::fs::read_dir(&nodes_dir)
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(n, 1, "nodes 目录应该正好有一个文件");
        let body =
            std::fs::read_to_string(dir.join("Pixel_8_API_34").join("current.jsonl")).unwrap();
        assert!(!body.contains("\"c\":\"TextView\""), "控件树不该进日志正文");
        assert!(body.contains("nodes_ref"), "日志里应该留 nodes_ref");

        // 回放的关键一步：折叠后的步骤能按引用把节点读回来
        let r = t.detail[0]
            .nodes_ref
            .clone()
            .expect("历史步应保留 nodes_ref");
        let nodes = read_nodes("Pixel_8_API_34", &r).expect("应当能读回快照");
        assert_eq!(nodes[0]["t"], "WLAN");
        assert_eq!(nodes[0]["b"][0], 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 快照引用是宿主写的，但读入口不能假设调用方永远可信。
    #[test]
    fn 过程片段可恢复且历史列表不传原文() {
        let text = [
            serde_json::json!({"t":"turn_start","v":1,"at":1,"serial":"emu","turn":"T","goal":"任务"}),
            serde_json::json!({"t":"step","v":1,"at":2,"turn":"T","n":0,"index":0,"kind":"act","title":"检查","status":"done","ms":10,
                "detail":{"过程消息":[{"thinking":"第一段","text":"检查中","ms":2040},{"thinking":"第二段","text":"","ms":1020}]}})
        ].map(|s|s.to_string()).join("\n");
        let interrupted = fold(&text);
        assert_eq!(interrupted.steps[0].detail["过程消息"][0]["text"],"检查中");
        let complete = fold(&format!("{text}\n{}",serde_json::json!({"t":"turn_end","v":1,"at":3,"turn":"T","reply":"回答","attachments":"文件","finished":"done","total_ms":3800,"steps":1})));
        let row = serde_json::json!(complete.turns[0]);
        assert_eq!(row["progress"]["ms"],3060);
        assert_eq!(row["reply"],"回答");
        assert_eq!(row["attachments"],"文件");
        assert!(!row.to_string().contains("第一段"));
    }

    #[test]
    fn 快照引用挡路径穿越() {
        assert!(read_nodes("Pixel_8_API_34", "../secret").is_err());
        assert!(read_nodes("Pixel_8_API_34", "nodes/../secret").is_err());
        assert!(read_nodes("Pixel_8_API_34", "nodes/a/b").is_err());
        assert!(
            read_nodes("Pixel_8_API_34", "nodes/ok.json").is_err(),
            "不存在就是不存在"
        );
    }

    #[test]
    fn 归档按实例只读回放并保留中断轮附件与控件树() {
        let _guard = fs_test_lock();
        let dir = std::env::temp_dir().join(format!("qgenie-test-{}", new_turn_id()));
        std::env::set_var("QGENIE_SESSIONS_DIR", &dir);
        let mut log = SessionLog::open("A", "emu", "测试").unwrap();
        let mut step = Step::new(0, StepKind::Perceive, "观察");
        step.nodes = Some(vec![serde_json::json!({"t":"旧画面"})]);
        assert!(log.step(&step));
        log.turn_end(Some("已完成".into()), "done", 123, 1, &["a.png".into()], String::new());
        drop(log);
        drop(SessionLog::open("A", "emu", "未结束").unwrap());
        let path = archive("A").unwrap();
        let folder = path.parent().unwrap();
        fs::write(folder.join("1-2.jsonl"), "损坏").unwrap();
        fs::write(folder.join("1-2.context.json"), "[]").unwrap();
        fs::write(folder.join("other.jsonl"), "").unwrap();
        drop(SessionLog::open("A", "emu", "新对话").unwrap());
        let list = list_archives("A").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].goals, ["测试", "未结束"]);
        let id = &list[0].id;
        let turns = archived_turns("A", id).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].files, ["a.png"]);
        assert_eq!(turns[0].reply.as_deref(), Some("已完成"));
        assert_eq!(turns[1].finished.as_deref(), Some("interrupted"));
        let reference = turns[0].detail[0].nodes_ref.as_ref().unwrap();
        assert_eq!(read_nodes("A", reference).unwrap()[0]["t"], "旧画面");
        assert_eq!(load("A").unwrap().goal, "新对话");
        assert!(list_archives("B").unwrap().is_empty());
        assert!(archived_turns("B", id).is_err());
        assert!(archived_turns("..", id).is_err());
        for invalid in ["../current", "1-2.context", "a/b", "1-2", ""] {
            assert!(archived_turns("A", invalid).is_err());
        }
        fs::remove_file(path).unwrap();
        assert!(archived_turns("A", id).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn 切换恢复上下文和工程且失败时保留当前会话() {
        let _guard = fs_test_lock();
        let key = new_turn_id();
        let write = |goal: &str| {
            let mut log = SessionLog::open(&key, "test", goal).unwrap();
            log.turn_end(Some(goal.into()), "done", 1, 0, &[], String::new());
            assert!(save_context(
                &key,
                &[serde_json::json!({"role":"user","content":goal})]
            ));
            let rt = crate::runner::Runtime::new();
            rt.set_avd(&key);
            rt.bind_workspace(Some(crate::runner::extensions::Workspace {
                plugin: "demo".into(),
                id: goal.into(),
                label: goal.into(),
                summary: "".into(),
            }))
            .unwrap();
        };
        write("A");
        let (blank, id) = switch_session(&key, None).unwrap();
        assert!(
            blank.turns.is_empty()
                && load_context(&key).is_none()
                && crate::runner::extensions::restore(&key, None).is_none()
        );
        write("B");
        assert!(switch_session(&key, Some("../A")).is_err());
        assert!(switch_session(&key, Some("a-0")).is_err());
        assert!(switch_session("other", id.as_deref()).is_err());
        assert_eq!(load(&key).unwrap().turns[0].goal, "B");
        let (a, b_id) = switch_session(&key, id.as_deref()).unwrap();
        assert_eq!(a.turns[0].goal, "A");
        assert_eq!(load_context(&key).unwrap()[0]["content"], "A");
        assert_eq!(
            crate::runner::extensions::restore(&key, None).unwrap().id,
            "A"
        );
        write("A2");
        let (b, new_id) = switch_session(&key, b_id.as_deref()).unwrap();
        assert_eq!(b.turns[0].goal, "B");
        assert_eq!(load_context(&key).unwrap()[0]["content"], "B");
        assert_eq!(
            crate::runner::extensions::restore(&key, None).unwrap().id,
            "B"
        );
        assert_eq!(
            archived_turns(&key, new_id.as_deref().unwrap())
                .unwrap()
                .len(),
            2
        );
        assert_eq!(list_archives(&key).unwrap().len(), 1);
    }

    #[test]
    fn 清空会把日志挪进_archive_而不是删掉() {
        let _guard = fs_test_lock();
        let dir = std::env::temp_dir().join(format!("qgenie-test-{}", new_turn_id()));
        std::env::set_var("QGENIE_SESSIONS_DIR", &dir);

        let mut log = SessionLog::open("Pixel_8_API_34", "emulator-5554", "目标").unwrap();
        log.turn_end(Some("好".into()), "done", 100, 0, &[], String::new());
        drop(log);

        assert!(archive("Pixel_8_API_34").is_some());
        // 活动日志没了，但内容还在 archive 里
        assert!(load("Pixel_8_API_34").is_none());
        let arch = std::fs::read_dir(dir.join("Pixel_8_API_34").join("archive"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(arch, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 统一上下文落盘与清空归档() {
        let _guard = fs_test_lock();
        let dir = std::env::temp_dir().join(format!("qgenie-ctx-{}", new_turn_id()));
        std::env::set_var("QGENIE_SESSIONS_DIR", &dir);

        let msgs = vec![
            serde_json::json!({"role":"user","content":"目标：打开设置"}),
            serde_json::json!({"role":"assistant","content":"已打开设置"}),
        ];
        assert!(save_context("Pixel_8_API_34", &msgs));
        let loaded = load_context("Pixel_8_API_34").expect("应能读回统一上下文");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1]["content"], "已打开设置");

        // 清空归档后，活动 context.json 必须消失，但 archive 里留档
        archive("Pixel_8_API_34");
        assert!(load_context("Pixel_8_API_34").is_none());
        let arch = std::fs::read_dir(dir.join("Pixel_8_API_34").join("archive"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(arch, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 删除实例时彻底清空会话目录不再恢复() {
        let _guard = fs_test_lock();
        let dir = std::env::temp_dir().join(format!("qgenie-purge-{}", new_turn_id()));
        std::env::set_var("QGENIE_SESSIONS_DIR", &dir);

        let mut log = SessionLog::open("agent-01", "emulator-5554", "打开时钟").unwrap();
        log.turn_end(Some("完成".into()), "done", 120, 0, &[], String::new());
        drop(log);
        let msgs = vec![serde_json::json!({"role": "user", "content": "打开时钟"})];
        assert!(save_context("agent-01", &msgs));
        assert!(load("agent-01").is_some());
        assert!(load_context("agent-01").is_some());

        assert!(purge("agent-01"));
        assert!(!dir.join("agent-01").exists(), "整个会话目录应被彻底删除");
        assert!(load("agent-01").is_none(), "新建同名实例不应再恢复旧对话");
        assert!(
            load_context("agent-01").is_none(),
            "新建同名实例不应再恢复旧上下文"
        );
        assert!(!purge("agent-01"), "重复清理不存在目录应安全返回 false");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
