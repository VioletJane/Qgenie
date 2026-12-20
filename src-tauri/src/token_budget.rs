//! 共享请求预算与生成结果判定。窗口、消息空间、生成上限是三个不同的量。
use crate::llm::Protocol;
use serde_json::Value;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex};

fn fingerprint(v: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

// 仅在进程中保留最近的指纹和数值。不同会话交错时必须先核对完整前缀。
#[derive(Clone, Copy)]
struct Sample {
    key: u64,
    count: usize,
    prefix: u64,
    actual: usize,
    ratio: f64,
}
static SAMPLES: LazyLock<Mutex<VecDeque<Sample>>> = LazyLock::new(Default::default);

// 输出上限独立于上下文窗口。只缓存服务明确提供的数值，和校准样本一样不落盘。
static OUTPUT_LIMITS: LazyLock<Mutex<VecDeque<(u64, u32)>>> = LazyLock::new(Default::default);

fn model_key(url: &str, model: &str, proto: Protocol) -> u64 {
    fingerprint((url.trim().trim_end_matches('/'), model.trim(), proto as u8))
}
fn cached_output(key: u64) -> Option<u32> {
    OUTPUT_LIMITS
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, n)| *n)
}

pub(crate) fn known_output(url: &str, model: &str, protocol: &str) -> Option<u32> {
    cached_output(model_key(url, model, Protocol::parse(protocol, url)))
}

fn remember_limit(key: u64, limit: u32) {
    let mut entries = OUTPUT_LIMITS.lock().unwrap();
    entries.retain(|(k, _)| *k != key);
    if entries.len() >= 512 {
        entries.pop_front();
    }
    entries.push_back((key, limit));
}

pub(crate) fn output_from_model(item: &Value) -> Option<u32> {
    [
        &item["outputTokenLimit"],
        &item["max_output_tokens"],
        &item["max_completion_tokens"],
        &item["top_provider"]["max_completion_tokens"],
        &item["limits"]["max_output_tokens"],
    ]
    .into_iter()
    .filter_map(Value::as_u64)
    .filter(|n| (1..=10_000_000).contains(n))
    .min()
    .map(|n| n as u32)
}

pub(crate) fn observe_models(url: &str, proto: Protocol, model: Option<&str>, v: &Value) {
    let rows = v["data"].as_array().or_else(|| v["models"].as_array());
    let items = rows
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(v));
    for item in items {
        let id = if rows.is_none() { model } else { None }
            .or_else(|| item["id"].as_str())
            .or_else(|| item["name"].as_str())
            .or_else(|| item["model"].as_str());
        let Some(id) = id else { continue };
        let id = if proto == Protocol::Gemini {
            id.trim_start_matches("models/")
        } else {
            id
        };
        if model.is_some_and(|m| m != id) {
            continue;
        }
        let cap = output_from_model(item);
        if let Some(cap) = cap {
            remember_limit(model_key(url, id, proto), cap);
        }
    }
}

/// 仅接受明确的输出参数范围，不能把上下文超长、剩余额度或请求中的数字记成模型上限。
fn rejected_limit(error: &str, current: u32) -> Option<u32> {
    let e = error.to_ascii_lowercase();
    if !(e.contains("http 400") || e.contains("http 422"))
        || ["context", "上下文", "remaining", "quota"]
            .iter()
            .any(|s| e.contains(s))
        || ![
            "max_tokens",
            "max_completion_tokens",
            "max_output_tokens",
            "maxoutputtokens",
            "max output tokens",
        ]
        .iter()
        .any(|s| e.contains(s))
    {
        return None;
    }
    let number = |s: &str| {
        let s = s.trim_start();
        let digits = s
            .split(|c: char| !c.is_ascii_digit() && c != ',')
            .next()?
            .trim_end_matches(',');
        let n = digits.replace(',', "").parse::<u32>().ok()?;
        if s[digits.len()..].starts_with('k') {
            n.checked_mul(1024)
        } else {
            Some(n)
        }
    };
    let bound = [
        "less than or equal to ",
        "at most ",
        "maximum is ",
        "maximum of ",
        "maximum value is ",
        "must be <= ",
        "must be at most ",
        "maximum allowed is ",
        "max allowed is ",
        "must not exceed ",
        "cannot exceed ",
        "supports at most ",
        "最多支持",
        "不能超过",
    ]
    .iter()
    .find_map(|key| number(e.split_once(key)?.1))
    .or_else(|| {
        let (_, tail) = e.split_once("between ")?;
        number(tail.split_once(" and ")?.1)
    })
    .or_else(|| {
        let range = e.split_once('[')?.1.split_once(']')?.0;
        let (min, max) = range.split_once(',')?;
        min.trim().parse::<u32>().ok()?;
        max.trim().parse::<u32>().ok()
    })?;
    (bound > 0 && bound < current).then_some(bound)
}

/// 各模型的默认实际上下文窗口（token），仅在端点未返回实际窗口时作为兜底。
/// 不再乘 55% 百分比：用户选定或模型声明多大窗口，就按实际窗口算。
pub fn model_window(model: &str) -> usize {
    let m = model.to_ascii_lowercase();
    if m.contains("gemini") || m.contains("1m") || m.contains("1-million") {
        1_000_000
    } else if m.contains("gpt-4.1") {
        1_000_000
    } else if m.contains("gpt-5") {
        400_000
    } else if m.contains("claude") || m.contains("o3") || m.contains("o4-mini") {
        200_000
    } else if m.contains("deepseek") {
        128_000
    } else if m.contains("qwen") || m.contains("kimi") || m.contains("glm") {
        128_000
    } else {
        128_000
    }
}

/// 用户设置优先，但不能突破已探测到的服务窗口。
pub fn ctx_budget(model: &str, override_tokens: usize, detected_context: Option<usize>) -> usize {
    if override_tokens > 0 {
        return override_tokens.clamp(4_000, 2_000_000).min(
            detected_context
                .filter(|&d| d >= 4000)
                .unwrap_or(usize::MAX),
        );
    }
    if let Some(d) = detected_context {
        if d >= 4_000 {
            return d.min(2_000_000);
        }
    }
    model_window(model)
}

/// 仅用于本地预算，实际用量以服务端报告为准。
fn text_tokens(t: &str) -> usize {
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in t.chars() {
        let c = ch as u32;
        let is_cjk = (0x3000..=0x9FFF).contains(&c)
            || (0xF900..=0xFAFF).contains(&c)
            || (0xFF00..=0xFFEF).contains(&c);
        if is_cjk {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + other / 4 + 1
}
pub(crate) fn est_tokens(messages: &[Value]) -> usize {
    let mut total = 0usize;
    for m in messages {
        // 消息边界、角色、关联工具 ID 及实际回传的思考过程。
        total += 5;
        for field in ["reasoning_content", "tool_call_id", "name"] {
            if let Some(t) = m[field].as_str() {
                total += text_tokens(t);
            }
        }
        match m.get("content") {
            Some(serde_json::Value::String(t)) => total += text_tokens(t),
            Some(serde_json::Value::Array(parts)) => {
                for part in parts {
                    match part.get("type").and_then(|v| v.as_str()) {
                        Some("text") => {
                            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                                total += text_tokens(t);
                            }
                        }
                        // 一张 1080x2400 的截图大概 1000-1500 token，按 1200 估
                        Some("image_url") => total += 1200,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        // 工具调用参数也占输入上下文，漏算会导致工具密集型会话低估 token
        if let Some(calls) = m.get("tool_calls").and_then(|v| v.as_array()) {
            for c in calls {
                if let Some(f) = c.get("function") {
                    if let Some(n) = f.get("name").and_then(|v| v.as_str()) {
                        total += text_tokens(n);
                    }
                    if let Some(a) = f.get("arguments") {
                        total += a
                            .as_str()
                            .map(text_tokens)
                            .unwrap_or_else(|| text_tokens(&a.to_string()));
                    }
                }
            }
        }
    }
    total
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestBudget {
    // 固定花销扣除后，输入消息与输出共用这部分空间。
    pub window: usize,
    pub max_output: u32,
    available: usize,
    schema: usize,
    tools_hash: u64,
    key: Option<u64>,
    model_key: Option<u64>,
    pub kind: &'static str,
}

impl RequestBudget {
    pub fn new(window: usize, tools: Option<&Value>) -> Self {
        let margin = (window / 20).clamp(512, 8192);
        let schema = tools
            .filter(|v| !v.is_null())
            .map(|v| text_tokens(&v.to_string()))
            .unwrap_or(0);
        // 消息边界由 est_tokens 计算。另预留顶层协议封装。
        Self {
            window,
            max_output: 0,
            schema,
            tools_hash: fingerprint(tools),
            key: None,
            model_key: None,
            kind: "test",
            available: window.saturating_sub(margin).saturating_sub(128),
        }
    }
    pub fn with_output(mut self, cap: u32) -> Self {
        self.max_output = cap;
        self
    }

    pub fn bind(mut self, url: &str, model: &str, protocol: &str, kind: &'static str) -> Self {
        self.kind = kind;
        self.model_key = Some(model_key(url, model, Protocol::parse(protocol, url)));
        self.key = Some(fingerprint((
            url.trim_end_matches('/'),
            model,
            Protocol::parse(protocol, url) as u8,
            kind,
            self.tools_hash,
        )));
        self
    }

    pub fn policy(
        self,
        requested: OutputPolicy,
        messages: &[Value],
        compact: bool,
    ) -> OutputPolicy {
        let declared = self.model_key.and_then(cached_output);
        let configured = (self.max_output > 0).then_some(self.max_output);
        let cap = configured.into_iter().chain(declared).min();
        let room = self.available.saturating_sub(self.estimate(messages)) as u32;
        // Only chat history can be compacted to make room. Never discard APK inputs.
        let room = room.max(if compact { 1024 } else { 16 });
        let ceiling = requested.ceiling.min(cap.unwrap_or(u32::MAX)).min(room);
        // Undeclared endpoints start at 64K output tokens, bounded by actual space.
        let initial = if requested.initial == 0 {
            cap.unwrap_or(65_536)
        } else {
            requested.initial
        }
        .min(ceiling);
        OutputPolicy { initial, ceiling }
    }

    pub fn lower_after_rejection(
        self,
        policy: &mut OutputPolicy,
        current: u32,
        error: &str,
        attempt: usize,
    ) -> Option<u32> {
        let cap = rejected_limit(error, current)?;
        if let Some(key) = self.model_key {
            remember_limit(key, cap);
        }
        policy.ceiling = cap;
        (attempt + 1 < OutputPolicy::ATTEMPTS).then_some(cap)
    }

    pub fn estimate(self, messages: &[Value]) -> usize {
        let raw = est_tokens(messages) + self.schema;
        let Some(key) = self.key else { return raw };
        let prev = SAMPLES
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.key == key)
            .copied();
        let Some(prev) = prev else { return raw };
        if prev.count > 0
            && messages.len() >= prev.count
            && fingerprint(&messages[..prev.count]) == prev.prefix
        {
            let delta = est_tokens(&messages[prev.count..]);
            return prev
                .actual
                .saturating_add((delta as f64 * prev.ratio).ceil() as usize);
        }
        (raw as f64 * prev.ratio).ceil() as usize
    }

    pub fn learn(self, messages: &[Value], input: Option<u64>) {
        let (Some(key), Some(actual)) = (self.key, input) else {
            return;
        };
        let raw = est_tokens(messages) + self.schema;
        if actual == 0 || actual > self.window as u64 || raw == 0 {
            return;
        }
        let measured = (actual as f64 / raw as f64).clamp(0.5, 3.0);
        let prefix = fingerprint(messages);
        let mut samples = SAMPLES.lock().unwrap();
        let ratio = match samples.iter().position(|s| s.key == key) {
            Some(i) => samples.remove(i).unwrap().ratio * 0.8 + measured * 0.2,
            None => measured,
        };
        if samples.len() >= 128 {
            samples.pop_front();
        }
        samples.push_back(Sample {
            key,
            count: messages.len(),
            prefix,
            actual: actual as usize,
            ratio,
        });
    }

    // 将校准后的总输入换算回压缩器使用的消息估算单位，工具表只计一次。
    pub fn threshold(self, percent: u8) -> usize {
        let percent = if percent == 0 {
            80
        } else {
            percent.clamp(50, 95)
        } as usize;
        let output = self.policy(OutputPolicy::AGENT, &[], false).initial as usize;
        // Oversized output ceilings are opportunistic. Avoid starving small contexts.
        let reserve = output.min(self.window / 3);
        (self.window * percent / 100).min(self.available.saturating_sub(reserve))
    }

    pub fn threshold_target(self, messages: &[Value], percent: u8) -> usize {
        self.target(
            messages,
            self.available.saturating_sub(self.threshold(percent)) as u32,
        )
    }

    pub fn target(self, messages: &[Value], output: u32) -> usize {
        let raw = est_tokens(messages);
        let estimated = self.estimate(messages);
        if estimated == raw + self.schema {
            return self.input(output);
        }
        let capacity = self.available.saturating_sub(output as usize);
        raw.saturating_mul(capacity) / estimated.max(1)
    }

    pub fn input(self, output: u32) -> usize {
        self.available
            .saturating_sub(self.schema)
            .saturating_sub(output as usize)
    }
    pub fn check(self, messages: &[Value], output: u32) -> Result<(), String> {
        let used = self.estimate(messages);
        let limit = self.available.saturating_sub(output as usize);
        if limit == 0 || used > limit {
            return Err(format!("上下文不足：预留 {output} 个输出 token 后可用输入 {limit}，当前估算 {used}。请缩短内容或调整上下文预算。"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Finish {
    #[default]
    Unknown,
    Stop,
    Tools,
    Length,
    Context,
    Filtered,
    Failed,
    Invalid,
    Empty,
}

#[derive(Clone, Copy)]
pub(crate) struct OutputPolicy {
    pub initial: u32,
    pub ceiling: u32,
}
impl OutputPolicy {
    pub const AGENT: Self = Self {
        initial: 0,
        ceiling: u32::MAX,
    };
    pub const SUMMARY: Self = Self {
        initial: 4096,
        ceiling: 8192,
    };
    pub const EXPLORE: Self = Self::AGENT;
    pub const ATTEMPTS: usize = 3;

    // 只有明确的长度结束信号才扩大预算，格式错误和空响应独立处理。
    pub fn next(self, attempt: usize, current: u32, reason: Finish) -> Option<u32> {
        if attempt >= Self::ATTEMPTS - 1 {
            return None;
        }
        match reason {
            Finish::Invalid | Finish::Empty => Some(current),
            Finish::Length if current < self.ceiling => {
                Some(current.saturating_mul(2).min(self.ceiling))
            }
            _ => None,
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub cached: Option<u64>,
    pub cache_write: Option<u64>,
    pub image_input: Option<u64>,
}
#[derive(Default, Clone, Debug)]
pub(crate) struct Generation {
    pub finish: Finish,
    pub usage: Usage,
}

fn update(field: &mut Option<u64>, value: &Value) {
    if let Some(n) = value.as_u64() {
        *field = Some(n);
    }
}

impl Generation {
    // SSE 用量通常是累计值。只更新实际出现的字段，保留首帧输入和末帧输出。
    pub fn observe(&mut self, proto: Protocol, v: &Value) {
        let event = v["type"].as_str().unwrap_or("");
        if event == "error" || v["error"].is_object() || event == "response.failed" {
            self.finish = match v["error"]["code"]
                .as_str()
                .or(v["response"]["error"]["code"].as_str())
            {
                Some("context_length_exceeded") => Finish::Context,
                Some("content_filter") => Finish::Filtered,
                _ => Finish::Failed,
            };
        }
        let u = &mut self.usage;
        // 图片请求成功不证明模型使用了图片。只认明确的输入图片用量。
        for details in [
            &v["usage"]["prompt_tokens_details"],
            &v["usage"]["input_tokens_details"],
            &v["response"]["usage"]["input_tokens_details"],
        ] {
            update(&mut u.image_input, &details["image_tokens"]);
        }
        if let Some(parts) = v["usageMetadata"]["promptTokensDetails"].as_array() {
            if let Some(image) = parts.iter().find(|p| p["modality"] == "IMAGE") {
                update(&mut u.image_input, &image["tokenCount"]);
            }
        }
        let reason = match proto {
            Protocol::OpenAiChat => {
                let usage = &v["usage"];
                update(&mut u.input, &usage["prompt_tokens"]);
                update(&mut u.output, &usage["completion_tokens"]);
                update(
                    &mut u.reasoning,
                    &usage["completion_tokens_details"]["reasoning_tokens"],
                );
                update(
                    &mut u.cached,
                    &usage["prompt_tokens_details"]["cached_tokens"],
                );
                update(&mut u.cached, &usage["prompt_cache_hit_tokens"]);
                let c = &v["choices"][0];
                if [&c["message"]["refusal"], &c["delta"]["refusal"]]
                    .iter()
                    .any(|r| r.as_str().is_some_and(|s| !s.is_empty()))
                {
                    Some("content_filter")
                } else {
                    c["finish_reason"].as_str()
                }
            }
            Protocol::OpenAiResponses => {
                let resp = v.get("response").unwrap_or(v);
                let usage = &resp["usage"];
                update(&mut u.input, &usage["input_tokens"]);
                update(&mut u.output, &usage["output_tokens"]);
                update(
                    &mut u.reasoning,
                    &usage["output_tokens_details"]["reasoning_tokens"],
                );
                update(
                    &mut u.cached,
                    &usage["input_tokens_details"]["cached_tokens"],
                );
                if event.starts_with("response.refusal.")
                    || resp["output"].as_array().is_some_and(|parts| {
                        parts.iter().any(|p| {
                            p["content"]
                                .as_array()
                                .is_some_and(|cs| cs.iter().any(|c| c["type"] == "refusal"))
                        })
                    })
                {
                    Some("content_filter")
                } else if event == "response.incomplete" || resp["status"] == "incomplete" {
                    Some(
                        resp["incomplete_details"]["reason"]
                            .as_str()
                            .unwrap_or("incomplete"),
                    )
                } else if event == "response.completed" {
                    Some("completed")
                } else {
                    resp["status"].as_str()
                }
            }
            Protocol::Anthropic => {
                let obj = if event == "message_start" {
                    &v["message"]
                } else {
                    v
                };
                let usage = &obj["usage"];
                update(&mut u.input, &usage["input_tokens"]);
                update(&mut u.output, &usage["output_tokens"]);
                update(&mut u.cached, &usage["cache_read_input_tokens"]);
                update(&mut u.cache_write, &usage["cache_creation_input_tokens"]);
                obj["stop_reason"]
                    .as_str()
                    .or(v["delta"]["stop_reason"].as_str())
            }
            Protocol::Gemini => {
                let usage = &v["usageMetadata"];
                update(&mut u.input, &usage["promptTokenCount"]);
                update(&mut u.output, &usage["candidatesTokenCount"]);
                update(&mut u.reasoning, &usage["thoughtsTokenCount"]);
                update(&mut u.cached, &usage["cachedContentTokenCount"]);
                if v["promptFeedback"]["blockReason"].is_string() {
                    Some("SAFETY")
                } else {
                    v["candidates"][0]["finishReason"].as_str()
                }
            }
        };
        // 后续 usage-only 帧和完成事件不能覆盖之前的拒绝或截断。
        if !matches!(self.finish, Finish::Unknown | Finish::Stop | Finish::Tools) {
            return;
        }
        self.finish = match reason {
            Some("length" | "max_tokens" | "max_output_tokens" | "MAX_TOKENS") => Finish::Length,
            Some("context_length_exceeded" | "model_context_window_exceeded") => Finish::Context,
            Some(
                "content_filter" | "refusal" | "SAFETY" | "RECITATION" | "BLOCKLIST"
                | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY",
            ) => Finish::Filtered,
            Some("stop" | "end_turn" | "stop_sequence" | "completed" | "STOP") => Finish::Stop,
            Some("tool_calls" | "function_call" | "tool_use") => Finish::Tools,
            Some("MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL") => Finish::Invalid,
            Some("failed" | "cancelled" | "incomplete" | "pause_turn" | "OTHER") => Finish::Failed,
            _ if event == "response.incomplete" || v["status"] == "incomplete" => Finish::Failed,
            _ => self.finish,
        };
    }

    pub fn normalized(&self, proto: Protocol) -> Usage {
        let mut u = self.usage.clone();
        // Anthropic 未缓存输入和缓存部分分列；Gemini 候选输出不含 thinking。
        // OpenAI 的 cached / reasoning 已在其输入输出总数中，不能重复相加。
        if proto == Protocol::Anthropic {
            u.input = u.input.map(|n| {
                n.saturating_add(u.cached.unwrap_or(0))
                    .saturating_add(u.cache_write.unwrap_or(0))
            });
        }
        if proto == Protocol::Gemini {
            u.output = u
                .output
                .map(|n| n.saturating_add(u.reasoning.unwrap_or(0)))
                .or(u.reasoning);
        }
        u
    }
    fn missing_key<'a>(call: &crate::runner::ToolCall, tools: &'a Value) -> Option<&'a str> {
        let def = tools
            .as_array()?
            .iter()
            .find(|t| t["function"]["name"].as_str() == Some(&call.name))?;
        def["function"]["parameters"]["required"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .find(|k| call.args[*k].is_null())
    }

    pub fn tool_result(&self, resp: &crate::runner::ChatResp, tools: &Value) -> Finish {
        let status = self.classify(resp, false);
        if status == Finish::Tools
            && resp
                .calls
                .iter()
                .any(|call| Self::missing_key(call, tools).is_some())
        {
            Finish::Invalid
        } else {
            status
        }
    }

    // Never echo arguments, model text or an unrecognised model-supplied tool name.
    pub fn tool_issue(
        &self,
        resp: &crate::runner::ChatResp,
        tools: &Value,
        reason: Finish,
    ) -> Option<String> {
        let issue = match reason {
            Finish::Empty => "空响应",
            Finish::Length => "输出截断",
            Finish::Invalid if self.finish == Finish::Invalid => "响应帧或服务端工具格式异常",
            Finish::Invalid if resp.calls.is_empty() => "工具调用缺失",
            Finish::Invalid => "工具格式异常",
            _ => return None,
        };
        let mut notes = vec![issue.to_string()];
        for call in resp.calls.iter().take(6) {
            let name = if call.name.is_empty() {
                "名称缺失"
            } else if tools
                .as_array()
                .is_some_and(|t| t.iter().any(|d| d["function"]["name"] == call.name))
            {
                &call.name
            } else {
                "未知工具"
            };
            notes.push(if !call.args.is_object() {
                format!("{name} 参数不是有效 JSON 对象")
            } else if let Some(key) = Self::missing_key(call, tools) {
                format!("{name} 缺少必填参数 {key}")
            } else {
                name.to_owned()
            });
        }
        Some(notes.join(" · "))
    }

    pub fn classify(&self, resp: &crate::runner::ChatResp, json_mode: bool) -> Finish {
        if !matches!(self.finish, Finish::Stop | Finish::Unknown | Finish::Tools) {
            return self.finish;
        }
        if !resp.calls.is_empty() {
            if resp
                .calls
                .iter()
                .any(|c| c.name.is_empty() || !c.args.is_object())
            {
                return Finish::Invalid;
            }
            return Finish::Tools;
        }
        if self.finish == Finish::Tools {
            return Finish::Invalid;
        }
        if resp.content.trim().is_empty() {
            return Finish::Empty;
        }
        if json_mode && !serde_json::from_str::<Value>(&resp.content).is_ok_and(|v| v.is_object()) {
            return Finish::Invalid;
        }
        Finish::Stop
    }
}

impl Finish {
    pub fn error(self) -> Option<&'static str> {
        match self {
            Self::Stop | Self::Tools => None,
            Self::Length => Some("模型输出已截断，达到生成上限"),
            Self::Invalid => Some("模型返回的 JSON 或工具参数不完整"),
            Self::Empty => Some("模型没有返回可用正文或工具调用"),
            Self::Filtered => Some("模型拒绝或过滤了响应"),
            Self::Context => Some("模型上下文超限"),
            _ => Some("模型未正常完成响应"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calibration_matches_prefix_and_isolates_keys() {
        let huge = serde_json::json!([{"name":"a".repeat(50000)}]);
        let tiny = RequestBudget::new(4096, Some(&huge));
        assert!(tiny.check(&[], 2048).is_err());
        assert_eq!(tiny.target(&[], 2048), 0);
        let tools = serde_json::json!([{"name":"abc"}]);
        let base = RequestBudget::new(32000, Some(&tools));
        let b = base.bind("local-A", "m", "openai_chat", "agent");
        let mut msgs = vec![serde_json::json!({"role":"user","content":"风".repeat(100)})];
        let raw = base.estimate(&msgs);
        b.learn(&msgs, Some((2 * raw) as u64));
        b.learn(&msgs, None);
        assert_eq!(b.estimate(&msgs), 2 * raw);
        msgs.push(serde_json::json!({"role":"user","content":"增量"}));
        assert_eq!(b.estimate(&msgs), 2 * base.estimate(&msgs));
        b.learn(&msgs, Some(base.estimate(&msgs) as u64));
        assert_eq!(b.estimate(&msgs), base.estimate(&msgs));
        msgs[0]["content"] = serde_json::json!("换了内容");
        let raw = base.estimate(&msgs);
        assert_eq!(b.estimate(&msgs), (1.8 * raw as f64).ceil() as usize);
        for other in [
            base.bind("local-B", "m", "openai_chat", "agent"),
            base.bind("local-A", "m2", "openai_chat", "agent"),
            base.bind("local-A", "m", "anthropic", "agent"),
            base.bind("local-A", "m", "openai_chat", "summary"),
            RequestBudget::new(32000, None).bind("local-A", "m", "openai_chat", "agent"),
        ] {
            assert_eq!(other.estimate(&msgs), est_tokens(&msgs) + other.schema);
        }
    }

    use crate::llm::parse_non_stream_response;
    use serde_json::json;

    #[test]
    fn 预算扣除安全余量工具协议和输出且不下溢() {
        let window = 32768;
        let tools = json!([{"function":{"name":"screen"}}]);
        let b = RequestBudget::new(window, Some(&tools));
        assert_eq!(
            b.input(8192),
            window - 1638 - 8192 - 128 - text_tokens(&tools.to_string())
        );
        assert_eq!(
            RequestBudget::new(2000000, None).input(2048),
            2000000 - 8192 - 128 - 2048
        );
        assert_eq!(RequestBudget::new(4000, None).input(8192), 0);
        assert_eq!(ctx_budget("x", 200000, Some(32000)), 32000);
        let messages = [json!({"role":"user","content":"字".repeat(5500)})];
        let b = RequestBudget::new(9000, None);
        assert!(b.check(&messages, 2048).is_ok());
        assert!(b.check(&messages, 4096).is_err());
    }

    #[test]
    fn 计入推理工具参数图片和协议边界() {
        let msg = json!({"role":"assistant","content":[{"type":"image_url"}],
            "reasoning_content":"想".repeat(100),"tool_calls":[{"function":{"name":"tap","arguments":{"node":12}}}]});
        assert!(est_tokens(&[msg]) > 1305);
    }

    #[test]
    fn 四协议截断优先于已有正文() {
        for (p, v) in [
            (
                Protocol::OpenAiChat,
                json!({"choices":[{"message":{"content":"一半"},"finish_reason":"length"}]}),
            ),
            (
                Protocol::OpenAiResponses,
                json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output_text":"一半"}),
            ),
            (
                Protocol::Anthropic,
                json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"一半"}]}),
            ),
            (
                Protocol::Gemini,
                json!({"candidates":[{"finishReason":"MAX_TOKENS","content":{"parts":[{"text":"一半"}]}}]}),
            ),
        ] {
            let (resp, _, meta) = parse_non_stream_response(p, &v);
            assert_eq!(meta.classify(&resp, false), Finish::Length);
        }
    }

    #[test]
    fn 流式收尾与用量分帧不丢失不重复累加() {
        let mut m = Generation::default();
        let p = Protocol::OpenAiChat;
        m.observe(p, &json!({"choices":[{"finish_reason":"length"}]}));
        let stats = json!({"choices":[],"usage":{"prompt_tokens":991,"completion_tokens":220,
            "prompt_cache_hit_tokens":42,"completion_tokens_details":{"reasoning_tokens":220}}});
        m.observe(p, &stats);
        m.observe(p, &stats);
        assert_eq!(m.finish, Finish::Length);
        assert_eq!(
            m.normalized(p),
            Usage {
                input: Some(991),
                output: Some(220),
                reasoning: Some(220),
                cached: Some(42),
                cache_write: None,
                image_input: None,
            }
        );
        let mut m = Generation::default();
        let p = Protocol::Anthropic;
        m.observe(p,&json!({"type":"message_start","message":{"usage":{"input_tokens":90,"cache_read_input_tokens":5,"cache_creation_input_tokens":8,"output_tokens":1}}}));
        m.observe(p,&json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":27}}));
        assert_eq!(m.finish, Finish::Tools);
        assert_eq!(m.normalized(p).input, Some(103));
        assert_eq!(m.normalized(p).output, Some(27));
    }

    #[test]
    fn 响应协议与谷歌流式思考用量口径正确() {
        let mut m = Generation::default();
        let p = Protocol::OpenAiResponses;
        m.observe(p,&json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},
            "usage":{"input_tokens":100,"output_tokens":87,"input_tokens_details":{"cached_tokens":12},
            "output_tokens_details":{"reasoning_tokens":70}}}}));
        assert_eq!(m.finish, Finish::Length);
        assert_eq!(m.normalized(p).output, Some(87));
        assert_eq!(m.normalized(p).cached, Some(12));
        assert_eq!(m.normalized(p).reasoning, Some(70));
        let p = Protocol::Gemini;
        let mut m = Generation::default();
        m.observe(p,&json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":40,"candidatesTokenCount":21,"thoughtsTokenCount":34}}));
        assert_eq!(m.normalized(p).output, Some(55));
        assert_eq!(m.normalized(p).cached, None);
    }

    #[test]
    fn 空正文破损工具与缺必填参数不得交付执行() {
        let p = Protocol::OpenAiChat;
        for (msg, expected) in [
            (
                json!({"content":"","reasoning_content":"思考"}),
                Finish::Empty,
            ),
            (json!({"content":"{\"x\":"}), Finish::Invalid),
            (json!({"content":"{}"}), Finish::Stop),
            (json!({"refusal":"拒绝"}), Finish::Filtered),
        ] {
            let (resp, _, m) = parse_non_stream_response(p, &json!({"choices":[{"message":msg}]}));
            assert_eq!(m.classify(&resp, true), expected);
        }
        let schema = json!([{"function":{"name":"tap","parameters":{"required":["id"]}}}]);
        for (args, expected) in [
            ("{\"id\":", Finish::Invalid),
            ("{}", Finish::Invalid),
            ("{\"id\":3}", Finish::Tools),
        ] {
            let val = json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{"function":{"name":"tap","arguments":args}}]}}]});
            let (resp, _, m) = parse_non_stream_response(p, &val);
            assert_eq!(m.tool_result(&resp, &schema), expected);
        }
    }

    #[test]
    fn output_caps_follow_endpoint_and_window() {
        let limits =
            RequestBudget::new(1_048_576, None).bind("local-caps", "test", "openai_chat", "主对话");
        let agent = OutputPolicy::AGENT;
        let full = limits.policy(agent, &[], true);
        assert_eq!(full.initial, 65536);
        assert_eq!(
            rejected_limit("HTTP 400: max_tokens must be <= 32,768", 65536),
            Some(32768)
        );
        assert!(full.ceiling > 16384);
        let fitted = limits.policy(OutputPolicy::SUMMARY, &[], false);
        assert_eq!((fitted.initial, fitted.ceiling), (4096, 8192));
        let small = RequestBudget::new(8192, None);
        let p = small.policy(agent, &[], true);
        assert_eq!((p.initial, p.ceiling), (7552, 7552));
        for role in [agent, OutputPolicy::EXPLORE] {
            let wide = limits.with_output(131072).policy(role, &[], false);
            assert_eq!((wide.initial, wide.ceiling), (131072, 131072));
        }
        let low = limits
            .with_output(512)
            .policy(OutputPolicy::SUMMARY, &[], false);
        assert_eq!((low.initial, low.ceiling), (512, 512));
        let msgs = [serde_json::json!({"role":"user","content":"风".repeat(6500)})];
        let p = small.policy(agent, &msgs, false);
        assert!(p.initial < 2048 && small.check(&msgs, p.initial).is_ok());
        observe_models(
            "local-caps",
            Protocol::OpenAiChat,
            None,
            &serde_json::json!({"data":[
            {"id":"test","context_length":500000,"top_provider":{"max_completion_tokens":6000}}]}),
        );
        let mut policy = limits.policy(agent, &[], true);
        assert_eq!((policy.initial, policy.ceiling), (6000, 6000));
        assert_eq!(
            limits.lower_after_rejection(
                &mut policy,
                6000,
                "HTTP 400: max_tokens must be in [1, 4096]",
                0
            ),
            Some(4096)
        );
        assert_eq!(limits.policy(agent, &[], true).ceiling, 4096);
        assert_eq!(
            rejected_limit("HTTP 400: context length, max_tokens must be <= 500", 8192),
            None
        );
        assert_eq!(
            rejected_limit("HTTP 429: max_tokens must be <= 500", 8192),
            None
        );
        assert_eq!(
            rejected_limit(
                "HTTP 422: max_output_tokens must be less than or equal to 2048",
                8192
            ),
            Some(2048)
        );
        observe_models(
            "local-caps",
            Protocol::Gemini,
            None,
            &serde_json::json!({"models":[{"name":"models/test","outputTokenLimit":5000}]}),
        );
        assert_eq!(
            limits
                .bind("local-caps", "test", "gemini", "主对话")
                .policy(agent, &[], true)
                .ceiling,
            5000
        );
    }

    #[test]
    fn 仅对可恢复异常重试且至多三次() {
        let p = OutputPolicy::AGENT;
        assert_eq!(p.next(0, 8192, Finish::Length), Some(16384));
        assert_eq!(p.next(1, 16384, Finish::Length), Some(32768));
        assert_eq!(p.next(2, 8192, Finish::Length), None);
        assert_eq!(p.next(0, 8192, Finish::Invalid), Some(8192));
        assert_eq!(p.next(1, 8192, Finish::Empty), Some(8192));
        for f in [
            Finish::Stop,
            Finish::Tools,
            Finish::Filtered,
            Finish::Context,
            Finish::Failed,
        ] {
            assert_eq!(p.next(0, 8192, f), None);
        }
    }
}
