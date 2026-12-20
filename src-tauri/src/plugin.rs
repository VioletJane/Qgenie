//! 插件清单与发现。
//!
//! 这一步**只做"认识插件"**：扫描目录、校验清单、记住启用状态。
//! 没有加载器、没有 iframe、没有任何执行——插件代码一个字节都不会被跑起来。
//!
//! 目录布局（和 agent.json 同级，跟着应用走，不跟着工作区走）：
//! ```text
//! Qgenie/
//!   plugins\
//!     com.example.hello\
//!       manifest.json
//!       ui.html          ← 以后才有用，这一步不读
//!   data/config/plugins.json         ← 启用状态，**故意放在插件目录外面**
//! ```
//! 状态放外面是因为插件目录是"用户/第三方直接往里扔东西"的地方，
//! 状态文件放进去，既会被当成一个插件目录扫到，用户删插件时也容易连带删掉。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::tool::Cap;

const MANIFEST: &str = "manifest.json";
const OFFICIAL_SEEDED_FILE: &str = ".official_seeded.json";

/// 官方随应用预装的内置插件清单：(id, 展示名, create_template_in 模板类型, 内置版本号)。
/// 首次启动自动落盘到 plugins/（默认关闭，用户打开开关时再走标准授权），
/// 并在前端列表中以绿色「官方」标签区分；若已安装旧版本则在启动时无损覆盖模板文件（保留 data/ 与授权）。
// 宿主内置的受限公开浏览策略。插件声明不能自行提高限额。
pub const PUBLIC_BROWSER: &str = "com.qgenie.big-fat-fish";
pub fn requires_public_scope(id: &str) -> bool { id == PUBLIC_BROWSER }

pub const WORKSHOP:&str="com.qgenie.workshop";
pub fn workshop_enabled() -> bool {
    enabled_ids().contains(WORKSHOP) && dir().is_ok_and(|root|
        manifest_of(WORKSHOP).is_ok_and(|m|m.id==WORKSHOP && validate(&m,WORKSHOP,Some(&root.join(WORKSHOP))).is_empty()))
}
pub const OFFICIAL_PLUGINS: &[(&str, &str, &str, &str)] = &[
    ("com.qgenie.perf-hud", "性能悬浮窗", "perf-hud", "0.3.2"),
    (PUBLIC_BROWSER, "大肥鱼", "big-fat-fish", "1.1.0"),
    ("com.qgenie.adb-terminal", "迷你 ADB 终端", "adb-terminal", "0.1.0"),
    ("com.qgenie.apk-watch", "APK 热装监听", "apk-watch", "0.1.0"),
    (WORKSHOP, "应用工坊", "workshop", "1.6.0"),
    ("com.qgenie.themes", "主题工坊", "theme", "1.1.0"),
];

pub fn is_official_id(id: &str) -> bool {
    OFFICIAL_PLUGINS.iter().any(|(oid, _, _, _)| *oid == id)
}

fn parse_semver(v: &str) -> (u32, u32, u32) {
    let mut it = v.trim().trim_start_matches('v').split('.');
    let p = |s: Option<&str>| {
        s.and_then(|x| x.split('-').next())
            .and_then(|x| x.parse::<u32>().ok())
            .unwrap_or(0)
    };
    (p(it.next()), p(it.next()), p(it.next()))
}

/// 插件根目录，不存在就建。
pub fn dir() -> Result<PathBuf, String> {
    let d = crate::paths::plugins();
    std::fs::create_dir_all(&d).map_err(|e| format!("创建插件目录失败: {e}"))?;
    Ok(d)
}

fn state_path() -> Option<PathBuf> {
    Some(crate::paths::config().join("plugins.json"))
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    enabled: Vec<String>,
    /// 插件 id → 安装来源（本地目录或 git 地址）。
    /// 只用于「这是从哪来的」这一句展示，不参与加载判断——
    /// 来源不该影响能不能跑，只该影响用户敢不敢用。
    #[serde(default)]
    sources: BTreeMap<String, String>,
    /// 插件 id → 用户填的配置。**宿主侧持有**，不是插件的数据目录：
    /// 这是「用户为这个插件设的参数」，卸载插件时该跟着一起走，而 data/ 是插件的私产。
    #[serde(default)]
    config: BTreeMap<String, serde_json::Value>,
    /// 插件 id → 用户**批准过**的能力。和清单里的"申请"分开存：
    /// 清单升级后新增的能力不在这个集合里，闸门会拒绝，用户必须再看一遍——
    /// 如果直接拿清单当授权，插件加一行 capabilities 就静默拿到了新权限。
    /// 键存在但值是空数组 = 用户看过授权页并全部拒绝，这是合法状态；
    /// 键根本不存在 = 从没问过，不能启用。
    #[serde(default)]
    approved: BTreeMap<String, Vec<String>>,
    /// 插件 id → 能力 → 允许的对象（实例名 / 域名）。
    /// 和 approved 分开存：批准是"给不给"，作用域是"给到哪儿"，
    /// 两者生命周期不同——撤销能力时作用域可以留着，下次再批准还用它。
    /// 空列表 = 不限制（用户在授权页没勾具体对象）。
    #[serde(default)]
    scopes: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

fn load_state() -> HashSet<String> {
    let Some(p) = state_path() else {
        return HashSet::new();
    };
    let Ok(t) = std::fs::read_to_string(p) else {
        return HashSet::new();
    };
    serde_json::from_str::<State>(&t)
        .map(|s| s.enabled.into_iter().collect())
        .unwrap_or_default()
}

fn load_sources() -> BTreeMap<String, String> {
    let Some(p) = state_path() else {
        return BTreeMap::new();
    };
    let Ok(t) = std::fs::read_to_string(p) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<State>(&t)
        .map(|s| s.sources)
        .unwrap_or_default()
}

fn load_configs() -> BTreeMap<String, serde_json::Value> {
    let Some(p) = state_path() else {
        return BTreeMap::new();
    };
    let Ok(t) = std::fs::read_to_string(p) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<State>(&t)
        .map(|s| s.config)
        .unwrap_or_default()
}

fn load_approved() -> BTreeMap<String, Vec<String>> {
    let Some(p) = state_path() else {
        return BTreeMap::new();
    };
    let Ok(t) = std::fs::read_to_string(p) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<State>(&t)
        .map(|s| s.approved)
        .unwrap_or_default()
}

fn load_scopes() -> BTreeMap<String, BTreeMap<String, Vec<String>>> {
    let Some(p) = state_path() else {
        return BTreeMap::new();
    };
    let Ok(t) = std::fs::read_to_string(p) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<State>(&t)
        .map(|s| s.scopes)
        .unwrap_or_default()
}

/// 启用状态跨会话。启动时要按这张表把运行时拉起来，
/// 否则重启后开关是开的、进程却不在，只有 agent 调工具时才发现。
pub fn enabled_ids() -> HashSet<String> {
    load_state()
}

/* ================= 授权 ================= */

/// 一条能力在授权页上的样子。文案全部来自 `tool.rs` 的 CAPS，
/// 不在这里手写第二份——两处标题一旦不一样，用户会以为自己看错了。
#[derive(Serialize)]
pub struct CapView {
    pub id: String,
    pub title: String,
    pub tier: String,
    pub approval: String,
    /// 插件自己在清单里写的申请理由。空字符串 = 作者没写。
    pub why: String,
    pub granted: bool,
    /// 这条能力的作用域类型：`device`（实例）/ `net`（域名）/ 空（不适用）。
    /// 界面据此决定显示多选框还是域名输入框——不要让前端自己维护一份映射表。
    pub scope_kind: String,
    /// 用户已选的对象。空 = 不限制。
    pub scope: Vec<String>,
}

/// 一条能力的作用域类型：
/// 设备/AVD/委托 Agent 类按实例、网络按域名、文件系统按本地目录。
pub fn scope_kind_of(cap: &str) -> &'static str {
    if cap.starts_with("device.") || cap.starts_with("avd.") || cap == "agent.invoke" {
        "device"
    } else if cap == "net.egress" {
        "net"
    } else if cap == "fs.read" || cap == "fs.write" {
        "path"
    } else {
        ""
    }
}

#[derive(Serialize)]
pub struct ApprovalPreview {
    /// 用户看过这一页吗。没看过 = 不能启用；看过但全部拒绝 = 可以启用，但什么都没给。
    pub reviewed: bool,
    /// 声明了但没批准的能力 id。前端据此提示"还有 N 条没授权"。
    pub need: Vec<String>,
    pub all: Vec<CapView>,
}

/// 列表上能直接看见的一条失败。`summary` 是一句人话，`detail` 展开后才看——
/// 堆栈、命令行这类东西不该占着列表，但也不能丢，排查时要能看到。
#[derive(Serialize)]
pub struct Issue {
    pub kind: String,
    /// error / warn。列表用它决定颜色，不参与逻辑判断。
    pub level: String,
    pub title: String,
    pub summary: String,
    pub detail: String,
}

/// 把错误原文收成"能读"的一段：去掉堆栈帧（`at ...`）和空行。
/// 验收要求不出现裸露堆栈——用户看 `at async Promise.all` 学不到任何东西，
/// 真正有用的是第一行"哪里、什么错"。
fn human_detail(raw: &str) -> String {
    let kept: Vec<&str> = raw
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("at "))
        .collect();
    kept.join("\n").chars().take(800).collect()
}

fn first_line(raw: &str) -> String {
    raw.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

fn add_issue(out: &mut Vec<Issue>, seen: &mut HashSet<String>, issue: Issue) {
    // 同一句话只留一条：一个每 400ms 重启的进程能把同一个错刷满整个列表
    let key = format!("{}|{}", issue.kind, issue.summary);
    if seen.insert(key) {
        out.push(issue);
    }
}

/// 一个插件的全部可见问题。顺序 = 用户该处理的优先级：
/// 清单坏了先修清单；配置错其次；然后是运行时、授权、数据、最近调用。
fn collect_issues(info: &PluginInfo, m: &Manifest) -> Vec<Issue> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mk = |kind: &str, level: &str, title: &str, raw: &str| Issue {
        kind: kind.to_string(),
        level: level.to_string(),
        title: title.to_string(),
        summary: first_line(raw),
        detail: human_detail(raw),
    };

    if let Some(e) = &info.error {
        add_issue(&mut out, &mut seen, mk("manifest", "error", "清单有问题", e));
    }
    let cfg: Vec<String> = config_errors(&info.id, m);
    if !cfg.is_empty() {
        add_issue(
            &mut out,
            &mut seen,
            mk("config", "error", "配置有问题", &cfg.join("；")),
        );
    }
    if let Some(e) = &info.runtime_error {
        add_issue(&mut out, &mut seen, mk("runtime", "error", "运行时没起来", e));
    }
    if !info.capabilities.is_empty() {
        let titles: Vec<&str> = info
            .pending_caps
            .iter()
            .filter_map(|id| Cap::by_id(id).map(|c| c.title()))
            .collect();
        if !info.reviewed {
            add_issue(
                &mut out,
                &mut seen,
                mk(
                    "auth",
                    "warn",
                    "还没授权",
                    &format!("{} 条能力等确认：{}", titles.len(), titles.join("、")),
                ),
            );
        } else if !titles.is_empty() {
            add_issue(
                &mut out,
                &mut seen,
                mk(
                    "auth",
                    "warn",
                    "部分能力未授权",
                    &format!("相关调用会被拒绝：{}", titles.join("、")),
                ),
            );
        }
    }
    if let Some(e) = &info.store_recovered {
        add_issue(&mut out, &mut seen, mk("data", "warn", "数据文件修复过", e));
    }
    if let Some(f) = crate::runtime::last_failure(&info.id) {
        /* 运行时根本没起来时，"最近一次调用失败"只是同一条因果的下游，
           再列一条会把真正的原因挤下去。 */
        let downstream = info.runtime_error.is_some() && f.code == "unavailable";
        if !downstream && !f.cap.is_empty() {
            add_issue(
                &mut out,
                &mut seen,
                mk(
                    "call",
                    "warn",
                    "最近一次能力调用失败",
                    &format!(
                        "{}（{}）· 错误码 {} · 参数没有记录",
                        f.method, f.cap, f.code
                    ),
                ),
            );
        } else if !downstream && f.code == "timeout" {
            add_issue(
                &mut out,
                &mut seen,
                mk("call", "warn", "插件响应超时", &format!("{} 没有按时返回", f.method)),
            );
        }
    }
    out
}

/// 闸门真正拿到的能力：**清单声明 ∩ 用户批准**。
/// 只拿声明 = 插件写一行清单就自动拿到权限；只拿批准 = 插件删了能力后
/// 旧批准还留在界面上。交集是唯一说得清的口径。
pub fn granted_from(declared: &[String], approved: &[String]) -> Vec<String> {
    declared
        .iter()
        .filter(|c| approved.iter().any(|a| a == *c))
        .cloned()
        .collect()
}

fn declared_caps(m: &Manifest) -> Vec<String> {
    m.capabilities.iter().map(|c| c.id().to_string()).collect()
}

/// 从磁盘重读清单。授权页和启用判定都用它——拿一份内存里缓存的旧清单，
/// 用户刚改完 manifest 就会看到和实际不符的权限表。
pub fn declares_agent(id:&str)->bool {
    id_ok(id) && manifest_of(id).is_ok_and(|m|declared_caps(&m).iter().any(|c|c=="agent.invoke"))
}

fn manifest_of(id: &str) -> Result<Manifest, String> {
    let path = dir()?.join(id).join(MANIFEST);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("读不到 {id} 的清单：{e}"))?;
    Manifest::parse(&text).map_err(|e| format!("{id} 的清单有问题：{e}"))
}

/// 声明了但还没批准的能力。列表、授权页、启用提示共用这一个算法——
/// 三处各写一遍，迟早有一处忘记更新，用户会看到自相矛盾的数字。
fn approval_need(declared: &[String], approved: &[String]) -> Vec<String> {
    declared
        .iter()
        .filter(|c| !approved.contains(c))
        .cloned()
        .collect()
}

/// 运行时启动时交给闸门的那份能力表。
pub fn granted_caps(id: &str) -> (Vec<String>, BTreeMap<String, Vec<String>>) {
    let Ok(m) = manifest_of(id) else {
        return (Vec::new(), BTreeMap::new());
    };
    let approved = load_approved().remove(id).unwrap_or_default();
    let caps = granted_from(&declared_caps(&m), &approved);
    // 只带批准过的那几条的作用域：撤销能力后旧作用域不该继续生效
    let scopes = load_scopes()
        .remove(id)
        .unwrap_or_default()
        .into_iter()
        .filter(|(cap, _)| caps.contains(cap))
        .collect();
    (caps, scopes)
}

pub fn approval_preview(id: &str) -> Result<ApprovalPreview, String> {
    let m = manifest_of(id)?;
    let declared = declared_caps(&m);
    let approvals = load_approved();
    let reviewed = approvals.contains_key(id);
    let approved = approvals.get(id).cloned().unwrap_or_default();
    let need = approval_need(&declared, &approved);
    let scopes = load_scopes().remove(id).unwrap_or_default();
    let all = m
        .capabilities
        .iter()
        .filter_map(|entry| {
            let cap = Cap::by_id(entry.id())?;
            Some(CapView {
                id: cap.id().to_string(),
                title: cap.title().to_string(),
                tier: cap.tier().id().to_string(),
                approval: cap.approval().id().to_string(),
                why: entry.why().to_string(),
                granted: approved.iter().any(|a| a == cap.id()),
                scope_kind: scope_kind_of(cap.id()).to_string(),
                scope: scopes.get(cap.id()).cloned().unwrap_or_default(),
            })
        })
        .collect();
    Ok(ApprovalPreview { reviewed, need, all })
}

/// 存一批批准。只收清单里声明过的能力——否则前端一个 bug 就能把
/// "用户批准了插件没申请的东西"写进配置，等清单升级到那条能力时它会自动生效。
pub fn approve(
    id: &str,
    caps: &[String],
    scopes: BTreeMap<String, Vec<String>>,
) -> Result<ApprovalPreview, String> {
    let m = manifest_of(id)?;
    let declared = declared_caps(&m);
    if let Some(bad) = caps.iter().find(|c| !declared.contains(c)) {
        return Err(format!("{id} 没有声明能力 {bad}，不能批准"));
    }
    // 按清单顺序落盘：界面上怎么排，json 里就怎么排，人工排查时对得上
    let chosen: Vec<String> = declared
        .iter()
        .filter(|c| caps.contains(c))
        .cloned()
        .collect();
    let mut approved = load_approved();
    approved.insert(id.to_string(), chosen);
    persist_approved(approved)?;

    /* 作用域只收"批准了的能力"的，且去掉空串和重复。
       留一个没批准的能力的作用域在这里，下次它被批准时会**静默生效**——
       用户会以为自己从没设过那个限制。 */
    let clean: BTreeMap<String, Vec<String>> = scopes
        .into_iter()
        .filter(|(cap, _)| caps.contains(cap) && declared.contains(cap))
        .map(|(cap, list)| {
            let mut v: Vec<String> = list
                .into_iter()
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect();
            v.sort();
            v.dedup();
            (cap, v)
        })
        .collect();
    let mut all = load_scopes();
    if clean.is_empty() {
        all.remove(id);
    } else {
        all.insert(id.to_string(), clean);
    }
    persist_scopes(all)?;
    approval_preview(id)
}

/// 按能力聚合调用记录。只数 call.cap 非空的行——插件自己的 ui.xxx 方法
/// 没有能力归属，混进来会让"声明了没用"判错。
fn count_caps(calls: &[crate::runtime::CallRec]) -> BTreeMap<String, (u64, u64)> {
    let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for c in calls {
        if c.cap.is_empty() {
            continue;
        }
        let e = counts.entry(c.cap.clone()).or_insert((0, 0));
        e.0 += 1;
        if c.at > e.1 {
            e.1 = c.at;
        }
    }
    counts
}

/// P5-2 的查询：最近调用、按能力聚合、声明了但一次没用过的能力。
/// 返回的 `calls` 里没有参数——记录层就没存，这里也拿不出来。
pub fn call_report(id: &str) -> Result<serde_json::Value, String> {
    let m = manifest_of(id)?;
    let declared = declared_caps(&m);
    let calls = crate::runtime::call_log(id);
    let counts = count_caps(&calls);
    let mut by_cap: Vec<serde_json::Value> = counts
        .iter()
        .map(|(cap, (n, last))| {
            serde_json::json!({ "cap": cap, "count": n, "last_at": last })
        })
        .collect();
    // 高频排前面：用户打开这一页最想先看到"谁在狂调"
    by_cap.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    let unused: Vec<String> = declared
        .iter()
        .filter(|c| !counts.contains_key(*c))
        .cloned()
        .collect();
    Ok(serde_json::json!({
        "calls": calls,
        "by_cap": by_cap,
        "unused": unused,
        "cap": crate::runtime::CALL_LOG_MAX,
    }))
}

/// 详情页要看插件自己说了什么。只回最后 N 行：日志是 256KB 轮转的，
/// 整份丢给界面既慢又没必要，用户关心的是"刚才为什么失败"。
pub fn log_tail(id: &str, max_lines: usize) -> Result<String, String> {
    let p = data_dir(id)?.join("log.txt");
    let text = std::fs::read_to_string(&p).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    Ok(lines[start..].join("\n"))
}

/// 运行时插件数量的提示阈值。数字来自 [性能基线](../docs/性能基线.md)：
/// 单 sidecar 约 42MB，6 个约 250MB；超过这条线才值得打断用户。
/// 纯界面插件没有 sidecar，不计入。
pub const SIDECAR_WARN_COUNT: usize = 6;
pub const SIDECAR_WARN_MB: u64 = 250;

/// 插件页顶部的内存提示。返回 None = 不打扰用户。
/// 两个条件取"或"：数量多（哪怕每个都很小）或总量高（哪怕数量不多）都要提示，
/// 因为用户感知到的是两者中更明显的那个。
pub fn memory_warning(count: usize, mb: u64) -> Option<String> {
    if count < SIDECAR_WARN_COUNT && mb <= SIDECAR_WARN_MB {
        return None;
    }
    Some(format!(
        "已启用 {count} 个运行时插件，约占 {mb} MB 内存。用不到的建议在插件页关掉；纯界面插件不计入。"
    ))
}

fn persist_approved(approved: BTreeMap<String, Vec<String>>) -> Result<(), String> {
    persist_state(&load_state(), &load_sources(), load_configs(), approved, load_scopes())
}

fn persist_scopes(scopes: BTreeMap<String, BTreeMap<String, Vec<String>>>) -> Result<(), String> {
    persist_state(&load_state(), &load_sources(), load_configs(), load_approved(), scopes)
}

/// 某个插件当前的配置值（已填好默认值）。
pub fn config_of(id: &str) -> serde_json::Map<String, serde_json::Value> {
    let m = load_configs().remove(id).unwrap_or(serde_json::json!({}));
    m.as_object().cloned().unwrap_or_default()
}

fn save_state(set: &HashSet<String>) -> Result<(), String> {
    save_state_with(set, &load_sources())
}

/// 一次写全 plugins.json。四个字段必须一起写：分开写就会出现
/// "启用状态更新了、授权还是旧的"这种半状态，而它只在下次重启时才暴露。
fn persist_state(
    enabled: &HashSet<String>,
    sources: &BTreeMap<String, String>,
    config: BTreeMap<String, serde_json::Value>,
    approved: BTreeMap<String, Vec<String>>,
    scopes: BTreeMap<String, BTreeMap<String, Vec<String>>>,
) -> Result<(), String> {
    let p = state_path().ok_or("取不到配置目录")?;
    let mut ids: Vec<String> = enabled.iter().cloned().collect();
    ids.sort();
    let text = serde_json::to_string_pretty(&State {
        enabled: ids,
        sources: sources.clone(),
        config,
        approved,
        scopes,
    })
    .map_err(|e| format!("序列化失败: {e}"))?;
    std::fs::write(p, text).map_err(|e| format!("写入 plugins.json 失败: {e}"))?;
    invalidate_tools();
    Ok(())
}

fn save_state_with(set: &HashSet<String>, sources: &BTreeMap<String, String>) -> Result<(), String> {
    // 配置和授权原样带回去：改启用状态不能顺手把用户填的参数、点过的批准抹掉
    persist_state(set, sources, load_configs(), load_approved(), load_scopes())
}

/* ================= 清单 ================= */

/// 能力的申请。
///
/// 两种写法都收，因为人的耐心不一样：
///   "capabilities": ["device.read"]
///   "capabilities": [{"id": "device.read", "why": "要读当前界面"}]
/// 详细写法里的 `why` 是将来授权页直接展示给用户的，先让它能写下来。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum CapEntry {
    Plain(String),
    Detailed {
        id: String,
        /// 申请理由。授权页展示，让用户看到"这个插件要它干什么"。
        #[serde(default)]
        why: String,
    },
}

impl CapEntry {
    fn id(&self) -> &str {
        match self {
            CapEntry::Plain(s) => s.as_str(),
            CapEntry::Detailed { id, .. } => id.as_str(),
        }
    }

    /// 作者写的申请理由。授权页把它放在标题下面——标题说"能做什么"，
    /// 理由说"这个插件要它干什么"，两句都在用户才好判断。
    fn why(&self) -> &str {
        match self {
            CapEntry::Plain(_) => "",
            CapEntry::Detailed { why, .. } => why.as_str(),
        }
    }
}

/// 插件声明的工具。
///
/// 工具是"让 agent 能用上插件"的入口，和 UI 是两条独立的腿：
/// 一个插件可以只有工具没有界面（纯数据源），也可以只有界面没有工具。
///
/// 能力不在工具上单独声明，沿用插件级的 `capabilities`——
/// 工具只是调用的形状，权限由插件整体决定。多一层会让"这个工具到底要什么权限"
/// 变得说不清，而授权页要的恰恰是一句能说清的话。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDecl {
    #[serde(default)]
    pub execution:Execution,
    pub name: String,
    pub description: String,
    /// 给模型看的 JSON Schema。不写就当成"没有参数"。
    #[serde(default)]
    pub parameters: Option<serde_json::Value>,
}

#[derive(Debug,Clone,Default,Deserialize,PartialEq,Eq)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    #[serde(default)]
    pub continuation:Option<TextField>,
    #[serde(default)]
    pub output:OutputKind,
    #[serde(default)]
    pub duration:ToolDuration,
}
#[derive(Debug,Clone,Default,Deserialize,PartialEq,Eq,Copy)]
#[serde(rename_all="snake_case")]
pub enum OutputKind {#[default] Standard, Document, Log}
#[derive(Debug,Clone,Default,Deserialize,PartialEq,Eq,Copy)]
#[serde(rename_all="snake_case")]
pub enum ToolDuration {#[default] Normal, Long}
#[derive(Debug,Clone,Deserialize,PartialEq,Eq)]
#[serde(deny_unknown_fields)]
pub struct TextField {
    #[serde(default="default_text_limit")]
    pub max_bytes:usize,
    pub field:String,
    pub identity:Vec<String>,
}
fn default_text_limit()->usize {96*1024}
impl Execution {
    pub fn text(field:&str,keys:&[&str])->Self {
        Self{continuation:Some(TextField{max_bytes:default_text_limit(),field:field.into(),identity:keys.iter().map(|s|s.to_string()).collect()}),..Default::default()}
    }
}
/// 运行时声明（清单 v2）。
///
/// 有没有这一段，就是 v1 和 v2 的分界——不需要作者另外声明版本：
/// 有 runtime 的插件拿到一个独立进程，没有的按老路径走（只有界面和工具声明）。
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDecl {
    /// 相对插件目录的入口，例如 `runtime/index.js`
    #[serde(default)]
    pub entry: String,
    /// 目前只认 node。留着这个字段是为了将来不被迫改清单结构
    #[serde(default = "default_lang")]
    pub language: String,
    /// 依赖包名。这一版只记录，不安装——安装是运行时要做的事
    #[serde(default)]
    pub deps: Vec<String>,
}

fn default_lang() -> String {
    "node".into()
}

/// 一块面。entry 是这块面自己的页面，不写 panel 就退回顶层的 `entry`。
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SurfaceDecl {
    #[serde(default)]
    pub entry: String,
    /// dock 专用：贴舞台哪一侧。left / right / bottom
    #[serde(default)]
    pub anchor: String,
    /// dock 专用：宽度（CSS px）
    #[serde(default)]
    pub width: u32,
    /// settings 专用：设置页左侧导航栏显示的标题（缺省用插件名）
    #[serde(default)]
    pub title: String,
    /// overlay / dock 专用：启用插件时是否自动挂载上屏（缺省为 true）
    #[serde(default)]
    pub auto_mount: Option<bool>,
    /// overlay 专用：挂载范围。"screen"（默认，设备画面内）/ "stage"（整个中间舞台空白区，含屏幕外）
    #[serde(default)]
    pub scope: String,
    /// overlay 专用：是否由宿主包一层紧凑可拖动浮窗壳（卡片外区域 100% 透传点击）
    #[serde(default)]
    pub draggable: bool,
    /// overlay 可选的局部交互区。宿主只把区内开始的手势发给对应的面。
    #[serde(default)]
    pub interactive: bool,
}

/// 四块面：模态面板 / 画面悬浮层 / 停靠栏 / 设置页独立栏目。
/// `deny_unknown_fields` 让「写了个 banner」在解析期就炸，
/// 而不是静默忽略——作者以为自己加了一块面，实际什么都没发生，这种最难查。
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SurfacesDecl {
    #[serde(default)]
    pub panel: Option<SurfaceDecl>,
    #[serde(default)]
    pub overlay: Option<SurfaceDecl>,
    #[serde(default)]
    pub dock: Option<SurfaceDecl>,
    #[serde(default)]
    pub settings: Option<SurfaceDecl>,
}

/// 插件向宿主白名单插槽声明的快捷按钮。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ButtonDecl {
    pub id: String,
    /// 宿主插槽：`stage.head` | `stage.devbar` | `stage.bar`
    pub slot: String,
    /// 按钮短文字（可选，≤16 字）
    #[serde(default)]
    pub label: String,
    /// 宿主内置图标名：`gauge` | `activity` | `bolt` | `layers` | `terminal` | `sliders` | `sparkles` | `plug`
    #[serde(default)]
    pub icon: String,
    /// 悬停提示
    #[serde(default)]
    pub title: String,
    /// 点击动作：`toggle:overlay` | `toggle:dock` | `open:panel` | `open:settings` | `rpc:<method>`
    pub action: String,
    /// 仅开发者模式显示（`stage.devbar` 槽位天然仅开发者模式可见）
    #[serde(default)]
    pub dev_only: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ContextMenuItem {
    pub label: String,
    pub action: String,
}

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct ContributesDecl {
    #[serde(default)]
    pub buttons: Vec<ButtonDecl>,
    #[serde(default)]
    pub context_menu: Vec<ContextMenuItem>,
}

/// `deny_unknown_fields` 是刻意的：清单是手写的，最容易犯的错不是"值写错"，
/// 而是"字段名拼错"（`capabilitie`、`entries`）。少了这条，拼错的字段会被静默忽略，
/// 插件看起来装上了、却一条能力都没申请，排查起来极其费劲。
///
/// v1 已经删除（见 changelog）：清单只有一种形状，`manifest_version` 必须写 2。
/// 插件的 Agent 能力分组。工具定义仍使用已有 tools，不能由插件声明宿主权限。
#[derive(Debug,Deserialize,Clone)]
#[serde(deny_unknown_fields)]
pub struct AgentDecl{
 pub description:String,
 #[serde(default)] pub skills:Vec<String>,
 #[serde(default)] pub context:bool,
}

/// 留着 v1 的代价是每条规则都要写两遍、每个字段都要想"老插件不写怎么办"，
/// 而实际收益是零——本机唯一的 v1 插件是坏的示例。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_mv")]
    pub manifest_version: u32,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<CapEntry>,
    #[serde(default)]
    pub tools: Vec<ToolDecl>,
    #[serde(default)]
    pub agent: Option<AgentDecl>,

    /// 独立运行时。不写 = 纯界面插件
    #[serde(default)]
    pub runtime: Option<RuntimeDecl>,
    /// 插件能出现的面。不写 = 只有现有那个模态窗
    #[serde(default)]
    pub surfaces: Option<SurfacesDecl>,
    /// 插件向宿主界面声明式注册的扩展入口（如舞台/顶栏按钮）
    #[serde(default)]
    pub contributes: Option<ContributesDecl>,
    /// 这个插件向外提供的服务名
    #[serde(default)]
    pub provides: Vec<String>,
    /// 这个插件依赖的服务名
    #[serde(default)]
    pub inject: Vec<String>,
    /// 配置声明的形状。这一版只校验"是个对象"，具体校验在运行时接入时做
    #[serde(default)]
    pub config: Option<serde_json::Value>,
}

fn default_mv() -> u32 {
    2
}

impl Manifest {
    pub(crate) fn parse(text: &str) -> Result<Manifest, String> {
        serde_json::from_str(text).map_err(|e| {
            // serde_json 的行列号已经很好用，别自己再拼一遍
            let mut m = e.to_string();
            if let Some(i) = m.find(" at line") {
                m.truncate(i);
            }
            format!("清单解析失败（第 {} 行第 {} 列）：{m}", e.line(), e.column())
        })
    }
}

/// id 规则：小写字母、数字、`-` `_` `.`，2–64 位，不能以分隔符开头结尾。
/// 它同时是目录名，所以要挡住 `..`、空格、Windows 保留字符。
/// 本机脚手架、内置副本和通过目录安装的插件可以单独开调试。拒绝远程来源和链接目录。
pub fn local_agent(id: &str) -> bool {
    if !id_ok(id) || !enabled_ids().contains(id) { return false; }
    let Ok(root) = dir().and_then(|p|p.canonicalize().map_err(|e|e.to_string())) else { return false; };
    let path = root.join(id);
    if !path.canonicalize().is_ok_and(|p|p==path) || !path.join(MANIFEST).is_file() { return false; }
    if let Some(src) = load_sources().get(id) {
        if !Path::new(src).is_absolute() || !Path::new(src).is_dir() { return false; }
    }
    granted_caps(id).0.iter().any(|cap|cap=="agent.invoke")
}

fn id_ok(id: &str) -> bool {
    let n = id.len();
    if !(2..=64).contains(&n) {
        return false;
    }
    let ok_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' || c == '.';
    if !id.chars().all(ok_char) {
        return false;
    }
    let first = id.chars().next().unwrap();
    let last = id.chars().last().unwrap();
    !matches!(first, '.' | '-' | '_') && !matches!(last, '.' | '-' | '_')
        && !id.contains("..")
}

/// 版本号只做形状检查（`1` / `1.2` / `1.2.3` 都收），不引 semver 依赖——
/// 这里的目的不是比对大小，是挡住"写了个人话"导致后面没法排序展示。
fn version_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 24
        && v.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !v.starts_with('.')
        && !v.ends_with('.')
        && !v.contains("..")
}

/// 入口必须是插件目录内的相对 html。挡绝对路径和 `..` 穿越——
/// 现在不读它，但将来读的时候不该再由另一处代码来补这个洞。
fn entry_ok(e: &str) -> bool {
    let e = e.trim();
    if e.is_empty() {
        return true; // 没有 UI 的插件
    }
    let lower = e.to_ascii_lowercase();
    if !lower.ends_with(".html") && !lower.ends_with(".htm") {
        return false;
    }
    if e.starts_with('/') || e.starts_with('\\') || e.contains(':') {
        return false;
    }
    // 逐段检查，`a/../b` 这种也算穿越
    !e.split(['/', '\\']).any(|seg| seg == "..")
}

/// 工具名规则：小写下划线/数字，3–40 位。
/// 比插件 id 更严是因为它会直接出现在模型的工具表里，带点和横杠看着像命令，容易被拼错。
fn tool_name_ok(n: &str) -> bool {
    let len = n.len();
    (3..=40).contains(&len)
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !n.starts_with('_')
        && !n.ends_with('_')
        && !n.contains("__")
}

/// 参数 schema 的最小检查：必须是对象且 `type: "object"`。
/// 不引 jsonschema 依赖——现在只需要挡住"写了个字符串"和"忘了 type"，
/// 真正的严格校验等模型第一次被坏 schema 弄崩再说。
fn params_ok(p: &serde_json::Value) -> Result<(), String> {
    let obj = p.as_object().ok_or("parameters 必须是 JSON 对象")?;
    match obj.get("type").and_then(|t| t.as_str()) {
        Some("object") => Ok(()),
        Some(other) => Err(format!("parameters.type 必须是 object，现在是 {other}")),
        None => Err("parameters 缺 type: \"object\"".into()),
    }
}

pub(crate) fn validate(m: &Manifest, dir_name: &str, base: Option<&Path>) -> Vec<String> {
    let mut errs = Vec::new();

    if m.id != dir_name {
        errs.push(format!(
            "目录名是「{dir_name}」，但清单里的 id 是「{}」——两者必须一致，否则启用状态会记错",
            m.id
        ));
    }
    if !id_ok(&m.id) {
        errs.push(format!("id「{}」不合法：只能用小写字母、数字和 - _ .，2–64 位，且不能以分隔符开头结尾", m.id));
    }
    if m.name.trim().is_empty() {
        errs.push("name 不能为空".into());
    } else if m.name.chars().count() > 40 {
        errs.push(format!("name 太长了（{} 字），界面上放不下，最多 40 字", m.name.chars().count()));
    }
    if !version_ok(&m.version) {
        errs.push(format!("version「{}」不合法：只允许数字和点，例如 0.1.0", m.version));
    }
    /* 只认 2。v1 已经删除：它的清单靠顶层 `entry` + 隐式约定，和现在的
       surfaces / runtime 是两套形状，留着就要在每条规则里写"老插件不写怎么办"。
       写 1 的插件要的是**迁移指引**，不是"格式不认识"——所以文案直接给做法。
       写 3 及以上是插件比宿主新，处理方向相反：升级 Qgenie，不是改插件。 */
    if m.manifest_version == 0 {
        errs.push("manifest_version 必须写 2".into());
    } else if m.manifest_version == 1 {
        errs.push(
            "清单 v1 已不再支持：把顶层 entry 改写成 surfaces.panel.entry，并补上 manifest_version: 2"
                .into(),
        );
    } else if m.manifest_version > 2 {
        errs.push(format!(
            "这个插件要求清单 v{}，当前 Qgenie 最高支持 v2——请升级 Qgenie，而不是改插件",
            m.manifest_version
        ));
    }

    let mut seen = HashSet::new();
    let mut unknown: Vec<String> = Vec::new();
    for c in &m.capabilities {
        let id = c.id();
        if !seen.insert(id) {
            errs.push(format!("能力「{id}」申请了两次"));
            continue;
        }
        /* 关键的一条：只认 tool.rs 里登记过的能力。
           `dbg_eval`（eval 宿主 JS）、`agent.approve`（自己批准自己）这些
           根本不在这张表里，所以它们连"申请"都申请不出来——不用再额外维护
           一份黑名单，黑名单和真相源迟早会不一致。 */
        if Cap::by_id(&id).is_none() {
            unknown.push(id.to_string());
        }
    }
    // 可用列表只在最后拼一次：写错三条能力时不必把同一张表重复三遍
    if !unknown.is_empty() {
        errs.push(format!(
            "能力「{}」不存在。可用的有：{}",
            unknown.join("」「"),
            Cap::ALL.iter().map(|c| c.id()).collect::<Vec<_>>().join(" / ")
        ));
    }

    /* ---- 工具 ---- */
    let mut tool_seen = HashSet::new();
    /* 这里原来有一条硬错误："声明了工具却没有申请任何能力"。
       在 store 出现之后它就不成立了——一个只读写自己数据的任务清单
       完全合法地可以是零能力。逼它申请一条 device.read 只会让用户
       在一个根本碰不到设备的面板上看到"这个插件能读你的设备"，那才是误导。
       所以改成：不加错误。真正的空转问题（工具能注册但宿主没运行它）
       由运行时的调用失败暴露，那比在清单阶段瞎猜准确。 */
    if let Some(agent)=&m.agent {
        if agent.description.trim().is_empty() || agent.description.chars().count()>120 || agent.description.chars().any(char::is_control){errs.push("agent.description 需要 1–120 字的单行摘要".into());}
        if agent.skills.len()>4{errs.push("每个插件最多声明 4 份技能说明".into());}
        for file in &agent.skills{
            check_page(&mut errs,base,"技能说明",file,&[".md"]);
            if let Some(root)=base{if skill_file(root,file).is_none(){errs.push("技能文件须为插件目录内不超过 32 KiB 的 UTF-8 Markdown".into());}}
        }
    }
    for t in &m.tools {
        if !tool_name_ok(&t.name) {
            errs.push(format!(
                "工具名「{}」不合法：只能用小写字母、数字和下划线，3–40 位，不能以 _ 开头结尾或出现连续 __",
                t.name
            ));
        }
        if !tool_seen.insert(&t.name) {
            errs.push(format!("工具「{}」声明了两次", t.name));
        }
        /* 和内置工具重名是最容易犯也最致命的错：模型调 foo，宿主不知道该给谁。
           内置表是 tool.rs 里的静态表，这里直接查它。 */
        if crate::providers::reserved(&t.name) || t.name == "screenshot" || crate::tool::TOOLS.iter().any(|b| b.name == t.name) {
            errs.push(format!(
                "工具名「{}」和内置工具重名，换一个（建议加插件前缀，例如 myplugin_{}）",
                t.name, t.name
            ));
        }
        if t.description.trim().is_empty() {
            errs.push(format!("工具「{}」缺 description——模型靠它判断什么时候用", t.name));
        } else if t.description.chars().count() > 200 {
            errs.push(format!("工具「{}」的 description 太长了（{} 字），模型看的是摘要，最多 200 字", t.name, t.description.chars().count()));
        }
        if t.execution.duration==ToolDuration::Long && m.runtime.is_none(){errs.push("长任务需要插件运行时".into());}
        if let Some(c)=&t.execution.continuation {
            let valid=t.parameters.as_ref().is_some_and(|p|{
                let string=|k:&str| !k.is_empty() && p["properties"][k]["type"]=="string"
                    && p["required"].as_array().is_some_and(|a|a.iter().any(|v|v==k));
                (1..=256*1024).contains(&c.max_bytes) && string(&c.field) && (1..=4).contains(&c.identity.len()) &&
                    c.identity.iter().all(|k|k!=&c.field && string(k))
            });
            if !valid || m.runtime.is_none(){errs.push(format!("工具「{}」续写仅支持运行时工具，正文及目标必须为不同的必填字符串",t.name));}
        }
        if let Some(p) = &t.parameters {
            if let Err(e) = params_ok(p) {
                errs.push(format!("工具「{}」的 {e}", t.name));
            }
        }
    }

    /* ---- 清单 v2：运行时 ---- */
    if let Some(rt) = &m.runtime {
        if rt.entry.trim().is_empty() {
            errs.push("写了 runtime 但没给 entry——运行时总得有个入口文件".into());
        } else {
            check_page(&mut errs, base, "runtime.entry", &rt.entry, &[".js", ".mjs", ".cjs"]);
        }
        if rt.language != "node" {
            errs.push(format!(
                "runtime.language「{}」不支持，这一版只有 node",
                rt.language
            ));
        }
        if rt.deps.len() > 40 {
            errs.push(format!("runtime.deps 有 {} 个，太多了，最多 40", rt.deps.len()));
        }
    }

    /* ---- 面 ---- */
    if let Some(s) = &m.surfaces {
        if s.panel.is_some() && s.overlay.is_some() && s.dock.is_some() {
            // 三块全要并不算错，但没有哪个插件真的需要，多半是复制粘贴留下的
            errs.push("panel / overlay / dock 三块面全声明了，检查一下是不是多写了".into());
        }
        // 每块面都必须是独立入口。v1 那个"panel 退回顶层 entry"的写法已经删掉：
        // 它让"这个插件的界面到底在哪"有两个答案，卸载/重载时尤其难查。
        if let Some(p) = &s.panel {
            if p.entry.trim().is_empty() {
                errs.push("声明了 panel 面，但没给 entry".into());
            } else {
                check_page(&mut errs, base, "surfaces.panel.entry", &p.entry, &[".html", ".htm"]);
            }
            if !p.scope.trim().is_empty() || p.draggable || p.interactive {
                errs.push("panel 面不接受 scope / draggable / interactive（仅 overlay 面支持）".into());
            }
        }
        if let Some(o) = &s.overlay {
            if o.entry.trim().is_empty() {
                errs.push("声明了 overlay 面，但没给 entry".into());
            } else {
                check_page(&mut errs, base, "surfaces.overlay.entry", &o.entry, &[".html", ".htm"]);
            }
            if !o.anchor.trim().is_empty() || o.width > 0 {
                // anchor/width 是 dock 的概念，写在 overlay 上说明作者搞混了
                errs.push("overlay 面不接受 anchor / width——请用 scope（screen/stage）与 draggable".into());
            }
            if o.draggable && o.interactive {
                errs.push("overlay 的 draggable 与 interactive 只能选择一种交互方式".into());
            }
            if !o.scope.trim().is_empty() && !["screen", "stage"].contains(&o.scope.trim()) {
                errs.push(format!(
                    "surfaces.overlay.scope「{}」不合法，只能是 screen / stage",
                    o.scope
                ));
            }
        }
        if let Some(d) = &s.dock {
            if d.entry.trim().is_empty() {
                errs.push("声明了 dock 面，但没给 entry".into());
            } else {
                check_page(&mut errs, base, "surfaces.dock.entry", &d.entry, &[".html", ".htm"]);
            }
            if !d.anchor.trim().is_empty() && !["left", "right", "bottom"].contains(&d.anchor.trim()) {
                errs.push(format!(
                    "dock.anchor「{}」不合法，只能是 left / right / bottom",
                    d.anchor
                ));
            }
            if d.width > 0 && !(120..=320).contains(&d.width) {
                errs.push(format!(
                    "dock.width {} 超出范围，只能是 120–320（太窄放不下内容，太宽会挤掉舞台）",
                    d.width
                ));
            }
            if !d.scope.trim().is_empty() || d.draggable || d.interactive {
                errs.push("dock 面不接受 scope / draggable / interactive（仅 overlay 面支持）".into());
            }
        }
        if let Some(st) = &s.settings {
            if st.entry.trim().is_empty() {
                errs.push("声明了 settings 面，但没给 entry".into());
            } else {
                check_page(&mut errs, base, "surfaces.settings.entry", &st.entry, &[".html", ".htm"]);
            }
            if !st.anchor.trim().is_empty() || st.width > 0 {
                errs.push("settings 面不接受 anchor / width".into());
            }
            if !st.scope.trim().is_empty() || st.draggable || st.interactive {
                errs.push("settings 面不接受 scope / draggable / interactive（仅 overlay 面支持）".into());
            }
            if st.title.chars().count() > 24 {
                errs.push("surfaces.settings.title 最多 24 字".into());
            }
        }
    }

    /* ---- 声明式宿主按钮和叠层右键菜单 ---- */
    if let Some(c) = &m.contributes {
        if c.buttons.len() > 6 {
            errs.push(format!(
                "contributes.buttons 最多声明 6 个按钮（当前 {} 个）",
                c.buttons.len()
            ));
        }
        let mut btn_ids = HashSet::new();
        let overlay = m.surfaces.as_ref().and_then(|s| s.overlay.as_ref());
        if !c.context_menu.is_empty() && !overlay.is_some_and(|o| o.interactive || o.draggable) {
            errs.push("contributes.context_menu 需要 interactive 或 draggable 叠层".into());
        }
        if c.context_menu.len() > 8 {
            errs.push("contributes.context_menu 最多声明 8 项".into());
        }
        for item in &c.context_menu {
            if item.label.trim().is_empty() || item.label.chars().count() > 16
                || item.label.chars().any(char::is_control)
            {
                errs.push("右键菜单的 label 需要 1–16 字的单行文字".into());
            }
        }
        let has_dock = m.surfaces.as_ref().and_then(|s| s.dock.as_ref()).is_some();
        let has_panel = m.surfaces.as_ref().and_then(|s| s.panel.as_ref()).is_some();
        let has_settings = m.surfaces.as_ref().and_then(|s| s.settings.as_ref()).is_some();
        for b in &c.buttons {
            let bid = b.id.trim();
            if bid.is_empty()
                || bid.len() > 32
                || !bid
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            {
                errs.push(format!("按钮 id「{}」不合法（仅字母数字 _ -，1–32 位）", b.id));
            } else if !btn_ids.insert(bid.to_string()) {
                errs.push(format!("按钮 id「{bid}」重复声明"));
            }
            if !["stage.head", "stage.devbar", "stage.bar"].contains(&b.slot.trim()) {
                errs.push(format!(
                    "按钮「{bid}」的 slot「{}」不支持，可用 stage.head / stage.devbar / stage.bar",
                    b.slot
                ));
            }
            if b.label.chars().count() > 16 {
                errs.push(format!("按钮「{bid}」的 label 最多 16 字"));
            }
        }
        let buttons = c.buttons.iter().map(|b| (format!("按钮「{}」", b.id), &b.action));
        let menu = c.context_menu.iter().map(|i| (format!("菜单项「{}」", i.label), &i.action));
        for (source, action) in buttons.chain(menu) {
            let act = action.trim();
            let (present, required) = match act {
                "toggle:overlay" => (overlay.is_some(), "surfaces.overlay"),
                "toggle:dock" => (has_dock, "surfaces.dock"),
                "open:panel" => (has_panel, "surfaces.panel"),
                "open:settings" => (has_settings, "surfaces.settings"),
                other if other.starts_with("rpc:") && !other[4..].trim().is_empty() => {
                    (m.runtime.is_some(), "runtime")
                }
                _ => {
                    errs.push(format!(
                        "{source} 的 action「{act}」不支持，可用 toggle:overlay / toggle:dock / open:panel / open:settings / rpc:<方法>"
                    ));
                    continue;
                }
            };
            if !present {
                errs.push(format!("{source} 指向 {act}，但未声明 {required}"));
            }
        }
    }

    /* ---- 清单 v2：服务名 ---- */
    for (label, list) in [("provides", &m.provides), ("inject", &m.inject)] {
        let mut seen = HashSet::new();
        for name in list {
            if !service_name_ok(name) {
                errs.push(format!(
                    "{label} 里的「{name}」不合法：小写字母开头，只能含小写字母、数字和 . _ -，2–40 位"
                ));
            }
            if !seen.insert(name) {
                errs.push(format!("{label} 里的「{name}」写了两遍"));
            }
        }
    }
    for name in &m.provides {
        if BUILTIN_SERVICES.contains(&name.as_str()) {
            errs.push(format!(
                "服务名「{name}」是宿主保留的，换个带前缀的名字（例如 my{name}）"
            ));
        }
    }
    for name in &m.inject {
        // inject 一个自己又 provides 的名字，说明作者没想清依赖方向
        if m.provides.contains(name) {
            errs.push(format!("「{name}」既 provides 又 inject，依赖成环了"));
        }
    }

    /* ---- 清单 v2：配置 ---- */
    if let Some(cfg) = &m.config {
        match cfg.as_object() {
            None => errs.push("config 必须是一个对象（字段名 → 声明）".into()),
            Some(o) => {
                for (name, spec) in o.iter() {
                    if !id_ok(name) && !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        errs.push(format!("配置项名「{name}」不合法：只能用字母、数字和下划线"));
                        continue;
                    }
                    if let Err(e) = schema_spec_ok(spec) {
                        errs.push(format!("配置项「{name}」的声明有问题：{e}"));
                    }
                }
            }
        }
    }

    errs
}

/// 宿主自己占用的服务名。插件 `provides` 这些名字会直接报错——
/// 否则一个插件就能顶替 `device`，别的插件以为在跟宿主说话，实际在被劫持。
pub const BUILTIN_SERVICES: [&str; 6] = ["tools", "device", "agent", "store", "surface", "config"];

/* ================= 配置 ================= */

/// 配置声明的形状。刻意做得很小：四种类型 + 几个约束。
///
/// 不自造 JSON Schema 子集，是因为那玩意儿一旦开了口子就会一直长，
/// 最后插件作者要学一门没人教过的方言。这四种够覆盖"一个插件要几个参数"的全部场景。
fn schema_spec_ok(spec: &serde_json::Value) -> Result<(), String> {
    let o = spec
        .as_object()
        .ok_or("字段声明必须是一个对象，例如 {'type':'number'}")?;
    let ty = o.get("type").and_then(|v| v.as_str()).ok_or("缺 type")?;
    let default = o.get("default");
    match ty {
        "number" => {
            if let Some(d) = default {
                if !d.is_number() {
                    return Err(format!("type 是 number，但 default 是 {d}"));
                }
            }
            for k in ["min", "max"] {
                if let Some(v) = o.get(k) {
                    if !v.is_number() {
                        return Err(format!("{k} 必须是数字"));
                    }
                }
            }
        }
        "string" => {
            if let Some(d) = default {
                if !d.is_string() {
                    return Err(format!("type 是 string，但 default 是 {d}"));
                }
            }
        }
        "boolean" => {
            if let Some(d) = default {
                if !d.is_boolean() {
                    return Err(format!("type 是 boolean，但 default 是 {d}"));
                }
            }
        }
        "enum" => {
            let vals = o.get("values").and_then(|v| v.as_array()).ok_or("enum 必须有 values 数组")?;
            if vals.is_empty() {
                return Err("values 不能是空的".into());
            }
            if let Some(d) = default {
                if !vals.contains(d) {
                    return Err(format!("default「{d}」不在 values 里"));
                }
            }
        }
        other => return Err(format!("type「{other}」不认识，只支持 number / string / boolean / enum")),
    }
    Ok(())
}

/// 清单里声明的配置表。空表示这个插件没有可配的东西。
pub fn schema_of(m: &Manifest) -> serde_json::Map<String, serde_json::Value> {
    m.config
        .as_ref()
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default()
}

/// 单个字段的校验。抽成纯函数是为了能直接测——配置错误的表现是
/// "插件带着坏配置跑起来"，那种 bug 只有把判定钉死才防得住。
fn field_error(name: &str, spec: &serde_json::Value, v: &serde_json::Value) -> Option<String> {
    let ty = spec.get("type").and_then(|x| x.as_str()).unwrap_or("");
    let ok = match ty {
        "number" => v.is_number(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "enum" => spec
            .get("values")
            .and_then(|x| x.as_array())
            .map(|arr| arr.contains(v))
            .unwrap_or(false),
        _ => true,
    };
    if !ok {
        return Some(format!("配置 {name} 的类型不对：需要 {ty}，现在是 {v}"));
    }
    if ty == "number" {
        let n = v.as_f64().unwrap_or(0.0);
        if let Some(lo) = spec.get("min").and_then(|x| x.as_f64()) {
            if n < lo {
                return Some(format!("配置 {name} 太小（{n}），最小 {lo}"));
            }
        }
        if let Some(hi) = spec.get("max").and_then(|x| x.as_f64()) {
            if n > hi {
                return Some(format!("配置 {name} 太大（{n}），最大 {hi}"));
            }
        }
    }
    if ty == "string" {
        if let Some(cap) = spec.get("max_len").and_then(|x| x.as_u64()) {
            let len = v.as_str().map(|x| x.chars().count()).unwrap_or(0) as u64;
            if len > cap {
                return Some(format!("配置 {name} 太长（{len} 字），最多 {cap}"));
            }
        }
    }
    None
}

/// 用户填的值是否合规。返回的错误要带字段名——"配置错了"这种话对作者毫无用处。
pub fn config_errors(id: &str, m: &Manifest) -> Vec<String> {
    let schema = schema_of(m);
    if schema.is_empty() {
        return Vec::new();
    }
    let values = config_of(id);
    let mut errs = Vec::new();
    for (name, spec) in schema.iter() {
        let Some(v) = values.get(name) else {
            continue; // 没填就是默认值，不算错
        };
        if let Some(e) = field_error(name, spec, v) {
            errs.push(e);
        }
    }
    errs
}

/// 写配置。只接受声明过的字段，值必须合规——写进来的东西马上会变成插件的行为。
pub fn set_config(id: &str, values: &serde_json::Value) -> Result<(), String> {
    let (_, all) = scan();
    if !all.iter().any(|p| p.id == id) {
        return Err(format!("没有这个插件：{id}"));
    }
    /* 注意这里**不**看 p.error。之前看了，结果是个死锁：
       配置本身写错了会让 p.error 有值，而"改成正确的"这条路又被同一句挡住，
       用户只能去手改 plugins.json。清单坏了才该拦，配置坏了恰恰是来修的。 */
    let obj = values.as_object().ok_or("配置必须是一个对象")?;
    let schema = schema_of_from_disk(id)?;
    for (k, v) in obj.iter() {
        let Some(spec) = schema.get(k) else {
            return Err(format!("配置里没有 {k} 这一项（清单里没声明）"));
        };
        // 复用同一个校验函数：再抄一遍范围判断，就是两份真相源
        if let Some(e) = field_error(k, spec, v) {
            return Err(e);
        }
    }
    /* 合并而不是整份替换：调用方只改一项时，别把它没提的项打回默认值。
       整份替换看着更"干净"，但一次只改一个字段的调用方（脚本、示例）会莫名其妙
       把别的设置清掉，而那种丢法当场看不出来。 */
    let mut merged = load_configs()
        .remove(id)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for (k, v) in obj.iter() {
        merged.insert(k.clone(), v.clone());
    }
    let mut cfg = load_configs();
    cfg.insert(id.to_string(), serde_json::Value::Object(merged));
    let set = load_state();
    let mut ids: Vec<String> = set.iter().cloned().collect();
    ids.sort();
    let text = serde_json::to_string_pretty(&State {
        enabled: ids,
        sources: load_sources(),
        config: cfg,
        approved: load_approved(),
        scopes: load_scopes(),
    })
    .map_err(|e| format!("序列化失败: {e}"))?;
    let path = state_path().ok_or("取不到配置目录")?;
    std::fs::write(path, text).map_err(|e| format!("写入 plugins.json 失败: {e}"))?;
    Ok(())
}

/// 真正交给插件的那份配置：声明过的每一项都有值（存过就用存的，没存就用默认）。
///
/// 不能让插件自己去合并默认值——那样"默认值是什么"会有两份实现，
/// 而插件那份一旦和清单不一致，排查时看到的两个数字都"看起来是对的"。
pub fn config_effective(id: &str) -> serde_json::Map<String, serde_json::Value> {
    let Ok(path) = dir().map(|d| d.join(id).join(MANIFEST)) else {
        return serde_json::Map::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return serde_json::Map::new();
    };
    let Ok(m) = Manifest::parse(&text) else {
        return serde_json::Map::new();
    };
    let stored = config_of(id);
    let mut out = serde_json::Map::new();
    for (name, spec) in schema_of(&m).iter() {
        let v = stored
            .get(name)
            .cloned()
            .or_else(|| spec.get("default").cloned());
        if let Some(v) = v {
            out.insert(name.clone(), v);
        }
    }
    out
}

/// 给界面用。从磁盘重读清单，避免调用方持有一份过期的 schema。
pub fn config_view_by_id(id: &str) -> Result<serde_json::Value, String> {
    let path = dir()?.join(id).join(MANIFEST);
    let text = std::fs::read_to_string(path).map_err(|e| format!("读不到清单：{e}"))?;
    let m = Manifest::parse(&text)?;
    Ok(config_view(id, &m))
}

/// 给界面用：每个字段带上当前值（没填就用默认值）。
/// 界面不该自己算默认值——算错了会和宿主看到的不是同一个配置。
pub fn config_view(id: &str, m: &Manifest) -> serde_json::Value {
    let schema = schema_of(m);
    let cur = config_of(id);
    let mut fields = Vec::new();
    for (name, spec) in schema.iter() {
        let val = cur
            .get(name)
            .cloned()
            .or_else(|| spec.get("default").cloned())
            .unwrap_or(serde_json::Value::Null);
        fields.push(serde_json::json!({
            "name": name,
            "spec": spec,
            "value": val,
        }));
    }
    serde_json::json!({ "fields": fields })
}

/// 从磁盘上重新读一次清单拿 schema——`set_config` 不该依赖调用方传进来的那份，
/// 因为用户可能刚在磁盘上改了声明。
fn schema_of_from_disk(id: &str) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let path = dir()?.join(id).join(MANIFEST);
    let text = std::fs::read_to_string(path).map_err(|e| format!("读不到清单：{e}"))?;
    let m = Manifest::parse(&text)?;
    Ok(schema_of(&m))
}

/// 服务名规则。比 id 宽一点（允许点），因为 `device.read` 这种写法读起来更像能力。
fn service_name_ok(s: &str) -> bool {
    let n = s.len();
    if !(2..=40).contains(&n) {
        return false;
    }
    let first = s.chars().next().unwrap();
    if !first.is_ascii_lowercase() {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' || c == '-')
        && !s.ends_with('.')
        && !s.contains("..")
}

/// 面/运行时的入口检查：扩展名要白名单内的，路径不能穿越，声明了就得真存在。
pub(crate) fn skill_file(root:&Path,file:&str)->Option<String>{
    let path=root.join(file).canonicalize().ok()?;
    if !path.starts_with(root.canonicalize().ok()?)||!path.is_file()||path.metadata().ok()?.len()>32768{return None}
    std::fs::read_to_string(path).ok()
}
pub(crate) fn groups()->Vec<Manifest>{
    let Ok(root)=dir() else{return vec![]};
    let mut ids=enabled_ids().into_iter().filter(|s|id_ok(s)).collect::<Vec<_>>();ids.sort();
    ids.into_iter().filter_map(|id|{
        let m=manifest_of(&id).ok()?;
        (m.agent.is_some()&&validate(&m,&id,Some(&root.join(&id))).is_empty()).then_some(m)
    }).collect()
}

fn check_page(errs: &mut Vec<String>, base: Option<&Path>, label: &str, entry: &str, exts: &[&str]) {
    let e = entry.trim().replace('\\', "/");
    let lower = e.to_ascii_lowercase();
    if !exts.iter().any(|x| lower.ends_with(x)) {
        errs.push(format!("{label}「{entry}」扩展名不对，只接受 {}", exts.join(" / ")));
        return;
    }
    if e.starts_with('/') || e.contains(':') || e.split('/').any(|seg| seg == "..") {
        errs.push(format!("{label}「{entry}」只能是插件目录内的相对路径"));
        return;
    }
    if let Some(base) = base {
        if !base.join(&e).is_file() {
            errs.push(format!("{label} 指向的 {e} 不存在"));
        }
    }
}

/* ================= 扫描 ================= */

#[derive(Serialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub dir: String,
    pub enabled: bool,
    /// 是否为官方预装插件（界面在标题旁标绿色「官方」标签）
    pub official: bool,
    /// 清单有问题时这里是原因，界面上原样显示——**不要吞掉**。
    /// 插件作者的第一次体验就是"放进去、看报错、改一行、再刷新"，报错不清楚等于没法开发。
    pub error: Option<String>,
    pub capabilities: Vec<String>,
    /// 清单声明 ∩ 用户批准。闸门拿的就是它；界面那条老通道（PLUG_API）也照它判。
    pub approved_caps: Vec<String>,
    /// 用户看过授权页了吗。没看过不能启用（零能力插件除外）。
    pub reviewed: bool,
    /// 声明了但还没批准的能力 id。列表上据此显示「待授权 N 项」。
    pub pending_caps: Vec<String>,
    /// 统一后的失败/待办清单。列表只画一句 summary，展开看 detail——
    /// 三处各自渲染（清单错、崩溃、数据修复）会让同一个问题出现两种说法。
    pub issues: Vec<Issue>,
    /// 声明给 agent 的工具名。界面上要能看出「这个插件给 agent 加了什么」。
    pub tools: Vec<String>,
    /// 清单版本。现在只可能是 2（v1 已删除）
    pub manifest_version: u32,
    /// 有没有独立运行时（没有 = 纯界面插件）
    pub has_runtime: bool,
    /// 运行时入口（相对插件目录）。空 = 没有运行时
    pub runtime_entry: String,
    /// 运行时最近一次启动失败的原因。清单没问题但进程起不来时，原因在这里
    pub runtime_error: Option<String>,
    /// 用到了哪几块面：panel / overlay / dock
    pub surfaces: Vec<String>,
    /// 安装来源，只用于展示
    pub source: String,
    /// data/ 目录占用字节数
    pub data_bytes: u64,
    /// 清单里声明了可配置项吗。界面据此决定要不要出「配置」按钮
    pub has_config: bool,
    /// 各块面的入口（相对插件目录）。空 = 没声明这块面
    /// 数据文件坏过吗（自愈时留过档）。列表上要能说出来，
    /// 否则用户只会发现"我的东西少了一半"而不知道发生过什么。
    pub store_recovered: Option<String>,
    pub panel_entry: String,
    pub overlay_entry: String,
    pub dock_entry: String,
    /// 设置页独立栏目入口（相对插件目录）。空 = 不在设置页单开一栏
    pub settings_entry: String,
    /// 设置页独立栏目导航标题（空 = 用插件名）
    pub settings_title: String,
    /// 启用插件时是否自动挂载 overlay / dock（默认 true）
    pub overlay_auto_mount: bool,
    /// overlay 挂载范围："screen"（设备画面内）| "stage"（整个中间舞台，允许屏幕外显示）
    pub overlay_scope: String,
    /// overlay 是否允许用户在舞台/画面内拖动
    pub overlay_draggable: bool,
    pub overlay_interactive: bool,
    pub dock_auto_mount: bool,
    /// dock 贴哪一侧：left / right / bottom。空 = 宿主默认（right）。
    /// 校验时已经限过取值范围，这里原样带出去，前端不再猜。
    pub dock_anchor: String,
    /// dock 宽度（CSS px）。0 = 宿主默认（220）。范围在校验里卡过 120–320。
    pub dock_width: u32,
    /// 插件向宿主白名单插槽贡献的按钮列表
    pub buttons: Vec<ButtonDecl>,
    pub context_menu: Vec<ContextMenuItem>,
}

fn broken(dir_name: &str, path: &Path, why: String) -> PluginInfo {
    PluginInfo {
        id: dir_name.to_string(),
        name: dir_name.to_string(),
        version: String::new(),
        author: String::new(),
        description: String::new(),
        dir: path.to_string_lossy().to_string(),
        enabled: false,
        official: is_official_id(dir_name),
        error: Some(why),
        capabilities: Vec::new(),
        approved_caps: Vec::new(),
        reviewed: false,
        pending_caps: Vec::new(),
        issues: Vec::new(),
        tools: Vec::new(),
        manifest_version: 0,
        has_runtime: false,
        runtime_entry: String::new(),
        runtime_error: None,
        surfaces: Vec::new(),
        source: String::new(),
        data_bytes: 0,
        has_config: false,
        store_recovered: None,
        panel_entry: String::new(),
        overlay_entry: String::new(),
        dock_entry: String::new(),
        settings_entry: String::new(),
        settings_title: String::new(),
        overlay_auto_mount: false,
        overlay_scope: String::new(),
        overlay_draggable: false,
        overlay_interactive: false,
        dock_auto_mount: false,
        dock_anchor: String::new(),
        dock_width: 0,
        buttons: Vec::new(),
        context_menu: Vec::new(),
    }
}

/// 扫一遍插件目录。任何单个插件出问题都不影响别的——坏的那个带上 error 返回，
/// 界面上显示成一条红色说明，而不是让整个列表打不开。
pub fn scan() -> (String, Vec<PluginInfo>) {
    let root = match dir() {
        Ok(d) => d,
        Err(e) => return (String::new(), vec![broken("plugins", Path::new("."), e)]),
    };
    let enabled = load_state();
    let sources = load_sources();
    // 每轮扫描只读一次授权表：100 个插件读 100 次 plugins.json 没有意义
    let approvals = load_approved();
    let mut out: Vec<PluginInfo> = Vec::new();

    let Ok(rd) = std::fs::read_dir(&root) else {
        return (root.to_string_lossy().to_string(), out);
    };
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let dir_name = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        if dir_name.starts_with('.') {
            continue;
        }
        let mf = path.join(MANIFEST);
        let text = match std::fs::read_to_string(&mf) {
            Ok(t) => t,
            Err(_) => {
                out.push(broken(&dir_name, &path, format!("缺少 {MANIFEST}")));
                continue;
            }
        };
        let m = match Manifest::parse(&text) {
            Ok(m) => m,
            Err(e) => {
                out.push(broken(&dir_name, &path, e));
                continue;
            }
        };
        let mut errs = validate(&m, &dir_name, Some(&path));
        /* 配置错误**不**并进 errs。并进来会让 error 有值、插件被强行禁用，
           和"配置有错仍允许改"直接冲突：用户打开设置想修，发现开关是先灰的。
           配置问题走 issues（P5-5），清单问题才拦启用。 */
        let is_on = enabled.contains(&m.id);
        let mut surfaces = Vec::new();
        if let Some(s) = &m.surfaces {
            if s.panel.is_some() {
                surfaces.push("panel".to_string());
            }
            if s.overlay.is_some() {
                surfaces.push("overlay".to_string());
            }
            if s.dock.is_some() {
                surfaces.push("dock".to_string());
            }
            if s.settings.is_some() {
                surfaces.push("settings".to_string());
            }
        }
        let declared: Vec<String> = m.capabilities.iter().map(|c| c.id().to_string()).collect();
        let approved = approvals.get(&m.id).cloned().unwrap_or_default();
        let mut info = PluginInfo {
            id: m.id.clone(),
            name: if m.name.trim().is_empty() { dir_name.clone() } else { m.name.clone() },
            version: m.version.clone(),
            author: if is_official_id(&m.id) { "Qgenie".into() } else { m.author.clone() },
            description: m.description.clone(),
            dir: path.to_string_lossy().to_string(),
            enabled: is_on && errs.is_empty(),
            official: is_official_id(&m.id),
            error: if errs.is_empty() { None } else { Some(errs.join("；")) },
            capabilities: declared.clone(),
            approved_caps: granted_from(&declared, &approved),
            reviewed: approvals.contains_key(&m.id),
            pending_caps: approval_need(&declared, &approved),
            issues: Vec::new(),
            tools: m.tools.iter().map(|t| t.name.clone()).collect(),
            manifest_version: m.manifest_version,
            has_runtime: m.runtime.is_some(),
            runtime_entry: m.runtime.as_ref().map(|r| r.entry.clone()).unwrap_or_default(),
            runtime_error: crate::runtime::last_error(&m.id),
            surfaces,
            source: sources.get(&m.id).cloned().unwrap_or_default(),
            data_bytes: data_bytes(&m.id),
            store_recovered: crate::store_plugin::recovered_note(
                &data_root().map(|d| d.join(&m.id)).unwrap_or_default(),
            ),
            panel_entry: m
                .surfaces
                .as_ref()
                .and_then(|s| s.panel.as_ref())
                .map(|p| p.entry.trim().to_string())
                .unwrap_or_default(),
            overlay_entry: m
                .surfaces
                .as_ref()
                .and_then(|s| s.overlay.as_ref())
                .map(|o| o.entry.trim().to_string())
                .unwrap_or_default(),
            dock_entry: m
                .surfaces
                .as_ref()
                .and_then(|s| s.dock.as_ref())
                .map(|d| d.entry.trim().to_string())
                .unwrap_or_default(),
            settings_entry: m
                .surfaces
                .as_ref()
                .and_then(|s| s.settings.as_ref())
                .map(|st| st.entry.trim().to_string())
                .unwrap_or_default(),
            settings_title: m
                .surfaces
                .as_ref()
                .and_then(|s| s.settings.as_ref())
                .map(|st| st.title.trim().to_string())
                .unwrap_or_default(),
            overlay_auto_mount: m
                .surfaces
                .as_ref()
                .and_then(|s| s.overlay.as_ref())
                .map(|o| o.auto_mount.unwrap_or(true))
                .unwrap_or(false),
            overlay_scope: m
                .surfaces
                .as_ref()
                .and_then(|s| s.overlay.as_ref())
                .map(|o| {
                    if o.scope.trim() == "stage" {
                        "stage".to_string()
                    } else {
                        "screen".to_string()
                    }
                })
                .unwrap_or_default(),
            overlay_draggable: m
                .surfaces
                .as_ref()
                .and_then(|s| s.overlay.as_ref())
                .map(|o| o.draggable)
                .unwrap_or(false),
            overlay_interactive: m.surfaces.as_ref()
                .and_then(|s| s.overlay.as_ref())
                .is_some_and(|o| o.interactive),
            dock_auto_mount: m
                .surfaces
                .as_ref()
                .and_then(|s| s.dock.as_ref())
                .map(|d| d.auto_mount.unwrap_or(true))
                .unwrap_or(false),
            dock_anchor: m
                .surfaces
                .as_ref()
                .and_then(|s| s.dock.as_ref())
                .map(|d| d.anchor.trim().to_string())
                .unwrap_or_default(),
            dock_width: m
                .surfaces
                .as_ref()
                .and_then(|s| s.dock.as_ref())
                .map(|d| d.width)
                .unwrap_or(0),
            buttons: m
                .contributes
                .as_ref()
                .map(|c| c.buttons.clone())
                .unwrap_or_default(),
            context_menu: m.contributes.as_ref().map(|c| c.context_menu.clone()).unwrap_or_default(),
            has_config: m
                .config
                .as_ref()
                .and_then(|c| c.as_object())
                .map(|o| !o.is_empty())
                .unwrap_or(false),
        };
        info.issues = collect_issues(&info, &m);
        out.push(info);
    }

    // 官方预装插件置顶，其余按 id 排：id 才是稳定身份，按名字排会让中英文混在一起，而且改名就跳位置
    // 界面上点「刷新」也会走到这里：用户在磁盘上改了清单，工具集合要跟着变
    invalidate_tools();
    out.sort_by(|a, b| b.official.cmp(&a.official).then_with(|| a.id.cmp(&b.id)));
    (root.to_string_lossy().to_string(), out)
}

/// 改启用状态。清单有错的插件不允许启用——否则界面上会出现
/// "开关是开的、但插件根本加载不了"这种更难查的状态。
pub fn set_enabled(id: &str, on: bool) -> Result<bool, String> {
    let (_, all) = scan();
    let p = all
        .iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("没有这个插件：{id}"))?;
    if on {
        if let Some(e) = &p.error {
            return Err(format!("这个插件的清单有问题，先修好再启用：{e}"));
        }
        /* 没看过授权页就不让启用：授权页存在的意义是"用户看过它能做什么"。
           零能力的插件没有可批准的东西，不拦——给它弹一张空列表只是噪音。
           看过但全部拒绝是合法的：插件照跑，相关调用由闸门拒绝。 */
        if !p.capabilities.is_empty() {
            let pre = approval_preview(id)?;
            if !pre.reviewed {
                let titles: Vec<&str> = pre.all.iter().map(|c| c.title.as_str()).collect();
                return Err(format!(
                    "「{}」还没授权（{}）。先点「授权」看一遍它能做什么。",
                    p.name,
                    titles.join("、")
                ));
            }
        }
    }
    let mut set = load_state();
    if on {
        set.insert(id.to_string());
    } else {
        set.remove(id);
    }
    save_state(&set)?;
    if !on { crate::providers::revoke(id); }
    Ok(on)
}

/* ================= 数据目录 ================= */

/// 插件数据的根目录。**故意不放在 plugins/ 里面**：
/// 放进插件目录会遇到两个麻烦——卸载时想"留数据删代码"会留下半个目录被扫描到，
/// 而用户把 plugins/ 整个拷走时又会把私密数据一起带走。
/// 放在旁边一层，装/卸就只是"删不删这个目录"，没有中间态。
fn data_root() -> Result<PathBuf, String> {
    let d = crate::paths::data().join("plugins");
    std::fs::create_dir_all(&d).map_err(|e| format!("创建数据目录失败: {e}"))?;
    Ok(d)
}

pub fn data_dir(id: &str) -> Result<PathBuf, String> {
    if !id_ok(id) {
        return Err("id 不合法".into());
    }
    Ok(data_root()?.join(id))
}

/// 某个插件的 data/ 占多少字节。跳过符号链接——不然一个环就能让它卡死。
pub fn data_bytes(id: &str) -> u64 {
    fn walk(p: &Path, acc: &mut u64, depth: u8) {
        if depth > 8 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(p) else {
            return;
        };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(md) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if md.file_type().is_symlink() {
                continue;
            }
            if md.is_dir() {
                walk(&path, acc, depth + 1);
            } else {
                *acc += md.len();
            }
        }
    }
    let mut n = 0u64;
    if let Ok(d) = data_dir(id) {
        walk(&d, &mut n, 0);
    }
    n
}

/* ================= 安装 / 卸载 ================= */

const COPY_MAX_FILES: usize = 800;
const COPY_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// 递归拷贝。跳过的东西是有讲究的：
/// `.git` / `node_modules` / `target` 是开发产物，拷进来只会让插件包变成几百 MB。
fn copy_tree(src: &Path, dst: &Path, st: &mut (usize, u64)) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("建目录失败：{e}"))?;
    let rd = std::fs::read_dir(src).map_err(|e| format!("读目录失败：{e}"))?;
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | "node_modules" | "target") {
            continue;
        }
        let md = std::fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        // 不跟符号链接：一个指向 C:\ 的链接就能把整块盘拷进来
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            copy_tree(&p, &dst.join(&name), st)?;
            continue;
        }
        st.0 += 1;
        st.1 += md.len();
        if st.0 > COPY_MAX_FILES {
            return Err(format!("文件超过 {COPY_MAX_FILES} 个，插件包不该这么大"));
        }
        if st.1 > COPY_MAX_BYTES {
            return Err(format!("体积超过 {} MB", COPY_MAX_BYTES / 1024 / 1024));
        }
        std::fs::copy(&p, dst.join(&name)).map_err(|e| format!("拷贝 {name} 失败：{e}"))?;
    }
    Ok(())
}

/// 从目录安装。
///
/// 只拒绝「根本放不下」的情况：清单读不出来、id 非法到没法当目录名、同名已存在。
/// 其余校验错误照样装进来，在界面上显示成红字——作者的循环必须是
/// 「装进来 → 看报错 → 改一行 → 重装」，而不是被挡在门外猜哪里错了。
pub fn install_from(src: &str) -> Result<String, String> {
    let src_path = Path::new(src.trim());
    if !src_path.is_dir() {
        return Err(format!("{} 不是一个目录", src_path.display()));
    }
    let text = std::fs::read_to_string(src_path.join(MANIFEST))
        .map_err(|_| format!("这个目录里没有 {MANIFEST}"))?;
    let m = Manifest::parse(&text)?;
    if !id_ok(&m.id) {
        return Err(format!("id「{}」不合法，没法当目录名", m.id));
    }
    let root = dir()?;
    let dst = root.join(&m.id);
    if dst.exists() {
        return Err(format!("已经装了 {}，要重装就先卸载", m.id));
    }
    let mut st = (0usize, 0u64);
    copy_tree(src_path, &dst, &mut st)?;
    // 数据目录一开始就建好：插件第一次写不用自己 mkdir，
    // 也避免「能不能写」取决于它是怎么装进来的
    let _ = std::fs::create_dir_all(data_dir(&m.id)?);

    let mut sources = load_sources();
    sources.insert(m.id.clone(), src.trim().to_string());
    save_state_with(&load_state(), &sources)?;
    invalidate_tools();
    Ok(m.id)
}

/// 把插件的数据整个导出到一个目录里。
///
/// 格式就是**原样拷贝**，不做打包/转码：用户能直接打开看、能 diff、能自己拼回去。
/// 导出成二进制包看起来更"专业"，但用户拿回去打不开，等于没导。
pub fn export_data(id: &str, dest: &str) -> Result<String, String> {
    if !id_ok(id) {
        return Err("id 不合法".into());
    }
    let src = data_dir(id)?;
    if !src.exists() {
        return Err("这个插件还没有数据".into());
    }
    let out = Path::new(dest).join(id);
    std::fs::create_dir_all(&out).map_err(|e| format!("建目录失败：{e}"))?;
    let mut copied = 0usize;
    let mut total = 0u64;
    for e in std::fs::read_dir(&src).map_err(|e| format!("读不到数据目录：{e}"))?.flatten() {
        let from = e.path();
        if !from.is_file() {
            continue; // 数据目录里目前只有文件；有子目录再递归，别在这里猜
        }
        let to = out.join(e.file_name());
        std::fs::copy(&from, &to).map_err(|e| format!("拷 {} 失败：{e}", from.display()))?;
        copied += 1;
        total += e.metadata().map(|m| m.len()).unwrap_or(0);
    }
    let note = format!(
        "这是 Qgenie 插件「{id}」的数据导出。\n\n\
         包含 {copied} 个文件，共 {}。\n\
         - store.json 是插件的键值数据（JSON，能直接打开看）\n\
         - *.corrupt-*.json 是读不出来时留档的原始文件（如果存在）\n\
         - 其它文件是插件自己写的\n\n\
         想恢复：把这里的文件放回\n  data/plugins/{id}\\\n\
         然后重启 Qgenie。\n",
        // 小于 1KB 时按字节说：提示"共 0 KB"会让人以为文件是空的
        if total < 1024 {
            format!("{total} 字节")
        } else {
            format!("{} KB", total / 1024)
        }
    );
    std::fs::write(out.join("导出说明.txt"), note).map_err(|e| format!("写说明失败：{e}"))?;
    Ok(out.to_string_lossy().to_string())
}

/// 清空某个插件的数据，但保留插件本身。
/// 和「卸载」分开是有意的：卸载只删代码、留数据；删数据是一个单独的动作。
/// 合成一个对话框的话，「删除」总得藏在某个按钮上，误点的代价是不可恢复。
pub fn clear_data(id: &str) -> Result<u64, String> {
    let d = data_dir(id)?;
    let before = data_bytes(id);
    if d.exists() {
        std::fs::remove_dir_all(&d).map_err(|e| format!("清不掉数据：{e}"))?;
    }
    std::fs::create_dir_all(&d).map_err(|e| format!("重建数据目录失败：{e}"))?;
    Ok(before)
}

/// 卸载。`keep_data = true` 时只删代码，数据目录留着，重装同一个 id 就接上了。
/// 默认值该由界面问一次——日记那种东西删掉就没了，不能指望用户自己记得备份。
pub fn uninstall(id: &str, keep_data: bool) -> Result<(), String> {
    if !id_ok(id) {
        return Err("id 不合法".into());
    }
    let dst = dir()?.join(id);
    if !dst.exists() {
        return Err(format!("没找到 {id}"));
    }
    std::fs::remove_dir_all(&dst).map_err(|e| format!("删不掉 {id}：{e}"))?;
    crate::providers::revoke(id);
    if !keep_data {
        if let Ok(d) = data_dir(id) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    let mut set = load_state();
    set.remove(id);
    let mut sources = load_sources();
    sources.remove(id);
    /* 卸载要把配置和批准一起带走。留着的话，以后装一个同 id 的插件
       会直接继承上一个插件的授权和参数——用户以为自己从没同意过。
       这就是设计底线"卸载必须干净"在状态文件里的那一条。 */
    let mut config = load_configs();
    config.remove(id);
    let mut approved = load_approved();
    approved.remove(id);
    // 作用域跟着批准一起走：留着的话，同 id 重装会继承上一任的实例白名单
    let mut scopes = load_scopes();
    scopes.remove(id);
    persist_state(&set, &sources, config, approved, scopes)?;
    invalidate_tools();
    Ok(())
}

/* ================= 文件服务 ================= */
/*
 * 插件页面通过自定义协议加载，在 Windows 上就是
 * `http://qgenieplug.localhost/<id>/<相对路径>`。用一个专门的协议而不是
 * `asset://` 或 `file://`，理由三条：
 *   1. 只服务插件目录，`..` 和绝对路径在解析阶段就被挡掉；
 *   2. 响应头能自己写，CSP 才装得上（`connect-src 'none'` 直接掐掉外联）；
 *   3. 不依赖 tauri.conf 里的 assetProtocol scope，少一个配置面。
 */

fn mime_of(path: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// `%E4%BD%A0` 还原成 `你`。不完整的转义原样保留——
/// 路径里出现 `%` 本身是合法的，别因为一个坏字节把整页判死。
fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let hexv = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexv(b[i + 1]), hexv(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 单文件上限。插件是页面不是数据集，超过这个体积多半是放错了东西。
const MAX_PLUGIN_FILE: u64 = 8 * 1024 * 1024;

/// 拆掉宿主塞进页面里的东西。
///
/// 为什么需要这一段：Tauri 的初始化脚本**会注入到所有 frame**，包括沙箱 iframe。
/// 实测 `window.__TAURI__`、`__TAURI_INTERNALS__` 在插件页面里都存在——
/// 也就是说"沙箱"只隔了 DOM 和存储，没隔 IPC 对象。更糟的是 WebView2 还有
/// `window.chrome.webview.postMessage` 这条原生通道，CSP 管不到。所以这里在
/// 插件自己的任何代码之前，把能拆的先拆掉。
///
/// 拆不掉的：`__TAURI_INTERNALS__` 本身和它的 `invoke` 都是
/// non-configurable + non-writable（实测），JS 层动不了。所以最后一行只是
/// 预留——属性可写的那天它才生效，现在赋不上去也不报错。真正拦住的是响应头里的
/// `connect-src 'none'`：IPC 走的 fetch 发不出去，实测调用永远挂起、一个字节也回不来。
/// 想彻底干净，得把插件放进独立的 webview，那是后面的步骤。
///
/// 这不是唯一防线，是第二道：第一道是 CSP，第三道是不透明来源。
const STRIP_HOST_JS: &str = "<script>(function(){\
function kill(k){try{delete window[k]}catch(e){}\
if(k in window){try{Object.defineProperty(window,k,{value:undefined,configurable:false,writable:false})}catch(e){}}}\
kill('__TAURI__');kill('ipc');\
try{if(window.chrome)delete window.chrome.webview}catch(e){}\
try{var I=window.__TAURI_INTERNALS__;\
if(I&&typeof I.invoke==='function'){I.invoke=function(){return Promise.reject(new Error('沙箱里没有 IPC'))}}}catch(e){}\
})();</script>";

/// 插到 doctype 之后。放 `<head>` 前面也会被执行，但会丢掉 doctype 触发怪异模式，
/// 布局全乱——所以这里按字节找第一个 `>`，找不到就放最前面（那种页面本来也没 doctype）。
fn inject_strip(html: String) -> String {
    let head = html.get(..14).map(|s| s.to_ascii_lowercase());
    if head.as_deref() == Some("<!doctype html") {
        if let Some(i) = html.find('>') {
            let mut out = String::with_capacity(html.len() + STRIP_HOST_JS.len());
            out.push_str(&html[..=i]);
            out.push_str(STRIP_HOST_JS);
            out.push_str(&html[i + 1..]);
            return out;
        }
    }
    let mut out = String::with_capacity(html.len() + STRIP_HOST_JS.len());
    out.push_str(STRIP_HOST_JS);
    out.push_str(&html);
    out
}

/// 把请求路径解析成插件目录里的真实文件。
/// 收一个 root 而不是直接读全局目录，是为了能测——测试用临时目录当 root。
pub fn serve_in(root: &Path, req_path: &str) -> Result<(String, Vec<u8>), String> {
    let decoded = pct_decode(req_path);
    let rel = decoded.trim_start_matches('/');
    let mut it = rel.splitn(2, '/');
    let id = it.next().unwrap_or("");
    let sub = it.next().unwrap_or("");

    if !id_ok(id) {
        return Err(format!("插件 id 不合法：{id}"));
    }
    let base = root.join(id);
    let canon_base = base
        .canonicalize()
        .map_err(|_| format!("插件不存在：{id}"))?;
    if !canon_base.is_dir() {
        return Err(format!("插件不存在：{id}"));
    }

    // 空路径：按清单里的面板入口走，没写就用 index.html。
    // v1 的顶层 entry 已经删了，这里只认 surfaces.panel.entry。
    let rel_file = if sub.trim().is_empty() {
        std::fs::read_to_string(canon_base.join(MANIFEST))
            .ok()
            .and_then(|t| Manifest::parse(&t).ok())
            .and_then(|m| {
                m.surfaces
                    .as_ref()
                    .and_then(|s| s.panel.as_ref())
                    .map(|p| p.entry.trim().to_string())
            })
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "index.html".to_string())
    } else {
        sub.to_string()
    };

    let full = canon_base.join(rel_file.replace('\\', "/"));
    /* canonicalize 之后再比前缀，是唯一靠得住的做法：
       `a/../../b`、符号链接、Windows 的 `C:` 前缀都会被这一步抹平。 */
    let canon = full
        .canonicalize()
        .map_err(|_| format!("找不到文件：{rel_file}"))?;
    if !canon.starts_with(&canon_base) {
        return Err("路径越界".into());
    }
    if !canon.is_file() {
        return Err(format!("不是文件：{rel_file}"));
    }
    let meta = std::fs::metadata(&canon).map_err(|e| format!("读不到文件信息: {e}"))?;
    if meta.len() > MAX_PLUGIN_FILE {
        return Err(format!("文件太大（{} KB），上限 8 MB", meta.len() / 1024));
    }
    let bytes = std::fs::read(&canon).map_err(|e| format!("读文件失败: {e}"))?;
    let mime = mime_of(&rel_file).to_string();
    // HTML 才需要拆牌：图片和样式表没有执行环境
    if mime.starts_with("text/html") {
        let text = String::from_utf8_lossy(&bytes).to_string();
        return Ok((mime, inject_strip(text).into_bytes()));
    }
    Ok((mime, bytes))
}

pub fn serve(req_path: &str) -> Result<(String, Vec<u8>), String> {
    serve_in(&dir()?, req_path)
}

/* ================= 模板 ================= */
/*
 * 模板直接编进二进制，而不是散在文档里让人复制粘贴。
 * 理由：文档里的代码块会过期，编进二进制的那份跟着版本走，
 * 而且"点一下就有个能跑的插件"比"读一段说明再自己建三个文件"少九成的放弃率。
 * 内容放在 templates/plugin/ 下，改起来仍然是编辑真正的 html/json 文件。
 */

/// 在 root 下生成一份模板。已存在就不覆盖——用户可能已经改过了。
/// 模板与示例在编译期嵌进二进制。放磁盘上而不是写成 Rust 字符串常量：
/// 那些文件本身是要给人看、要能语法高亮的，塞进字符串里就没人维护了。
const TPL_INDEX: &str = include_str!("../templates/plugin/index.mjs");
const TPL_PAGE: &str = include_str!("../templates/plugin/ui.html");
const TPL_MANIFEST: &str = include_str!("../templates/plugin/manifest.json");

const EX_THEME_MANIFEST: &str = include_str!("../templates/examples/theme/manifest.json");
const EX_THEME_PAGE: &str = include_str!("../templates/examples/theme/theme.html");

const EX_TASKS_MANIFEST: &str = include_str!("../templates/examples/tasks/manifest.json");
const EX_TASKS_INDEX: &str = include_str!("../templates/examples/tasks/index.mjs");
const EX_TASKS_PAGE: &str = include_str!("../templates/examples/tasks/ui.html");

const EX_PULSE_MANIFEST: &str = include_str!("../templates/examples/pulse/manifest.json");
const EX_PULSE_INDEX: &str = include_str!("../templates/examples/pulse/index.mjs");
const EX_PULSE_OVERLAY: &str = include_str!("../templates/examples/pulse/overlay.html");
const EX_PULSE_PAGE: &str = include_str!("../templates/examples/pulse/ui.html");

const EX_PERF_MANIFEST: &str = include_str!("../templates/examples/perf-hud/manifest.json");
const EX_PERF_INDEX: &str = include_str!("../templates/examples/perf-hud/index.mjs");
const EX_PERF_OVERLAY: &str = include_str!("../templates/examples/perf-hud/overlay.html");
const EX_PERF_PAGE: &str = include_str!("../templates/examples/perf-hud/ui.html");

const EX_FISH_MANIFEST: &str = include_str!("../templates/examples/big-fat-fish/manifest.json");
const EX_FISH_INDEX: &str = include_str!("../templates/examples/big-fat-fish/index.mjs");
const EX_FISH_OVERLAY: &str = include_str!("../templates/examples/big-fat-fish/overlay.html");
const EX_FISH_PAGE: &str = include_str!("../templates/examples/big-fat-fish/ui.html");
const EX_FISH_FRONT: &[u8] = include_bytes!("../templates/examples/big-fat-fish/assets/fish_front.png");
const EX_FISH_SLEEP: &[u8] = include_bytes!("../templates/examples/big-fat-fish/assets/fish_sleep.png");
const EX_FISH_SIDE: &[u8] = include_bytes!("../templates/examples/big-fat-fish/assets/fish_side.png");
const EX_FISH_BACK: &[u8] = include_bytes!("../templates/examples/big-fat-fish/assets/fish_back.png");

const SDK_JS: &str = include_str!("../../sdk/index.js");
const SDK_DTS: &str = include_str!("../../sdk/index.d.ts");
const SDK_PKG: &str = include_str!("../../sdk/package.json");

/// 新建一个插件目录。`kind` 决定装什么：blank 是空脚手架，其余是三个示例之一。
///
/// `id` 同时是目录名和清单里的 id（校验规则和扫描时一致）。
///
/// 建出来的东西都是**能直接跑**的。空脚手架看着干净，但作者第一步就得自己拼
/// manifest 才能看到任何东西，而那一步恰恰是最容易劝退的。
fn write_template_files(
    root: &Path,
    id: &str,
    name: &str,
    kind: &str,
    allow_overwrite: bool,
) -> Result<PathBuf, String> {
    let id = id.trim();
    if !id_ok(id) {
        return Err("id 只能用字母、数字、点和短横线，例如 com.you.demo".into());
    }
    let name = if name.trim().is_empty() { "新插件" } else { name.trim() };
    // 工具名不能用点：模型那边的工具名是下划线风格的标识符
    let tool = id.replace(['.', '-'], "_");

    let (manifest_tpl, files, binaries): (&str, Vec<(&str, &str)>, Vec<(&str, &[u8])>) = match kind {
        "" | "blank" => (
            TPL_MANIFEST,
            vec![("index.mjs", TPL_INDEX), ("ui.html", TPL_PAGE)],
            vec![],
        ),
        "workshop" => (include_str!("../templates/examples/workshop/manifest.json"),vec![("SKILL.md",include_str!("../templates/examples/workshop/SKILL.md"))],vec![]),
        "theme" => (EX_THEME_MANIFEST, vec![("theme.html", EX_THEME_PAGE)], vec![]),
        "tasks" => (
            EX_TASKS_MANIFEST,
            vec![("index.mjs", EX_TASKS_INDEX), ("ui.html", EX_TASKS_PAGE)],
            vec![],
        ),
        "pulse" => (
            EX_PULSE_MANIFEST,
            vec![
                ("index.mjs", EX_PULSE_INDEX),
                ("overlay.html", EX_PULSE_OVERLAY),
                ("ui.html", EX_PULSE_PAGE),
            ],
            vec![],
        ),
        "apk-watch" => (
            include_str!("../templates/examples/apk-watch/manifest.json"),
            vec![
                ("index.mjs", include_str!("../templates/examples/apk-watch/index.mjs")),
                ("ui.html", include_str!("../templates/examples/apk-watch/ui.html")),
            ],
            vec![],
        ),
        "adb-terminal" => (
            include_str!("../templates/examples/adb-terminal/manifest.json"),
            vec![
                ("index.mjs", include_str!("../templates/examples/adb-terminal/index.mjs")),
                ("dock.html", include_str!("../templates/examples/adb-terminal/dock.html")),
            ],
            vec![],
        ),
        "perf-hud" => (
            EX_PERF_MANIFEST,
            vec![
                ("index.mjs", EX_PERF_INDEX),
                ("overlay.html", EX_PERF_OVERLAY),
                ("ui.html", EX_PERF_PAGE),
            ],
            vec![],
        ),
        "big-fat-fish" => (
            EX_FISH_MANIFEST,
            vec![
                ("index.mjs", EX_FISH_INDEX),
                ("overlay.html", EX_FISH_OVERLAY),
                ("ui.html", EX_FISH_PAGE),
            ],
            vec![
                ("assets/fish_front.png", EX_FISH_FRONT),
                ("assets/fish_sleep.png", EX_FISH_SLEEP),
                ("assets/fish_side.png", EX_FISH_SIDE),
                ("assets/fish_back.png", EX_FISH_BACK),
            ],
        ),
        other => return Err(format!("没有这种模板：{other}（可用 blank / theme / tasks / pulse / perf-hud / big-fat-fish / adb-terminal / apk-watch）")),
    };

    let d = root.join(id);
    if !allow_overwrite && d.exists() {
        return Err(format!("{id} 已经存在了，换个名字或者先删掉它"));
    }
    std::fs::create_dir_all(&d).map_err(|e| format!("建目录失败: {e}"))?;

    let manifest = manifest_tpl
        .replace("__ID__", id)
        .replace("__NAME__", name)
        .replace("__TOOL__", &tool);
    std::fs::write(d.join(MANIFEST), manifest).map_err(|e| format!("写清单失败: {e}"))?;
    for (file, body) in files {
        let text = body
            .replace("__ID__", id)
            .replace("__NAME__", name)
            .replace("__TOOL__", &tool);
        let dst = d.join(file);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("建目录失败: {e}"))?;
        }
        std::fs::write(&dst, text).map_err(|e| format!("写 {file} 失败: {e}"))?;
    }
    for (file, raw) in binaries {
        let dst = d.join(file);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("建资源目录失败: {e}"))?;
        }
        std::fs::write(&dst, raw).map_err(|e| format!("写资源 {file} 失败: {e}"))?;
    }

    // SDK 跟着插件走，而不是让人自己 npm i：没有网络的环境里，"先装依赖"就是劝退
    let sdk = d.join("sdk");
    std::fs::create_dir_all(&sdk).map_err(|e| format!("建 sdk 目录失败: {e}"))?;
    std::fs::write(sdk.join("index.js"), SDK_JS).map_err(|e| format!("写 sdk 失败: {e}"))?;
    std::fs::write(sdk.join("index.d.ts"), SDK_DTS).map_err(|e| format!("写 sdk 类型失败: {e}"))?;
    std::fs::write(sdk.join("package.json"), SDK_PKG).map_err(|e| format!("写 sdk 清单失败: {e}"))?;

    invalidate_tools();
    Ok(d)
}

pub fn create_template_in(root: &Path, id: &str, name: &str, kind: &str) -> Result<PathBuf, String> {
    write_template_files(root, id, name, kind, false)
}

/// 清单可能在磁盘上被改过，让工具缓存重新扫一遍。
pub fn refresh() {
    invalidate_tools();
}

pub fn create_template(id: &str, name: &str, kind: &str) -> Result<String, String> {
    let d = create_template_in(&dir()?, id, name, kind)?;
    Ok(d.to_string_lossy().to_string())
}

/// 将尚未预装过的官方内置插件释放到指定插件根目录。
///
/// 幂等且尊重用户卸载：
/// - 若目标目录已存在，只登记为已预装，绝不覆盖用户现有改动；
/// - 若此前已预装过且用户手动卸载，`.official_seeded.json` 里仍留有记录，重启不会反复复活；
/// - `.official_seeded.json` 是普通文件且以 `.` 开头，`scan()` 会跳过它。
pub fn ensure_official_seeded_in(root: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("创建插件目录失败: {e}"))?;
    let marker = root.join(OFFICIAL_SEEDED_FILE);
    let mut seeded: HashSet<String> = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|v| v.into_iter().collect())
        .unwrap_or_default();

    let mut added = 0usize;
    let mut dirty = false;
    for &(id, name, kind, bundled_ver) in OFFICIAL_PLUGINS {
        let dst = root.join(id);
        if dst.exists() {
            if seeded.insert(id.to_string()) {
                dirty = true;
            }
            // 若已安装的官方插件低于随包内置版本，则原地升级模板文件（保留 data/、启用与授权状态）
            let cur_ver = std::fs::read_to_string(dst.join(MANIFEST))
                .ok()
                .and_then(|t| Manifest::parse(&t).ok())
                .map(|m| m.version)
                .unwrap_or_default();
            if !cur_ver.is_empty() && parse_semver(&cur_ver) < parse_semver(bundled_ver) {
                let _ = write_template_files(root, id, name, kind, true);
                added += 1;
            }
            continue;
        }
        if seeded.contains(id) {
            continue;
        }
        create_template_in(root, id, name, kind)?;
        seeded.insert(id.to_string());
        added += 1;
        dirty = true;
    }

    if dirty {
        let mut list: Vec<String> = seeded.into_iter().collect();
        list.sort();
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = std::fs::write(&marker, json);
        }
    }
    Ok(added)
}

// 首次预装官方主题工坊时迁移原版。旧目录保留为隐藏备份，已有新 ID 的安装不合并。
fn migrate_theme(root: &Path) -> Result<(), String> {
    const OLD: &str = "com.plinth.themes";
    const NEW: &str = "com.qgenie.themes";
    let old = root.join(OLD);
    let backup = root.join(".com.plinth.themes.backup");
    if !old.is_dir() || backup.exists() || !root.join(NEW).join(MANIFEST).is_file() {
        return Ok(());
    }
    let Some(m) = std::fs::read_to_string(old.join(MANIFEST)).ok()
        .and_then(|s| Manifest::parse(&s).ok()) else { return Ok(()) };
    if m.id != OLD || m.name != "主题工坊" || m.version != "1.0.0" || m.runtime.is_some() {
        return Ok(());
    }
    let base = root.parent().ok_or("缺少插件配置目录")?;
    let path = base.join("data/config/plugins.json");
    let data = base.join("data/plugins");
    let mut s: State = if path.exists() {
        serde_json::from_slice(&std::fs::read(&path).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?
    } else { State::default() };
    if s.enabled.iter().any(|id| id == NEW) || s.approved.contains_key(NEW) || data.join(NEW).exists() {
        return Ok(());
    }
    for id in &mut s.enabled {
        if id == OLD { *id = NEW.into(); }
    }
    if let Some(mut caps) = s.approved.remove(OLD) {
        caps.retain(|c| c == "host.theme");
        s.approved.insert(NEW.into(), caps);
    }
    s.sources.remove(OLD);
    let tmp = base.join("plugins.json.theme-tmp");
    let bytes = serde_json::to_vec_pretty(&s).map_err(|e|e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e|e.to_string())?;
    std::fs::rename(tmp, path).map_err(|e|e.to_string())?;
    if data.join(OLD).is_dir() {
        std::fs::rename(data.join(OLD), data.join(NEW)).map_err(|e|e.to_string())?;
    }
    std::fs::rename(old, backup).map_err(|e|e.to_string())
}

pub fn ensure_official_seeded() -> Result<usize, String> {
    let root = dir()?;
    let existed = root.join("com.qgenie.themes").exists();
    let first=!root.join(WORKSHOP).exists()&&!std::fs::read_to_string(root.join(OFFICIAL_SEEDED_FILE)).unwrap_or_default().contains(WORKSHOP);
    let added = ensure_official_seeded_in(&root)?;
    if first&&root.join(WORKSHOP).exists(){set_enabled(WORKSHOP,true)?;}
    if !existed { migrate_theme(&root)?; }
    Ok(added)
}

/// 一条来自插件的工具，等着被塞进模型的工具表。
#[derive(Clone,PartialEq)]
pub struct PluginTool {
    pub execution:Execution,
    pub runtime:bool,
    pub plugin: String,
    pub plugin_name: String,
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// 工具集合的缓存。`(代, 内容)`。
static TOOL_CACHE: std::sync::Mutex<Option<(u64, Vec<PluginTool>)>> = std::sync::Mutex::new(None);
static TOOL_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 收集「已启用且清单无错」的插件声明的工具。
///
/// 跨插件重名只能在看到全部插件之后才发现，所以在这里去重：
/// 按插件 id 排序后先到先得，后面的直接丢掉。让模型同时看到两个同名工具，
/// 比少一个更糟——它会随机挑一个，然后你会收到一个"说不清是谁干的"结果。
pub fn plugin_tools_in(root: &Path, enabled: &HashSet<String>) -> Vec<PluginTool> {
    let mut found: Vec<PluginTool> = Vec::new();
    if enabled.is_empty() {
        return found;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return found;
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();

    for path in dirs {
        let Some(dir_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !enabled.contains(dir_name) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path.join(MANIFEST)) else {
            continue;
        };
        let Ok(m) = Manifest::parse(&text) else {
            continue;
        };
        // 复用手写清单的那套规则，不再单独维护一份"工具版"校验
        if !validate(&m, dir_name, Some(&path)).is_empty() {
            continue;
        }
        for t in m.tools {
            found.push(PluginTool {
                runtime:m.runtime.is_some(),execution:t.execution,
                plugin: m.id.clone(),
                plugin_name: m.name.clone(),
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.parameters.unwrap_or_else(|| {
                    serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false})
                }),
            });
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    found.retain(|t| seen.insert(t.name.clone()));
    found
}

pub fn plugin_tools() -> Vec<PluginTool> {
    /* 缓存：`tool_specs()` 每轮模型调用都会问一次，每次重扫目录 + 读所有 manifest
       是纯浪费。用"代"来失效——凡是可能改变工具集合的操作都抬一代：
       启用/禁用、生成模板、以及界面上点「刷新」（走 scan）。 */
    let generation = TOOL_GEN.load(std::sync::atomic::Ordering::Relaxed);
    if let Ok(g) = TOOL_CACHE.lock() {
        if let Some((cached_gen, v)) = g.as_ref() {
            if *cached_gen == generation {
                return v.clone();
            }
        }
    }
    let v = match dir() {
        Ok(root) => plugin_tools_in(&root, &load_state()),
        Err(_) => Vec::new(),
    };
    if let Ok(mut g) = TOOL_CACHE.lock() {
        *g = Some((generation, v.clone()));
    }
    v
}

/// 工具集合变了就把代抬一代，下次查询会重建。
pub(crate) fn tool_generation()->u64 { TOOL_GEN.load(std::sync::atomic::Ordering::Relaxed) }
fn invalidate_tools() {
    TOOL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// 这个名字是不是插件工具（分发时要靠它分流）。
#[allow(dead_code)]
pub fn is_plugin_tool(name: &str) -> bool {
    plugin_tools().iter().any(|t| t.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"{
        "id": "com.example.hello",
        "name": "示例插件",
        "version": "0.1.0",
        "manifest_version": 2,
        "author": "someone",
        "description": "演示用",
        "surfaces": { "panel": { "entry": "ui.html" } },
        "capabilities": ["device.read", {"id": "fs.read", "why": "读自己的工作区"}]
    }"#;

    fn errs_of(text: &str, dir: &str) -> Vec<String> {
        let m = Manifest::parse(text).expect("应当能解析");
        validate(&m, dir, None)
    }

    #[test]
    fn 合法清单没有任何错误() {
        assert!(errs_of(OK, "com.example.hello").is_empty());
        let m = Manifest::parse(OK).unwrap();
        assert_eq!(m.manifest_version, 2, "没写就默认 2");
        assert_eq!(m.capabilities.len(), 2);
        assert_eq!(m.capabilities[1].id(), "fs.read");
    }

    #[test]
    fn 目录名必须等于id() {
        let e = errs_of(OK, "hello");
        assert!(e.iter().any(|x| x.contains("目录名")), "{e:?}");
    }

    #[test]
    fn 字段拼错要报错而不是静默忽略() {
        let bad = OK.replace("\"capabilities\"", "\"capabilitie\"");
        let e = Manifest::parse(&bad).unwrap_err();
        assert!(e.contains("清单解析失败"), "{e}");
        assert!(e.contains("行"), "要给出位置，不然几百行的清单没法查：{e}");
    }

    #[test]
    fn 未知能力要被挡住并列出可用能力() {
        let bad = OK.replace("device.read", "device.teleport");
        let e = errs_of(&bad, "com.example.hello");
        assert!(e.iter().any(|x| x.contains("device.teleport")), "{e:?}");
        assert!(e.iter().any(|x| x.contains("device.read")), "要告诉作者有哪些可用：{e:?}");
    }

    #[test]
    fn 逃逸类能力申请不出来() {
        // dbg_eval / agent.approve 都不在 Cap 表里，所以连申请表都填不进去
        for id in ["dbg_eval", "agent.approve", "host.escape"] {
            let bad = OK.replace("device.read", id);
            let e = errs_of(&bad, "com.example.hello");
            assert!(e.iter().any(|x| x.contains("不存在")), "{id} 应该被拒：{e:?}");
        }
    }

    #[test]
    fn 能力重复申请要提示() {
        let bad = OK.replace("\"fs.read\"", "\"device.read\"");
        let e = errs_of(&bad, "com.example.hello");
        assert!(e.iter().any(|x| x.contains("两次")), "{e:?}");
    }

    #[test]
    fn id规则() {
        assert!(id_ok("com.example.hello"));
        assert!(id_ok("a1"));
        assert!(!id_ok("a"), "太短");
        assert!(!id_ok(".hidden"), "不能以点开头");
        assert!(!id_ok("trailing."), "不能以点结尾");
        assert!(!id_ok("has space"));
        assert!(!id_ok("UPPER"));
        assert!(!id_ok("a..b"), "不能有连续的 ..");
        assert!(!id_ok(&"x".repeat(65)), "太长");
    }

    #[test]
    fn entry不能穿越也不能是绝对路径() {
        for bad in ["../evil.html", "a/../../b.html", "C:/x.html", "/etc/x.html", "ui.js"] {
            assert!(!entry_ok(bad), "{bad} 应当被拒");
        }
        for good in ["", "ui.html", "sub/ui.htm", "a/b/c.html"] {
            assert!(entry_ok(good), "{good} 应当通过");
        }
    }

    #[test]
    fn 版本号形状() {
        assert!(version_ok("1"));
        assert!(version_ok("0.1.0"));
        assert!(!version_ok(""));
        assert!(!version_ok("v1.0"), "别带前缀");
        assert!(!version_ok("1.0-beta"));
    }

    #[test]
    fn entry声明了但文件不在要报错() {
        // 有 base 时才查磁盘：这一条能挡住"入口写成 index.html 但文件叫 ui.html"这种低级错
        let m = Manifest::parse(OK).unwrap();
        let e = validate(&m, "com.example.hello", Some(Path::new(".")));
        assert!(e.iter().any(|x| x.contains("不存在")), "{e:?}");
        // 纯形状校验不碰磁盘，同样的清单不该报错
        assert!(validate(&m, "com.example.hello", None).is_empty());
    }

    #[test]
    fn 多条未知能力只列一次可用清单() {
        let bad = OK.replace("\"device.read\"", "\"a.b\", \"c.d\"");
        let e = errs_of(&bad, "com.example.hello");
        let joined = e.join("；");
        assert_eq!(joined.matches("可用的有").count(), 1, "可用清单只该出现一次：{joined}");
        assert!(joined.contains("a.b") && joined.contains("c.d"), "{joined}");
    }

    #[test]
    fn 空名字用目录名兜底且报错() {
        let bad = OK.replace("\"name\": \"示例插件\"", "\"name\": \"  \"");
        let e = errs_of(&bad, "com.example.hello");
        assert!(e.iter().any(|x| x.contains("name 不能为空")), "{e:?}");
    }
}

#[cfg(test)]
mod serve_tests {
    use super::*;

    /// 纯形状校验（不碰磁盘），和 tests 模块里那个同名工具一致
    fn errs_of(text: &str, dir: &str) -> Vec<String> {
        let m = Manifest::parse(text).expect("应当能解析");
        validate(&m, dir, None)
    }

    fn tmp_root(tag: &str) -> PathBuf {
        /* 每次调用一个独立目录。之前只按 tag + pid 命名，5 个用 fixture() 的测试
           共用同一个目录，并行时互相 remove_dir_all——偶发失败，而且报错看着和改动毫无关系
           （实测三次里挂一次：空路径按清单里的entry走 failed）。 */
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-plug-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fixture() -> PathBuf {
        let root = tmp_root("serve");
        let p = root.join("com.example.hello");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join(MANIFEST),
            r#"{"id":"com.example.hello","name":"x","version":"1","manifest_version":2,"surfaces":{"panel":{"entry":"ui.html"}}}"#,
        )
        .unwrap();
        std::fs::write(p.join("ui.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(root.join("secret.txt"), "nope").unwrap();
        root
    }

    #[test]
    fn 空路径按清单里的entry走() {
        let root = fixture();
        let (mime, body) = serve_in(&root, "/com.example.hello/").unwrap();
        assert_eq!(mime, "text/html; charset=utf-8");
        let html = String::from_utf8_lossy(&body).to_string();
        assert!(html.contains("<h1>hi</h1>"), "{html}");
        // 没有 doctype 的页面也会被插上拆牌脚本
        assert!(html.starts_with("<script>"), "{html}");
        // 不带尾斜杠也一样
        assert!(serve_in(&root, "/com.example.hello").is_ok());
    }

    #[test]
    fn 越界一律拒绝() {
        let root = fixture();
        for bad in [
            "/com.example.hello/../../secret.txt",
            "/com.example.hello//etc/passwd",
            "/com.example.hello/sub/../../../secret.txt",
            "/../x.html",
            "/nope/ui.html",
            "/com.example.hello/missing.html",
        ] {
            assert!(serve_in(&root, bad).is_err(), "{bad} 应当被拒");
        }
    }

    #[test]
    fn 目录不是文件() {
        let root = fixture();
        std::fs::create_dir_all(root.join("com.example.hello/sub")).unwrap();
        assert!(serve_in(&root, "/com.example.hello/sub").is_err());
    }

    #[test]
    fn 百分号转义() {
        assert_eq!(pct_decode("%E4%BD%A0"), "你");
        assert_eq!(pct_decode("a%20b"), "a b");
        // 坏掉的转义原样留着，不能因为一个坏字节把整页判死
        assert_eq!(pct_decode("100%"), "100%");
        assert_eq!(pct_decode("%zz"), "%zz");
    }

    #[test]
    fn 拆牌脚本插在doctype之后() {
        let src = "<!doctype html><html><body><script>var a=1</script></body></html>".to_string();
        let out = inject_strip(src);
        assert!(out.starts_with("<!doctype html><script>"), "doctype 必须留在最前面：{out}");
        // 顺序很关键：拆牌脚本要排在插件自己的代码之前
        let strip_at = out.find("__TAURI_INTERNALS__").unwrap();
        let plugin_at = out.find("var a=1").unwrap();
        assert!(strip_at < plugin_at, "拆牌必须早于插件代码：{out}");
    }

    #[test]
    fn 非html不插脚本() {
        let root = fixture();
        std::fs::write(root.join("com.example.hello/a.css"), "body{}").unwrap();
        let (mime, body) = serve_in(&root, "/com.example.hello/a.css").unwrap();
        assert!(mime.starts_with("text/css"));
        assert_eq!(String::from_utf8_lossy(&body), "body{}");
    }

    #[test]
    fn 模板生成后立刻是合法插件() {
        let root = tmp_root("tpl");
        let id = "com.test.scaffold";
        let d = create_template_in(&root, id, "脚手架测试", "blank").unwrap();

        // 该有的都得有：清单、入口、页面、SDK。缺一样模板就不是"能直接跑"的
        for f in [MANIFEST, "index.mjs", "ui.html"] {
            assert!(d.join(f).is_file(), "模板缺 {f}");
        }
        for f in ["index.js", "index.d.ts", "package.json"] {
            assert!(d.join("sdk").join(f).is_file(), "模板缺 sdk/{f}");
        }

        // 生成的清单必须过校验、目录名对得上——否则模板自带 bug
        let text = std::fs::read_to_string(d.join(MANIFEST)).unwrap();
        let m = Manifest::parse(&text).expect("模板清单要能解析");
        let errs = validate(&m, id, Some(&d));
        assert!(errs.is_empty(), "模板自带的清单就不合法：{errs:?}");
        assert_eq!(m.id, id, "清单 id 必须和目录名一致");
        assert_eq!(m.name, "脚手架测试");

        // 工具名不能带点：模型那边的工具名是下划线风格的标识符
        let tool = m.tools.first().expect("模板要带一个示例工具").name.clone();
        assert!(!tool.contains('.'), "工具名不该有点：{tool}");
        assert!(!tool.contains('-'), "工具名不该有短横线：{tool}");

        // 再生成一次要拒绝，别把用户改过的东西覆盖掉
        assert!(create_template_in(&root, id, "again", "blank").is_err());

        // id 非法要挡住，而不是建出一个扫不到的目录
        assert!(create_template_in(&root, "有中文", "x", "blank").is_err());
    }

    #[test]
    fn draft_tool_schema_is_checked(){
        let id="com.example.web";
        let mut m=serde_json::json!({"id":id,"name":"web","version":"1","manifest_version":2,
            "runtime":{"entry":"index.mjs"},"tools":[{"name":"website_write","description":"保存网页草稿",
            "execution":{"output":"document","duration":"long","continuation":{"field":"content","identity":["path"]}},
            "parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}]});
        let errors=errs_of(&m.to_string(),id);
        assert!(errors.is_empty(),"{errors:?}");
        m["tools"][0]["execution"]["continuation"]["identity"]=serde_json::json!(["content"]);
        assert!(errs_of(&m.to_string(),id).iter().any(|s|s.contains("续写")));
    }

    #[test]
    fn 工具声明的基础校验() {
        let base = |tools: &str| {
            format!(
                r#"{{"id":"com.example.hello","name":"x","version":"1","manifest_version":2,
                    "capabilities":["device.read"],"tools":{tools}}}"#
            )
        };
        // 合法
        let ok = base(r#"[{"name":"my_todo","description":"读待办","parameters":{"type":"object","properties":{}}}]"#);
        assert!(errs_of(&ok, "com.example.hello").is_empty());

        // 和内置工具重名：模型会把两个一起看，最后不知道该把结果给谁
        let dup = base(r#"[{"name":"tap","description":"x"}]"#);
        assert!(errs_of(&dup, "com.example.hello").iter().any(|e| e.contains("内置工具重名")), "要挡住重名");

        // 名字格式
        for bad in ["Tap", "my-tool", "ab", "_lead", "trail_", "a__b"] {
            let t = base(&format!(r#"[{{"name":"{bad}","description":"x"}}]"#));
            assert!(
                errs_of(&t, "com.example.hello").iter().any(|e| e.contains("工具名")),
                "{bad} 应当被拒"
            );
        }

        // 零能力的工具是合法的：store 出现之后，一个只读写自己数据的任务清单
        // 就是零能力。逼它申请 device.read 才是误导用户。
        let no_cap = r#"{"id":"com.example.hello","name":"x","version":"1","manifest_version":2,
            "tools":[{"name":"my_todo","description":"x"}]}"#;
        assert!(errs_of(no_cap, "com.example.hello").is_empty(), "零能力的工具不该被判错");

        // schema 写错
        let bad_schema = base(r#"[{"name":"my_todo","description":"x","parameters":{"properties":{}}}]"#);
        assert!(errs_of(&bad_schema, "com.example.hello").iter().any(|e| e.contains("type")), "缺 type 要报");
        let not_obj = base(r#"[{"name":"my_todo","description":"x","parameters":"oops"}]"#);
        assert!(errs_of(&not_obj, "com.example.hello").iter().any(|e| e.contains("JSON 对象")), "非对象要报");
    }

    #[test]
    fn 同一个插件里工具不能重名() {
        let t = r#"{"id":"com.example.hello","name":"x","version":"1","manifest_version":2,
            "capabilities":["device.read"],
            "tools":[{"name":"my_todo","description":"x"},{"name":"my_todo","description":"y"}]}"#;
        assert!(errs_of(t, "com.example.hello").iter().any(|e| e.contains("声明了两次")));
    }

    #[test]
    fn 只收集已启用且无错插件的工具() {
        let root = tmp_root("tools");
        let mk = |id: &str, tools: &str| {
            let d = root.join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join(MANIFEST),
                format!(
                    r#"{{"id":"{id}","name":"{id}","version":"1","manifest_version":2,
                        "capabilities":["device.read"],"tools":{tools}}}"#
                ),
            )
            .unwrap();
        };
        mk("com.a", r#"[{"name":"tool_a","description":"A"}]"#);
        mk("com.b", r#"[{"name":"tool_b","description":"B"}]"#);
        // 两个插件抢同一个名字：只能留一个，否则模型会随机挑
        mk("com.c", r#"[{"name":"tool_a","description":"C 的 A"}]"#);
        // 清单坏了的插件，工具不该出现
        mk("com.bad", r#"[{"name":"tool_x","description":""}]"#);

        let mut on: HashSet<String> = HashSet::new();
        on.insert("com.a".into());
        on.insert("com.b".into());
        on.insert("com.c".into());
        let got = plugin_tools_in(&root, &on);
        let names: Vec<&str> = got.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["tool_a", "tool_b"], "去重后应当只剩两个：{names:?}");
        // 按目录名排序，先到先得：com.a 赢了
        assert_eq!(got[0].plugin, "com.a");

        // 没启用的一个都不给
        let empty: HashSet<String> = HashSet::new();
        assert!(plugin_tools_in(&root, &empty).is_empty());
    }

    #[test]
    fn mime按扩展名() {
        assert!(mime_of("a.html").starts_with("text/html"));
        assert!(mime_of("a.JSON").starts_with("application/json"));
        assert_eq!(mime_of("a.bin"), "application/octet-stream");
        assert_eq!(mime_of("noext"), "application/octet-stream");
    }
}

#[cfg(test)]
mod manifest_v2_tests {
    use super::{validate, Manifest};

    /// 解析 + 校验，base 传 None（纯形状校验，不碰磁盘）
    fn check(body: &str) -> Vec<String> {
        let m = Manifest::parse(body).expect("应当能解析");
        validate(&m, "com.example.v2", None)
    }

    fn errs_contain(errs: &[String], needle: &str) -> bool {
        errs.iter().any(|e| e.contains(needle))
    }

    /// v1 已经删除。带顶层 entry 的清单在解析阶段就会被 `deny_unknown_fields` 拒掉，
    /// 这条盯的是"拒得清楚"：用户要知道是格式变了，而不是自己写错了什么。
    #[test]
    fn v1清单被拒且提示怎么迁移() {
        let e = Manifest::parse(
            r#"{"id":"com.example.v2","name":"老插件","version":"1.0.0","entry":"ui.html"}"#,
        )
        .expect_err("顶层 entry 不该再被接受");
        assert!(e.contains("entry"), "要点名是哪个字段：{e}");
    }

    /// 写了 manifest_version: 1 的，要给迁移指引而不是"格式不认识"。
    #[test]
    fn 写版本1时给出迁移指引() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":1,
                "surfaces":{"panel":{"entry":"ui.html"}}}"#,
        );
        assert!(errs_contain(&errs, "清单 v1 已不再支持"), "{errs:?}");
        assert!(errs_contain(&errs, "surfaces.panel.entry"), "{errs:?}");
    }

    /// 没有 runtime 不是错误——它只是「纯界面插件」，不是「写错了」。
    /// 这条要是误报，所有 v1 插件装上来就会先看到一条红字。
    #[test]
    fn 没有runtime不算错() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "surfaces":{"overlay":{"entry":"o.html"}}}"#,
        );
        assert!(!errs_contain(&errs, "runtime"), "{errs:?}");
    }

    #[test]
    fn 未知的面被拒并且说清楚() {
        let e = Manifest::parse(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "surfaces":{"banner":{}}}"#,
        )
        .expect_err("banner 不该被接受");
        assert!(e.contains("banner"), "要点名是哪个字段：{e}");
    }

    /// 插件比宿主新时，要告诉用户"去升级 Qgenie"，而不是"你的插件写错了"。
    /// 这两件事的处理方向相反，共用一句错误会让人白改一遍清单。
    #[test]
    fn 清单版本高于宿主时提示升级宿主() {
        let errs = check(
            r#"{"id":"com.example.v3","name":"x","version":"1","manifest_version":3}"#,
        );
        assert!(errs_contain(&errs, "升级 Qgenie"), "{errs:?}");
        assert!(
            !errs_contain(&errs, "这一版支持 1 和 2"),
            "不该再退回旧文案：{errs:?}"
        );
    }

    /// 版本号 0 是"没写/写错"，和"插件太新"是两回事。
    #[test]
    fn 清单版本为零时说的是写法问题() {
        let errs = check(
            r#"{"id":"com.example.v0","name":"x","version":"1","manifest_version":0}"#,
        );
        assert!(errs_contain(&errs, "必须写 2"), "{errs:?}");
    }

    #[test]
    fn 右键菜单仅限交互叠层并校验动作与文字() {
        let valid = r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
            "surfaces":{"overlay":{"entry":"o.html","interactive":true}},
            "contributes":{"context_menu":[{"label":"隐藏","action":"toggle:overlay"}]}}"#;
        assert!(check(valid).is_empty());
        assert!(check(&valid.replace("interactive", "draggable")).is_empty());
        for (from, to, expected) in [
            ("true", "false", "interactive"),
            ("隐藏", "  ", "label"),
            ("隐藏", "12345678901234567", "label"),
            ("toggle:overlay", "open:panel", "surfaces.panel"),
            ("toggle:overlay", "open:settings", "surfaces.settings"),
            ("toggle:overlay", "toggle:dock", "surfaces.dock"),
            ("toggle:overlay", "rpc:fish.pet", "runtime"),
            ("toggle:overlay", "rpc:", "action"),
            ("toggle:overlay", "open:device", "action"),
        ] {
            let errs = check(&valid.replace(from, to));
            assert!(errs_contain(&errs, expected), "{errs:?}");
        }
        let item = r#"{"label":"隐藏","action":"toggle:overlay"}"#;
        assert!(errs_contain(&check(&valid.replace(item, &[item; 9].join(","))), "8 项"));
        assert!(Manifest::parse(&valid.replace("\"label\"", "\"html\"")).is_err());
    }

    #[test]
    fn overlay不接受位置参数() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "surfaces":{"overlay":{"entry":"o.html","anchor":"left"}}}"#,
        );
        assert!(errs_contain(&errs, "overlay 面不接受 anchor"), "{errs:?}");
    }

    #[test]
    fn dock的锚点和宽度有范围() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "surfaces":{"dock":{"entry":"d.html","anchor":"top","width":50}}}"#,
        );
        assert!(errs_contain(&errs, "dock.anchor"), "{errs:?}");
        assert!(errs_contain(&errs, "dock.width"), "{errs:?}");
    }

    #[test]
    fn dock必须有独立入口() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "surfaces":{"dock":{}}}"#,
        );
        assert!(errs_contain(&errs, "dock 面，但没给 entry"), "{errs:?}");
    }

    #[test]
    /// 退回顶层 entry 的写法已经删掉：面板必须有独立入口。
    /// 两个"入口在哪"的答案会让卸载/重载时的行为说不清。
    fn panel必须有独立入口() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "surfaces":{"panel":{}}}"#,
        );
        assert!(errs_contain(&errs, "panel 面，但没给 entry"), "{errs:?}");
    }

    #[test]
    fn runtime只认node且入口必须是js() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "runtime":{"entry":"main.py","language":"python"}}"#,
        );
        assert!(errs_contain(&errs, "runtime.language"), "{errs:?}");
        assert!(errs_contain(&errs, "扩展名不对"), "{errs:?}");
    }

    #[test]
    fn 入口不能穿越目录() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "runtime":{"entry":"../evil.js"}}"#,
        );
        assert!(errs_contain(&errs, "只能是插件目录内的相对路径"), "{errs:?}");
    }

    #[test]
    fn 不能顶替宿主服务也不能依赖成环() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,
                "provides":["device","mine"],"inject":["mine"]}"#,
        );
        assert!(errs_contain(&errs, "宿主保留的"), "{errs:?}");
        assert!(errs_contain(&errs, "依赖成环"), "{errs:?}");
    }

    #[test]
    fn config必须是对象() {
        let errs = check(
            r#"{"id":"com.example.v2","name":"x","version":"1","manifest_version":2,"config":42}"#,
        );
        assert!(errs_contain(&errs, "config 必须是一个对象"), "{errs:?}");
    }

    #[test]
    fn 一份完整的v2清单没有错() {
        let errs = check(
            r#"{
                "id":"com.example.v2","name":"日记","version":"0.1.0","manifest_version":2,
                "runtime":{"entry":"runtime/index.js"},
                "surfaces":{
                    "panel":{"entry":"ui/panel.html"},
                    "dock":{"entry":"ui/dock.html","anchor":"right","width":200}
                },
                "provides":["diary"],
                "inject":["store"],
                "config":{"fontSize":{"type":"number","default":13}},
                "capabilities":[{"id":"fs.read","why":"读自己的数据"}]
            }"#,
        );
        assert!(errs.is_empty(), "{errs:?}");
    }
}

#[cfg(test)]
mod package_tests {
    use super::copy_tree;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-pkg-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn 拷贝时跳过开发产物() {
        let src = tmp("src");
        fs::write(src.join("manifest.json"), "{}").unwrap();
        fs::create_dir_all(src.join("ui")).unwrap();
        fs::write(src.join("ui").join("index.html"), "hi").unwrap();
        for skip in ["node_modules", "target", ".git"] {
            fs::create_dir_all(src.join(skip)).unwrap();
            fs::write(src.join(skip).join("junk.txt"), "junk").unwrap();
        }
        let dst = tmp("dst");
        let mut st = (0usize, 0u64);
        copy_tree(&src, &dst, &mut st).unwrap();

        assert!(dst.join("manifest.json").is_file());
        assert!(dst.join("ui").join("index.html").is_file());
        for skip in ["node_modules", "target", ".git"] {
            assert!(!dst.join(skip).exists(), "{skip} 不该被拷进来");
        }
        assert_eq!(st.0, 2, "只该数到两个真文件");
    }

    /// 上限不是"安全"而是"别让用户随手把一个几万文件的仓库装成插件"：
    /// 拷到一半失败会留下半个插件目录，比直接拒绝难收拾得多。
    #[test]
    fn 文件太多会被拒() {
        let src = tmp("many");
        for i in 0..(super::COPY_MAX_FILES + 5) {
            fs::write(src.join(format!("f{i}.txt")), "x").unwrap();
        }
        let dst = tmp("many-dst");
        let mut st = (0usize, 0u64);
        let e = copy_tree(&src, &dst, &mut st).expect_err("应当拒绝");
        assert!(e.contains("文件超过"), "{e}");
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 类型对不上的要说清是哪个字段() {
        let spec = json!({"type":"number","min":8,"max":32});
        let e = field_error("fontSize", &spec, &json!("大")).unwrap();
        assert!(e.contains("fontSize"), "{e}");
        assert!(e.contains("number"), "{e}");
    }

    #[test]
    fn 数值范围被挡住() {
        let spec = json!({"type":"number","min":8,"max":32});
        assert!(field_error("size", &spec, &json!(4)).unwrap().contains("太小"));
        assert!(field_error("size", &spec, &json!(99)).unwrap().contains("太大"));
        assert!(field_error("size", &spec, &json!(13)).is_none());
    }

    #[test]
    fn 枚举只认声明过的值() {
        let spec = json!({"type":"enum","values":["left","right"]});
        assert!(field_error("side", &spec, &json!("top")).is_some());
        assert!(field_error("side", &spec, &json!("left")).is_none());
    }

    #[test]
    fn 字符串长度有上限() {
        let spec = json!({"type":"string","max_len":3});
        assert!(field_error("s", &spec, &json!("abcd")).unwrap().contains("太长"));
        assert!(field_error("s", &spec, &json!("abc")).is_none());
    }

    /// 清单里的声明本身也要能挡住写错——否则"默认值类型不对"这种错
    /// 会一路带到用户面前，表现成"怎么填都不对"
    #[test]
    fn 声明写错要在清单阶段就报() {
        assert!(schema_spec_ok(&json!({"type":"number"})).is_ok());
        assert!(schema_spec_ok(&json!({"type":"color"})).is_err());
        assert!(schema_spec_ok(&json!({"type":"number","default":"13"})).is_err());
        assert!(schema_spec_ok(&json!({"type":"enum","values":[]})).is_err());
        assert!(schema_spec_ok(&json!({"type":"enum","values":["a"],"default":"b"})).is_err());
        assert!(schema_spec_ok(&json!("number")).is_err());
    }
}

#[cfg(test)]
mod approval_tests {
    use super::*;

    fn v(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// 闸门拿到的必须是交集：只声明没批准 → 不给；只批准没声明 → 也不给。
    /// 这是 P5-1 的核心判据，写反任何一边都等于授权页没做。
    #[test]
    fn 授权只给声明与批准的交集() {
        let declared = v(&["device.read", "device.input"]);
        let approved = v(&["device.input", "device.shell"]);
        assert_eq!(granted_from(&declared, &approved), v(&["device.input"]));
    }

    /// 清单删掉的能力不能因为旧批准复活。
    #[test]
    fn 清单删掉的能力不会因为旧批准复活() {
        let declared = v(&["device.read"]);
        let approved = v(&["device.read", "fs.execute"]);
        assert_eq!(granted_from(&declared, &approved), v(&["device.read"]));
    }

    /// 全部拒绝是合法状态：交集为空，插件照跑，调用由闸门拒绝。
    #[test]
    fn 全部拒绝得到空授权而不是错误() {
        let declared = v(&["device.read"]);
        assert!(granted_from(&declared, &[]).is_empty());
        assert_eq!(approval_need(&declared, &[]), declared);
    }

    /// "还差几条没批"和交集必须是互补的，不能一边说全批了、另一边又拒。
    #[test]
    fn 待授权清单与交集互补() {
        let declared = v(&["device.read", "device.input", "fs.write"]);
        let approved = v(&["device.read"]);
        let need = approval_need(&declared, &approved);
        let granted = granted_from(&declared, &approved);
        assert_eq!(need, v(&["device.input", "fs.write"]));
        assert_eq!(need.len() + granted.len(), declared.len());
    }

    fn rec(at: u64, method: &str, cap: &str, ok: bool) -> crate::runtime::CallRec {
        crate::runtime::CallRec {
            at,
            method: method.to_string(),
            cap: cap.to_string(),
            ok,
            code: if ok { String::new() } else { "forbidden".to_string() },
        }
    }

    /// 聚合只数能力调用：插件自己的 ui.xxx 方法不该出现在能力统计里，
    /// 否则"声明了没用"会把它们也算成用过。
    #[test]
    fn 调用统计只认有归属的能力() {
        let calls = vec![
            rec(100, "device.list", "device.read", true),
            rec(200, "device.list", "device.read", true),
            rec(300, "ui.refresh", "", true),
            rec(400, "device.tap", "device.input", false),
        ];
        let counts = count_caps(&calls);
        assert_eq!(counts.get("device.read"), Some(&(2, 200)));
        assert_eq!(counts.get("device.input"), Some(&(1, 400)));
        assert!(!counts.contains_key(""));
    }

    /// 没调用过的能力要能列出来。这条是"声明了没用"的判据。
    #[test]
    fn 没用过的能力会被列出来() {
        let calls = vec![rec(100, "device.list", "device.read", true)];
        let declared = v(&["device.read", "fs.write"]);
        let counts = count_caps(&calls);
        let unused: Vec<String> = declared
            .iter()
            .filter(|c| !counts.contains_key(*c))
            .cloned()
            .collect();
        assert_eq!(unused, v(&["fs.write"]));
    }

    /// 阈值边界：5 个不提示、6 个提示；200MB 不提示、251MB 提示。
    /// 提示文案必须带数字，用户才知道"关几个"大概能省多少。
    #[test]
    fn 运行时插件到阈值才提示内存() {
        assert!(memory_warning(5, 200).is_none());
        let w = memory_warning(6, 200).expect("6 个应当提示");
        assert!(w.contains('6') && w.contains("200"), "{w}");
        assert!(memory_warning(2, 251).is_some(), "总量超线也要提示");
        assert!(memory_warning(0, 0).is_none());
    }
}

#[cfg(test)]
mod example_tests {
    use super::*;

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-ex-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn workshop_seed_has_no_external_runtime(){
        let root=tmp_root("workshop");
        ensure_official_seeded_in(&root).unwrap();
        let folder=root.join(WORKSHOP);
        let m=Manifest::parse(&std::fs::read_to_string(folder.join(MANIFEST)).unwrap()).unwrap();
        assert!(validate(&m,WORKSHOP,Some(&folder)).is_empty());
        assert!(m.capabilities.is_empty()&&folder.join("SKILL.md").is_file());
        assert_eq!(ensure_official_seeded_in(&root).unwrap(),0);
    }
    #[test]
    fn 主题工坊升级保留状态与调用记录且不增加权限() {
        let base = tmp_root("theme-migration");
        let root = base.join("plugins");
        let old = "com.plinth.themes";
        let new = "com.qgenie.themes";
        let data = base.join("data/plugins");
        std::fs::create_dir_all(data.join(old)).unwrap();
        std::fs::write(data.join(old).join("calls.json"), "[]").unwrap();
        std::fs::create_dir_all(root.join(old)).unwrap();
        std::fs::write(root.join(old).join(MANIFEST), EX_THEME_MANIFEST.replace("__ID__",old)
            .replace("__NAME__","主题工坊").replace("1.1.0","1.0.0")).unwrap();
        std::fs::create_dir_all(base.join("data/config")).unwrap();
        let state = base.join("data/config/plugins.json");
        std::fs::write(&state,r#"{"enabled":["com.plinth.themes","demo"],"approved":{"com.plinth.themes":["host.theme","other"]}}"#).unwrap();
        ensure_official_seeded_in(&root).unwrap();
        migrate_theme(&root).unwrap();
        migrate_theme(&root).unwrap();
        let s:State = serde_json::from_slice(&std::fs::read(state).unwrap()).unwrap();
        assert_eq!(s.enabled, [new, "demo"]);
        assert_eq!(s.approved[new], ["host.theme"]);
        assert!(!root.join(old).exists());
        assert!(data.join(new).join("calls.json").exists());
        let m = Manifest::parse(&std::fs::read_to_string(root.join(new).join(MANIFEST)).unwrap()).unwrap();
        assert!(is_official_id(&m.id));
        assert_eq!(m.author,"Qgenie");
        assert!(validate(&m,new,Some(&root.join(new))).is_empty());
        std::fs::remove_dir_all(base).unwrap();
    }

    /// 每个示例都必须**自己就是合法插件**。
    /// 示例是作者抄的第一份代码，它要是有毛病，会被抄进几十个插件里。
    #[test]
    fn 四个模板都能生成合法插件() {
        for kind in ["blank", "theme", "tasks", "pulse"] {
            let root = tmp_root(kind);
            let id = format!("com.test.{kind}");
            let d = create_template_in(&root, &id, "示例", kind)
                .unwrap_or_else(|e| panic!("{kind} 生成失败：{e}"));

            let text = std::fs::read_to_string(d.join(MANIFEST)).unwrap();
            let m = Manifest::parse(&text).unwrap_or_else(|e| panic!("{kind} 清单解析失败：{e}"));
            let errs = validate(&m, &id, Some(&d));
            assert!(errs.is_empty(), "{kind} 的清单不合法：{errs:?}");

            // 清单里提到的每个入口文件都得真的存在
            let mut wanted: Vec<String> = Vec::new();
            if let Some(s) = &m.surfaces {
                for e in [
                    s.panel.as_ref().map(|x| x.entry.clone()),
                    s.overlay.as_ref().map(|x| x.entry.clone()),
                    s.dock.as_ref().map(|x| x.entry.clone()),
                ]
                .into_iter()
                .flatten()
                {
                    wanted.push(e);
                }
            }
            if let Some(r) = &m.runtime {
                wanted.push(r.entry.clone());
            }
            for f in wanted {
                assert!(d.join(&f).is_file(), "{kind} 缺入口文件 {f}");
            }

            // 有运行时的示例必须带 SDK，否则作者抄过去跑不起来
            if m.runtime.is_some() {
                assert!(d.join("sdk/index.js").is_file(), "{kind} 没带 SDK");
            }
        }
    }

    /// 宿主认哪些主题 token，只有 src/main.js 里那几张表说了算。
    /// 测试直接读前端源码，而不是在 Rust 里再抄一份清单——抄一份就会和示例一起漂。
    fn host_theme_tokens() -> Vec<String> {
        let js = include_str!("../../src/main.js");
        let mut out = Vec::new();
        for name in ["THEME_COLORS", "THEME_LENGTHS", "THEME_FX_LEN", "THEME_FX_TIME"] {
            let head = format!("const {name} = [");
            let start = js
                .find(&head)
                .unwrap_or_else(|| panic!("main.js 里找不到 {name}"))
                + head.len();
            let end = start + js[start..].find("];").expect("token 表没有闭合");
            for piece in js[start..end].split('\'').skip(1).step_by(2) {
                out.push(piece.to_string());
            }
        }
        out
    }

    /// 主题示例发的颜色名必须是宿主白名单里的（包含表单输入与全部内置双模式预设）。
    /// P4 的写错法：示例发 accent / bg / fg，宿主只认 --agent / --bg / --text，
    /// 点「应用」全被拒；示例又用 alert 报错（sandbox 没 allow-modals，弹不出来），
    /// 用户看到的就是"主题包不起作用"。
    #[test]
    fn 主题示例只发宿主认识的颜色名() {
        let host = host_theme_tokens();
        let mut seen = Vec::new();
        for part in EX_THEME_PAGE.split("data-token=\"").skip(1) {
            seen.push(part.split('"').next().expect("data-token 没有闭合").to_string());
        }
        assert!(seen.len() >= 3, "主题示例至少应有三个颜色输入");
        for t in &seen {
            assert!(host.contains(t), "主题示例表单发了宿主不认识的 token：{t}");
        }
        // 同时核对预设表（PRESETS / RADIUS_PRESETS / FX_PRESETS）里的全部 '--xxx' token 名
        let script = EX_THEME_PAGE.split("<script>").nth(1).expect("主题示例缺少 script");
        let mut preset_tokens = 0usize;
        for part in script.split("'--").skip(1) {
            let name = format!("--{}", part.split('\'').next().expect("token 字面量未闭合"));
            assert!(host.contains(&name), "主题示例预设里出现宿主不认识的 token：{name}");
            preset_tokens += 1;
        }
        assert!(preset_tokens >= 30, "完整主题包示例应包含完整双模式 token，实际只有 {preset_tokens}");
    }

    /// v2 的界面入口只写在 surfaces.panel.entry 里；前端只认顶层 entry 的话，
    /// 三个示例连「打开」按钮都不会出现，主题包根本打不开。
    #[test]
    fn 前端打开面板时会回退到面板入口() {
        let js = include_str!("../../src/main.js");
        assert!(js.contains("function panelEntry(p)"), "前端缺少 panelEntry 回退");
        for fname in ["function openPlugin(", "function plugRow(", "function reloadPlugFrame("] {
            let body = js
                .split(fname)
                .nth(1)
                .unwrap_or_else(|| panic!("main.js 里找不到 {fname}"))
                .split("\nfunction ")
                .next()
                .unwrap();
            assert!(body.contains("panelEntry("), "{fname} 没有走面板入口回退");
        }
    }

    /// 示例按 {tokens:{...}} 调 theme.apply；接口若只吃裸 token 表，
    /// tokens 会被当成一个颜色的名字，三条全被拒。
    #[test]
    fn 主题接口认得_tokens_包一层() {
        let js = include_str!("../../src/main.js");
        let body = js
            .split("'theme.apply'")
            .nth(1)
            .expect("main.js 里找不到 theme.apply")
            .split("'theme.reset'")
            .next()
            .unwrap();
        assert!(body.contains("args.tokens"), "theme.apply 没有解包 tokens 参数");
    }

    #[test]
    fn 性能悬浮窗插件模板生成与清单校验全通过() {
        let root = std::env::temp_dir().join(format!(
            "qgenie_perf_hud_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let dir = create_template_in(&root, "com.qgenie.perf-hud", "性能悬浮窗", "perf-hud")
            .expect("perf-hud 模板创建失败");
        assert!(dir.join("manifest.json").is_file());
        assert!(dir.join("index.mjs").is_file());
        assert!(dir.join("overlay.html").is_file());
        assert!(dir.join("ui.html").is_file());
        assert!(dir.join("sdk/index.js").is_file());

        let raw = std::fs::read_to_string(dir.join(MANIFEST)).unwrap();
        let m = Manifest::parse(&raw).expect("perf-hud manifest 解析失败");
        let errs = validate(&m, "com.qgenie.perf-hud", Some(&dir));
        assert!(errs.is_empty(), "perf-hud 清单校验失败: {:?}", errs);
        assert_eq!(m.id, "com.qgenie.perf-hud");
        let surf = m.surfaces.as_ref().expect("缺少 surfaces");
        assert_eq!(surf.overlay.as_ref().unwrap().entry, "overlay.html");
        let ov = surf.overlay.as_ref().unwrap();
        assert_eq!(ov.auto_mount, Some(true));
        assert_eq!(ov.scope, "stage");
        assert!(ov.draggable && !ov.interactive);
        assert_eq!(surf.settings.as_ref().unwrap().entry, "ui.html");
        assert_eq!(surf.settings.as_ref().unwrap().title, "性能悬浮窗");
        assert_eq!(surf.panel.as_ref().unwrap().entry, "ui.html");
        let btns = &m.contributes.as_ref().expect("缺少 contributes").buttons;
        assert_eq!(btns.len(), 2);
        assert_eq!(btns[0].slot, "stage.head");
        assert_eq!(btns[0].action, "toggle:overlay");
        assert_eq!(btns[1].slot, "stage.devbar");
        assert_eq!(btns[1].action, "open:settings");
        assert!(m.runtime.is_some());
        assert!(!schema_of(&m).is_empty());
        let cap_ids: Vec<&str> = m.capabilities.iter().map(|c| c.id()).collect();
        assert_eq!(cap_ids, vec!["device.read"]);

        // 非法按钮 slot/action 必须被校验拦截
        let bad_json = r#"{
            "manifest_version": 2,
            "id": "com.test.badbtn",
            "name": "Bad",
            "version": "0.1.0",
            "contributes": {
                "buttons": [{ "id": "b1", "slot": "unknown.slot", "action": "open:settings" }]
            }
        }"#;
        let bad_m = Manifest::parse(bad_json).unwrap();
        let bad_errs = validate(&bad_m, "com.test.badbtn", None);
        assert!(bad_errs.iter().any(|e| e.contains("slot")), "应拦截非法 slot: {:?}", bad_errs);
        assert!(bad_errs.iter().any(|e| e.contains("surfaces.settings")), "应拦截未声明 settings 的按钮: {:?}", bad_errs);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 官方大肥鱼示例插件模板能生成并通过清单校验且三视图可访问() {
        let root = std::env::temp_dir().join(format!(
            "qgenie_big_fat_fish_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let dir = create_template_in(&root, "com.qgenie.big-fat-fish", "大肥鱼", "big-fat-fish")
            .expect("big-fat-fish 模板创建失败");
        assert!(dir.join("manifest.json").is_file());
        assert!(dir.join("index.mjs").is_file());
        assert!(dir.join("overlay.html").is_file());
        assert!(dir.join("ui.html").is_file());
        let manifest = dir.join("manifest.json");
        let bundled = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, bundled.replace("1.1.0", "1.0.3")).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/user.json"), "kept").unwrap();
        std::fs::write(dir.join("index.mjs"), "old").unwrap();
        ensure_official_seeded_in(&root).unwrap();
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), bundled);
        assert_eq!(std::fs::read_to_string(dir.join("index.mjs")).unwrap(), EX_FISH_INDEX);
        assert_eq!(std::fs::read_to_string(dir.join("data/user.json")).unwrap(), "kept");
        for png in ["assets/fish_front.png", "assets/fish_sleep.png", "assets/fish_side.png", "assets/fish_back.png"] {
            assert!(dir.join(png).is_file(), "缺少立绘资源 {png}");
            let (mime, bytes) = serve_in(&root, &format!("/com.qgenie.big-fat-fish/{png}"))
                .expect("serve_in 应能返回三视图 PNG");
            assert_eq!(mime, "image/png");
            assert!(bytes.starts_with(&[137, 80, 78, 71]), "{png} 不是合法 PNG");
        }
        let raw = std::fs::read_to_string(dir.join(MANIFEST)).unwrap();
        let m = Manifest::parse(&raw).expect("big-fat-fish manifest 解析失败");
        let errs = validate(&m, "com.qgenie.big-fat-fish", Some(&dir));
        assert!(errs.is_empty(), "big-fat-fish 清单校验失败: {:?}", errs);
        let surf = m.surfaces.as_ref().expect("缺少 surfaces");
        let ov = surf.overlay.as_ref().unwrap();
        assert_eq!(ov.auto_mount, Some(true));
        assert_eq!(ov.scope, "stage");
        assert!(ov.interactive && !ov.draggable);
        let mut invalid = Manifest::parse(&raw).unwrap();
        invalid.surfaces.as_mut().unwrap().overlay.as_mut().unwrap().draggable = true;
        assert!(validate(&invalid, "com.qgenie.big-fat-fish", Some(&dir))
            .iter().any(|err| err.contains("draggable 与 interactive")));
        assert_eq!(surf.settings.as_ref().unwrap().entry, "ui.html");
        let cap_ids: Vec<&str> = m.capabilities.iter().map(|c| c.id()).collect();
        assert!(cap_ids.contains(&"agent.invoke"));
        assert!(cap_ids.contains(&"device.read"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
