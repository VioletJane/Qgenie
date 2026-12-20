//! Agent 配置存储 + 文件选择。
//!
//! 配置放在 `data/config/agent.json`：
//!   · 模型列表（含 API Key）
//!   · 当前选中的模型
//!   · 权限档位
//!
//! 关于密钥：**API Key 只存在后端**，绝不通过 IPC 回传给前端。
//! 前端调 `agent_config_get` 拿到的是 `has_key: true/false`，不是明文。
//! 这样即使用户开着 devtools 也看不到密钥。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 一个模型配置。
/// 一个模型配置。
///
/// `rename_all = "camelCase"` 是因为前端 JS 习惯用 baseUrl/apiKey，
/// 而 Rust 侧用 snake_case。不统一会导致前端传的字段被静默丢弃
/// （实测踩过：Key 传了但落盘是空的）。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ModelCfg {
    pub id: String,
    pub name: String,
    /// 提供商标识：内置 14 家（deepseek / qwen / kimi / ...）或自定义 Provider ID（如 acme-gateway）
    #[serde(default)]
    pub provider: String,
    /// 提供商显示名称（如 DeepSeek / 通义千问 / 自定义网关名）
    #[serde(default)]
    pub provider_name: String,
    /// 接口协议：openai_chat / openai_responses / anthropic / gemini
    #[serde(default)]
    pub protocol: String,
    /// 例如 https://api.deepseek.com/v1
    #[serde(default)]
    pub base_url: String,
    /// 端点支持的模型 id，例如 deepseek-chat
    #[serde(default)]
    pub model: String,
    /// 明文密钥。
    ///
    /// 注意：**不能**加 `skip_serializing`——那会导致连写磁盘也跳过，
    /// 实测出现过 Key 完全没存的 bug。脱敏是在 `view()` 里做的，
    /// 序列化给前端时用 ModelView 而不是这个结构。
    #[serde(default)]
    pub api_key: String,
    /// 前端可见的元信息，例如 "deepseek-chat · DeepSeek"
    #[serde(default)]
    pub meta: String,
    /// 推理等级：""（自动/不传）| "none" | "low" | "medium" | "high"
    #[serde(default)]
    pub reasoning_effort: String,
    /// 该模型单独配置的会话上下文预算（token）。
    /// 0 = 自动（优先用端点返回的实际窗口，否则用模型默认窗口，不乘百分比）。
    #[serde(default)]
    pub ctx_budget: u64,
    #[serde(default)]
    pub max_output: u32,
    #[serde(default)]
    pub compact_percent: u8,
    #[serde(default)]
    pub detected_output: Option<u32>,
    /// 从模型端点探测到的真实上下文窗口（token）。
    #[serde(default)]
    pub detected_context: Option<u64>,
}

impl ModelCfg {
    pub fn output_limit(&self) -> u32 {
        match (self.max_output, self.detected_output.unwrap_or(0)) {
            (a, 0) | (0, a) => a,
            (a, b) => a.min(b),
        }
    }
}

/// 自定义模型 API 提供商目录里的单个模型条目。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CatalogModelEntry {
    pub id: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub ctx_budget: Option<u64>,
    #[serde(default)]
    pub max_output: u32,
    #[serde(default)]
    pub compact_percent: u8,
    #[serde(default)]
    pub detected_output: Option<u32>,
    #[serde(default)]
    pub detected_context: Option<u64>,
}

/// 自定义模型 API 提供商（支持多模型目录 + 4 种协议，密钥同样仅存在后端）。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CustomProviderCfg {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default)]
    pub ctx_budget: u64,
    #[serde(default)]
    pub models: Vec<CatalogModelEntry>,
}

/// 磁盘上完整的配置。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentConfig {
    #[serde(default)]
    pub models: Vec<ModelCfg>,
    #[serde(default)]
    pub custom_providers: Vec<CustomProviderCfg>,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub plugin_models: std::collections::BTreeMap<String,String>,
    /// view / workspace / full
    #[serde(default = "default_perm")]
    pub permission: String,
    /// 工作模式：general（日常通用）/ debug（Android 调试排障）
    #[serde(default = "default_mode")]
    pub mode: String,
    /// 开发者模式：false=普通日常模式（Agent 用通俗日常语言回复），true=开发者模式（允许技术细节与调试排障）
    #[serde(default)]
    pub dev_mode: bool,
    /// 单步超时（秒）。用于模型请求的 网络时限和审批等待上限。
    #[serde(default = "default_step_timeout")]
    pub step_timeout: u64,
    /// 普通读屏：true 实时构树，false 允许助手复用未失效的短时快照
    #[serde(default = "default_tree_fresh")]
    pub tree_fresh: bool,
}

/// 默认档位。
///
/// 为什么不是 `full`：`full` 会放行 `device_mutate`（关 WLAN、改设置、开蓝牙
/// 这类会改变设备状态的操作），也就是默认情况下「关掉 WLAN」不会弹审批。
/// 审批闸门存在的意义就是不让人在不知情时丢连接，所以默认必须是拦得住的那一档。
fn default_perm() -> String {
    "workspace".into()
}

fn default_mode() -> String {
    "general".into()
}

/// 模型请求和审批等待各自使用此上限。
pub(crate) fn default_step_timeout() -> u64 {
    90
}

fn default_tree_fresh() -> bool {
    true
}

/// 手写 Default 而不是 derive：bool 的 derive 默认值是 false，
/// 会让「感知策略」在首次运行时落到「优先用缓存」——那不是想要的默认。
impl Default for AgentConfig {
    fn default() -> Self {
        AgentConfig {
            models: Vec::new(),
            custom_providers: Vec::new(),
            model_id: String::new(),
            plugin_models: Default::default(),
            permission: default_perm(),
            mode: default_mode(),
            dev_mode: false,
            step_timeout: default_step_timeout(),
            tree_fresh: default_tree_fresh(),
        }
    }
}

/// 给前端看的版本：把 api_key 换成 has_key 布尔值。
#[derive(Serialize, Clone, Debug)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub provider_name: String,
    pub protocol: String,
    pub base_url: String,
    pub model: String,
    pub meta: String,
    pub has_key: bool,
    pub reasoning_effort: String,
    pub ctx_budget: u64,
    pub detected_context: Option<u64>,
    pub max_output: u32,
    pub compact_percent: u8,
    pub detected_output: Option<u32>,
    /// 实际生效的上下文预算（由后端单一事实源计算，前端直接展示不再抄表）
    pub effective_context: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct CustomProviderView {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub protocol: String,
    pub has_key: bool,
    pub reasoning_effort: String,
    pub ctx_budget: u64,
    pub models: Vec<CatalogModelEntry>,
}

#[derive(Serialize, Clone, Debug)]
pub struct AgentConfigView {
    pub models: Vec<ModelView>,
    pub custom_providers: Vec<CustomProviderView>,
    pub model_id: String,
    pub plugin_models: std::collections::BTreeMap<String,String>,
    pub permission: String,
    pub mode: String,
    pub dev_mode: bool,
    pub step_timeout: u64,
    pub tree_fresh: bool,
}

impl AgentConfig {
    pub fn effective_step_timeout(&self) -> u64 {
        if self.step_timeout == 0 {
            default_step_timeout()
        } else {
            self.step_timeout
        }
    }

    pub fn view(&self) -> AgentConfigView {
        AgentConfigView {
            models: self
                .models
                .iter()
                .map(|m| {
                    let eff = crate::runner::ctx_budget(
                        &m.model,
                        m.ctx_budget as usize,
                        m.detected_context.map(|v| v as usize),
                    ) as u64;
                    ModelView {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        provider: m.provider.clone(),
                        provider_name: m.provider_name.clone(),
                        protocol: crate::llm::normalize_protocol(&m.protocol, &m.base_url),
                        base_url: m.base_url.clone(),
                        model: m.model.clone(),
                        meta: m.meta.clone(),
                        has_key: !m.api_key.is_empty(),
                        reasoning_effort: crate::llm::normalize_reasoning_effort(
                            &m.reasoning_effort,
                        ),
                        ctx_budget: m.ctx_budget,
                        max_output: m.max_output,
                        compact_percent: m.compact_percent,
                        detected_output: crate::token_budget::known_output(&m.base_url,&m.model,&m.protocol).or(m.detected_output),
                        detected_context: m.detected_context,
                        effective_context: eff,
                    }
                })
                .collect(),
            custom_providers: self
                .custom_providers
                .iter()
                .map(|p| CustomProviderView {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    base_url: p.base_url.clone(),
                    protocol: crate::llm::normalize_protocol(&p.protocol, &p.base_url),
                    has_key: !p.api_key.is_empty(),
                    reasoning_effort: crate::llm::normalize_reasoning_effort(&p.reasoning_effort),
                    ctx_budget: p.ctx_budget,
                    models: p.models.clone(),
                })
                .collect(),
            model_id: self.model_id.clone(),
            plugin_models: self.plugin_models.clone(),
            permission: if self.permission.is_empty() {
                default_perm()
            } else {
                self.permission.clone()
            },
            mode: if self.mode == "debug" {
                "debug".into()
            } else {
                default_mode()
            },
            dev_mode: self.dev_mode,
            step_timeout: self.effective_step_timeout(),
            tree_fresh: self.tree_fresh,
        }
    }

    /// 取出当前模型（含明文密钥，仅供后端内部调用）。
    pub fn active(&self) -> Option<&ModelCfg> {
        self.models.iter().find(|m| m.id == self.model_id)
    }

    pub fn plugin_model(&self, plugin: &str) -> Result<ModelCfg, String> {
        match self.plugin_models.get(plugin) {
            Some(id) => self.models.iter().find(|m| &m.id==id)
                .ok_or("指定模型已移除，请在插件信息页重新选择运行模型"),
            None => self.active().ok_or("请先在设置中选择主模型或为插件指定运行模型"),
        }.cloned().map_err(String::from)
    }
}

fn config_path() -> PathBuf {
    crate::paths::config().join("agent.json")
}

/// 每台设备的"固定要求"存哪儿。
///
/// 按 AVD 分目录：一台机器说"随便点"，另一台说"装应用必须问我"，
/// 两套规则不该互相串。
fn notes_path(avd: &str) -> Option<PathBuf> {
    let base = crate::paths::agent();
    let safe: String = avd
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if safe.is_empty() {
        return None;
    }
    Some(
        base.join("instances")
            .join(safe)
            .join("notes.txt"),
    )
}

/// 读这台设备的固定要求（没有/空就是 None）。
pub fn instance_notes(avd: &str) -> Option<String> {
    let p = notes_path(avd)?;
    let t = std::fs::read_to_string(p).ok()?;
    let t = t.trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

/// 写这台设备的人格设定。上限 1200 字——它是每轮都要付钱的常驻内容。
/// 留空或写回默认人格时删除磁盘文件并回退默认，避免将来默认人格微调时被旧副本锁死。
pub fn set_instance_notes(avd: &str, text: &str) -> Result<String, String> {
    let p = notes_path(avd).ok_or("取不到配置目录")?;
    let t = text.trim();
    let clipped: String = t.chars().take(1200).collect();
    let default_trimmed = crate::runner::DEFAULT_PERSONA.trim();
    if clipped.is_empty() || clipped == default_trimmed {
        if p.exists() {
            let _ = std::fs::remove_file(&p);
        }
        return Ok(crate::runner::DEFAULT_PERSONA.to_string());
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败: {e}"))?;
    }
    std::fs::write(&p, &clipped).map_err(|e| format!("写入失败: {e}"))?;
    Ok(clipped)
}

/// 删除实例时同步清理该实例的人格/备注目录，避免新建同名实例继承旧配置。
pub fn purge_instance_notes(avd: &str) {
    if avd.trim().is_empty() {
        return;
    }
    if let Some(p) = notes_path(avd) {
        if let Some(dir) = p.parent() {
            if dir.exists() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

pub fn load() -> AgentConfig {
    let p = config_path();
    match std::fs::read_to_string(&p) {
        Ok(txt) => serde_json::from_str(&txt).unwrap_or_default(),
        Err(_) => AgentConfig::default(),
    }
}

pub fn save(cfg: &AgentConfig) -> Result<(), String> {
    let p = config_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败: {e}"))?;
    }
    let txt = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    // 先写临时文件再替换，避免写一半断电损坏配置
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, txt).map_err(|e| format!("写配置失败: {e}"))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("替换配置失败: {e}"))?;
    Ok(())
}

/* ================= 连接测试与上下文窗口探测 ================= */

/// 测试连接返回结构。除了连通性与耗时，还会尽力探测该模型在服务端实际声明的上下文窗口。
#[derive(Serialize, Clone, Debug)]
pub struct TestModelResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub network: Option<crate::token_trace::Timing>,
    pub reply: String,
    pub error: String,
    pub detected_context: Option<u64>,
    pub detected_output: Option<u32>,
    pub fallback_context: u64,
}

fn sane_ctx(n: u64) -> Option<u64> {
    if (1_024..=10_000_000).contains(&n) {
        Some(n)
    } else {
        None
    }
}

/// 从单个模型元数据对象里提取上下文长度（兼容 OpenRouter / vLLM / LM Studio / Together /
/// Fireworks / Groq / Gemini OpenAI 兼容层 / OneAPI 等主流字段）。
fn extract_ctx_from_entry(obj: &serde_json::Value) -> Option<u64> {
    for key in [
        "loaded_context_length",
        "context_length",
        "context_window",
        "max_model_len",
        "max_context_length",
        "max_context_window",
        "input_token_limit",
        "max_input_tokens",
    ] {
        if let Some(n) = obj.get(key).and_then(|v| v.as_u64()).and_then(sane_ctx) {
            return Some(n);
        }
    }
    for (p, k) in [
        ("top_provider", "context_length"),
        ("limits", "context"),
        ("architecture", "context_length"),
    ] {
        if let Some(n) = obj
            .get(p)
            .and_then(|v| v.get(k))
            .and_then(|v| v.as_u64())
            .and_then(sane_ctx)
        {
            return Some(n);
        }
    }
    None
}

/// 从 `/models`、`/models/{id}` 或 Ollama `/api/show` 的 JSON 响应里提取指定模型的实际上下文窗口。
/// 纯函数，不碰网络，便于单元测试覆盖各家响应格式。
pub fn extract_context_from_json(v: &serde_json::Value, model: &str) -> Option<u64> {
    // 1. Ollama `/api/show`：如果 Modelfile 的 parameters 显式覆盖了 num_ctx，它就是实际生效窗口；
    //    否则读 model_info 里以 `.context_length` 结尾的键（如 qwen2.5.context_length）。
    if let Some(params) = v.get("parameters").and_then(|p| p.as_str()) {
        for line in params.lines() {
            let mut it = line.split_whitespace();
            if it.next() == Some("num_ctx") {
                if let Some(n) = it.next().and_then(|s| s.parse::<u64>().ok()).and_then(sane_ctx) {
                    return Some(n);
                }
            }
        }
    }
    if let Some(info) = v.get("model_info").and_then(|m| m.as_object()) {
        for (k, val) in info {
            if k.ends_with(".context_length") || k == "context_length" {
                if let Some(n) = val.as_u64().and_then(sane_ctx) {
                    return Some(n);
                }
            }
        }
    }

    // 2. OpenAI `/models` 列表：`{ "data": [ { "id": "...", ... } ] }`
    if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
        let want = model.trim().to_ascii_lowercase();
        let want_tail = want.rsplit('/').next().unwrap_or(&want);
        // 先精确匹配 id，再退回到去掉 provider 前缀的尾部匹配（例如 openrouter 的 deepseek/deepseek-chat）
        for exact in [true, false] {
            for item in arr {
                let id = item
                    .get("id")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if id.is_empty() {
                    continue;
                }
                let matched = if exact {
                    id == want
                } else {
                    id.rsplit('/').next().unwrap_or(&id) == want_tail
                };
                if matched {
                    if let Some(n) = extract_ctx_from_entry(item) {
                        return Some(n);
                    }
                }
            }
        }
    }

    // 3. 单个模型详情 `/models/{id}`
    extract_ctx_from_entry(v)
}

/// 通过模型网络层探测端点。
/// 依次尝试：
///   1) `GET {base_url}/models/{model}`（部分兼容层单独查模型会带更完整的字段）
///   2) `GET {base_url}/models`（OpenRouter / vLLM / LM Studio / OneAPI 等标准列表）
///   3) Ollama `POST {origin}/api/show`（当 base_url 形如 `.../v1` 时去掉 `/v1` 试一次）
pub fn probe_model_context(base_url: &str, model: &str, api_key: &str, proto: crate::llm::Protocol) -> Option<u64> {
    let base = base_url.trim().trim_end_matches('/');
    let m = model.trim();
    if base.is_empty() || m.is_empty() {
        return None;
    }
    let headers=crate::llm::auth_headers(proto,api_key);
    let query=|method:&str,url:&str,body:Option<&serde_json::Value>,seconds|crate::llm::request_json(method,url,&headers,body,seconds).ok().map(|v|v.0);
    // 1. 单模型查询（避免斜杠破坏路径，仅当模型名不含空白时试）
    if !m.contains(char::is_whitespace) {
        let single_url = format!("{base}/models/{m}");
        if let Some(v) = query("GET", &single_url, None, 5) {
            crate::token_budget::observe_models(base,proto,Some(m),&v);
            if let Some(n) = extract_context_from_json(&v, m) {
                return Some(n);
            }
        }
    }
    // 2. 模型列表查询
    let list_url = format!("{base}/models");
    if let Some(v) = query("GET", &list_url, None, 5) {
        crate::token_budget::observe_models(base,proto,Some(m),&v);
        if let Some(n) = extract_context_from_json(&v, m) {
            return Some(n);
        }
    }
    // 3. Ollama 原生 `/api/show`（OpenAI 兼容地址一般是 http://localhost:11434/v1）
    if let Some(root) = base.strip_suffix("/v1") {
        let show_url = format!("{root}/api/show");
        let body = serde_json::json!({ "name": m });
        if let Some(v) = query("POST", &show_url, Some(&body), 4) {
            if let Some(n) = extract_context_from_json(&v, m) {
                return Some(n);
            }
        }
    }
    None
}

/// 测试一个模型端点是否可用（支持全部 4 种协议），并顺带探测模型实际给出的上下文窗口。
pub fn test_model(base_url: &str, model: &str, api_key: &str, protocol: &str) -> TestModelResult {
    crate::llm::test_model(protocol, base_url, model, api_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_selection_isolated_and_frozen_per_task() {
        let mut cfg: AgentConfig=serde_json::from_value(serde_json::json!({
            "model_id":"a","models":[{"id":"a","name":"A","model":"one","apiKey":"secret-a"},
            {"id":"b","name":"B","model":"two","apiKey":"secret-b","maxOutput":4096}]
        })).unwrap();
        let first=cfg.plugin_model("x").unwrap();
        cfg.plugin_models.insert("x".into(),"b".into());
        let pinned=cfg.plugin_model("x").unwrap();
        assert_eq!(cfg.plugin_model("y").unwrap().id,"a");
        cfg.model_id="b".into();
        cfg.models.pop();
        assert!(cfg.plugin_model("x").is_err());
        assert_eq!(pinned.api_key,"secret-b");
        assert_eq!(first.model,"one");
        assert!(!serde_json::to_string(&cfg.view()).unwrap().contains("secret-a"));
    }

    #[test]
    fn model_tuning_survives_round_trip() {
        let provider: CustomProviderCfg = serde_json::from_value(serde_json::json!({
            "id":"custom","reasoningEffort":"medium","ctxBudget":64000,
            "models":[{"id":"a"},{"id":"b","reasoningEffort":"","ctxBudget":0,"maxOutput":131072}]
        })).unwrap();
        let data = serde_json::to_value(&provider).unwrap();
        assert!(data["models"][0]["ctxBudget"].is_null());
        assert_eq!(data["models"][1]["ctxBudget"],0);
        assert_eq!(data["models"][1]["reasoningEffort"],"");
        assert_eq!(data["models"][1]["maxOutput"],131072);
        let mut model: ModelCfg = serde_json::from_value(serde_json::json!({
            "id":"a","name":"test","maxOutput":131072,"detectedOutput":32000
        })).unwrap();
        assert_eq!(model.output_limit(),32000);
        model.max_output=4096;
        assert_eq!(model.output_limit(),4096);
        model.max_output=0;
        assert_eq!(model.output_limit(),32000);
    }

    #[test]
    fn 单步超时默认九十秒且保留已保存的值() {
        assert_eq!(AgentConfig::default().step_timeout, 90);
        let old: AgentConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old.step_timeout, 90);
        let zero = AgentConfig { step_timeout: 0, ..old };
        assert_eq!(zero.view().step_timeout, 90);
        let saved: AgentConfig = serde_json::from_str(r#"{"step_timeout":60}"#).unwrap();
        assert_eq!(saved.step_timeout, 60);
    }

    #[test]
    fn 模型上下文探测兼容主流网关与本地端点格式() {
        // OpenRouter / OpenAI 兼容 /models 列表（带 provider 前缀与精确匹配）
        let openrouter = serde_json::json!({
            "data": [
                { "id": "openai/gpt-4.1", "context_length": 1047576 },
                { "id": "deepseek/deepseek-chat", "top_provider": { "context_length": 131072 } },
                { "id": "local-vllm", "max_model_len": 65536 },
                { "id": "lmstudio-qwen", "loaded_context_length": 32768, "context_length": 131072 }
            ]
        });
        assert_eq!(extract_context_from_json(&openrouter, "gpt-4.1"), Some(1_047_576));
        assert_eq!(extract_context_from_json(&openrouter, "deepseek-chat"), Some(131_072));
        assert_eq!(extract_context_from_json(&openrouter, "local-vllm"), Some(65_536));
        // LM Studio 加载窗口优先于理论最大窗口
        assert_eq!(extract_context_from_json(&openrouter, "lmstudio-qwen"), Some(32_768));

        // Ollama /api/show：model_info 默认窗口 & parameters num_ctx 覆盖
        let ollama = serde_json::json!({
            "model_info": { "qwen2.5.context_length": 32768 }
        });
        assert_eq!(extract_context_from_json(&ollama, "qwen2.5:7b"), Some(32_768));

        let ollama_override = serde_json::json!({
            "parameters": "temperature 0.7\nnum_ctx 16384\n",
            "model_info": { "qwen2.5.context_length": 32768 }
        });
        assert_eq!(extract_context_from_json(&ollama_override, "qwen2.5:7b"), Some(16_384));

        // 异常小值（例如 0 或 5）不该被误当成上下文窗口
        let bogus = serde_json::json!({ "context_length": 32 });
        assert_eq!(extract_context_from_json(&bogus, "x"), None);
    }
}
