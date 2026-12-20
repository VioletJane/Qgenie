//! 多协议大模型统一适配层。
//!
//! 统一支持四种主流接口协议：
//!   1. `openai_chat`      — OpenAI Chat Completions (`/chat/completions`)，默认
//!   2. `openai_responses` — OpenAI Responses (`/responses`)
//!   3. `anthropic`        — Anthropic Messages (`/v1/messages` 或 `/messages`)
//!   4. `gemini`           — Google Gemini API (`/models/{model}:streamGenerateContent` / `:generateContent`)
//!
//! 同时提供：
//!   - 统一推理等级（`reasoning_effort`: `""` / `"none"` / `"low"` / `"medium"` / `"high"`）自动翻译 + 400 自动退避重试
//!   - 全协议获取可用模型列表（`/models`、Anthropic `/v1/models`、Gemini `/v1beta/models`、Ollama `/api/tags`）
//!   - 全协议连接测试、单轮补全（上下文压缩 / 插件 Agent）与流式工具调用（主 Agent）

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
mod transport;
pub(crate) use transport::route_scope;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::token_budget::{Generation, Finish, RequestBudget};
use crate::token_trace::{self, Trace, Wire};
use crate::runner::{ChatResp, SseAccumulator, ThinkTagSplitter, ToolCall};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    Gemini,
}

impl Protocol {
    pub fn parse(raw: &str, base_url: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai_responses" | "responses" | "openai-responses" => Protocol::OpenAiResponses,
            "anthropic" | "anthropic_messages" | "anthropic-messages" | "claude" => {
                Protocol::Anthropic
            }
            "gemini" | "gemini_api" | "gemini-api" | "google" => Protocol::Gemini,
            "openai_chat" | "openai" | "chat" | "openai-chat" => Protocol::OpenAiChat,
            _ => {
                let u = base_url.trim().to_ascii_lowercase();
                if u.contains("api.anthropic.com") {
                    Protocol::Anthropic
                } else if u.contains("generativelanguage.googleapis.com") && !u.contains("/openai") {
                    Protocol::Gemini
                } else {
                    Protocol::OpenAiChat
                }
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::OpenAiChat => "openai_chat",
            Protocol::OpenAiResponses => "openai_responses",
            Protocol::Anthropic => "anthropic",
            Protocol::Gemini => "gemini",
        }
    }
}

pub fn normalize_protocol(raw: &str, base_url: &str) -> String {
    Protocol::parse(raw, base_url).as_str().to_string()
}

pub fn normalize_reasoning_effort(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" => "none".into(),
        "low" => "low".into(),
        "medium" | "mid" => "medium".into(),
        "high" => "high".into(),
        _ => String::new(),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModelInfo {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub output_limit: Option<u32>,
}

fn trim_base(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

fn anthropic_endpoint(base_url: &str, tail: &str) -> String {
    let b = trim_base(base_url);
    if b.ends_with("/v1") || b.ends_with("/v1beta") {
        format!("{b}/{tail}")
    } else if b.ends_with(&format!("/{tail}")) {
        b
    } else {
        format!("{b}/v1/{tail}")
    }
}

fn gemini_base(base_url: &str) -> String {
    let b = trim_base(base_url);
    if b.ends_with("/v1beta") || b.ends_with("/v1") || b.ends_with("/v1alpha") {
        b
    } else {
        format!("{b}/v1beta")
    }
}

fn openai_endpoint(base_url: &str, suffix: &str) -> String {
    let b = trim_base(base_url);
    if b.ends_with(&format!("/{suffix}")) {
        b
    } else {
        format!("{b}/{suffix}")
    }
}

fn extract_error_message(raw: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
        if let Some(m) = v
            .get("error")
            .and_then(|e| e.get("message").or_else(|| e.as_str().map(|_| e)))
            .and_then(|m| m.as_str())
        {
            if !m.trim().is_empty() {
                return m.trim().to_string();
            }
        }
        if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
            if !m.trim().is_empty() {
                return m.trim().to_string();
            }
        }
        // Gemini 错误有时是数组 `[ { "error": { "message": "..." } } ]`
        if let Some(m) = v
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x.get("error"))
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            if !m.trim().is_empty() {
                return m.trim().to_string();
            }
        }
    }
    raw.trim().chars().take(240).collect()
}

// 只针对图像格式/能力拒绝降级，不把认证、限流或网络故障当成模型没有视觉。
pub(crate) fn rejects_image(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    if ["401", "403", "429", "timeout", "超时"].iter().any(|v| e.contains(v)) {
        return false;
    }
    e.contains("http 413") || e.contains("text-only") || e.contains("only supports text")
        || (["image", "vision", "multimodal", "图片", "图像", "视觉", "多模态", "content must be a string"]
            .iter().any(|v| e.contains(v))
            && ["400", "422", "unsupported", "not support", "not allowed", "不支持", "invalid", "only text"]
                .iter().any(|v| e.contains(v)))
}

fn is_reasoning_param_rejection(err: &str) -> bool {
    let l = err.to_ascii_lowercase();
    (l.contains("http 400") || l.contains("http 422"))
        && (l.contains("reasoning")
            || l.contains("thinking")
            || l.contains("enable_thinking")
            || l.contains("budget_tokens")
            || l.contains("unknown field")
            || l.contains("unsupported")
            || l.contains("extra_forbidden")
            || l.contains("unrecognized"))
}

pub(crate) fn request_json(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&Value>,
    timeout_secs: u64,
) -> Result<(Value, u64), String> {
    guarded_request(method, url, headers, body, &|| Ok(timeout_secs), &Wire::new())
}

fn guarded_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&Value>,
    remaining: &dyn Fn() -> Result<u64, String>,
    wire: &Wire,
) -> Result<(Value, u64), String> {
    let (payload,ms)=transport::send(method,url,headers,body,false,wire,remaining,
        std::time::Duration::MAX,|_|Ok(false))?;
    let val: Value =
        serde_json::from_str(payload.trim()).map_err(|e| format!("响应不是有效 JSON: {e}"))?;
    Ok((val, ms))
}

pub(crate) fn auth_headers(proto: Protocol, api_key: &str) -> Vec<(String, String)> {
    let key = api_key.trim();
    match proto {
        Protocol::OpenAiChat | Protocol::OpenAiResponses => {
            if key.is_empty() {
                Vec::new()
            } else {
                vec![("Authorization".into(), format!("Bearer {key}"))]
            }
        }
        Protocol::Anthropic => {
            let mut h = vec![("anthropic-version".into(), "2023-06-01".into())];
            if !key.is_empty() {
                h.push(("x-api-key".into(), key.to_string()));
            }
            h
        }
        Protocol::Gemini => {
            if key.is_empty() {
                Vec::new()
            } else {
                vec![("x-goog-api-key".into(), key.to_string())]
            }
        }
    }
}

/* ================= 1. 获取可用模型列表 ================= */

pub fn parse_models_list(proto: Protocol, v: &Value) -> Vec<RemoteModelInfo> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    match proto {
        Protocol::Gemini => {
            if let Some(arr) = v.get("models").and_then(|x| x.as_array()) {
                for item in arr {
                    // 若声明了 supportedGenerationMethods，过滤掉纯 embedding/aqa 等不可对话模型
                    if let Some(methods) = item
                        .get("supportedGenerationMethods")
                        .and_then(|m| m.as_array())
                    {
                        let can_gen = methods
                            .iter()
                            .filter_map(|m| m.as_str())
                            .any(|s| s == "generateContent" || s == "streamGenerateContent");
                        if !can_gen {
                            continue;
                        }
                    }
                    let raw_id = item
                        .get("name")
                        .and_then(|s| s.as_str())
                        .or_else(|| item.get("id").and_then(|s| s.as_str()))
                        .unwrap_or("")
                        .trim();
                    let id = raw_id.strip_prefix("models/").unwrap_or(raw_id).to_string();
                    if id.is_empty() || !seen.insert(id.clone()) {
                        continue;
                    }
                    let label = item
                        .get("displayName")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let ctx = item
                        .get("inputTokenLimit")
                        .and_then(|n| n.as_u64())
                        .filter(|n| (1_024..=10_000_000).contains(n));
                    out.push(RemoteModelInfo {
                        id,
                        label,
                        context_length: ctx,
                        output_limit: crate::token_budget::output_from_model(item),
                    });
                }
            }
        }
        Protocol::Anthropic => {
            if let Some(arr) = v.get("data").and_then(|x| x.as_array()) {
                for item in arr {
                    let id = item
                        .get("id")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if id.is_empty() || !seen.insert(id.clone()) {
                        continue;
                    }
                    let label = item
                        .get("display_name")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let ctx = crate::agent::extract_context_from_json(item, &id);
                    out.push(RemoteModelInfo {
                        id,
                        label,
                        context_length: ctx,
                        output_limit: crate::token_budget::output_from_model(item),
                    });
                }
            }
        }
        Protocol::OpenAiChat | Protocol::OpenAiResponses => {
            if let Some(arr) = v.get("data").and_then(|x| x.as_array()) {
                for item in arr {
                    let id = item
                        .get("id")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if id.is_empty() || !seen.insert(id.clone()) {
                        continue;
                    }
                    let label = item
                        .get("name")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let ctx = crate::agent::extract_context_from_json(item, &id);
                    out.push(RemoteModelInfo {
                        id,
                        label,
                        context_length: ctx,
                        output_limit: crate::token_budget::output_from_model(item),
                    });
                }
            } else if let Some(arr) = v.get("models").and_then(|x| x.as_array()) {
                // Ollama `/api/tags` 或非标准 `{ "models": [...] }`
                for item in arr {
                    let id = item
                        .get("name")
                        .or_else(|| item.get("model"))
                        .or_else(|| item.get("id"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if id.is_empty() || !seen.insert(id.clone()) {
                        continue;
                    }
                    let ctx = crate::agent::extract_context_from_json(item, &id);
                    out.push(RemoteModelInfo {
                        id,
                        label: String::new(),
                        context_length: ctx,
                        output_limit: crate::token_budget::output_from_model(item),
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub fn list_models(
    base_url: &str,
    api_key: &str,
    protocol_raw: &str,
) -> Result<Vec<RemoteModelInfo>, String> {
    let base = trim_base(base_url);
    if base.is_empty() {
        return Err("请先填写 API 地址".into());
    }
    let proto = Protocol::parse(protocol_raw, &base);
    let headers = auth_headers(proto, api_key);

    let primary_url = match proto {
        Protocol::Anthropic => anthropic_endpoint(&base, "models?limit=100"),
        Protocol::Gemini => format!("{}/models?pageSize=100", gemini_base(&base)),
        Protocol::OpenAiChat | Protocol::OpenAiResponses => openai_endpoint(&base, "models"),
    };

    match request_json("GET", &primary_url, &headers, None, 12) {
        Ok((v, _)) => {
            crate::token_budget::observe_models(&base,proto,None,&v);
            let list = parse_models_list(proto, &v);
            if !list.is_empty() {
                return Ok(list);
            }
            // OpenAI 兼容但返回空列表时尝试一次 Ollama `/api/tags`
            if matches!(proto, Protocol::OpenAiChat | Protocol::OpenAiResponses) {
                if let Some(root) = base.strip_suffix("/v1") {
                    let tags_url = format!("{root}/api/tags");
                    if let Ok((tv, _)) = request_json("GET", &tags_url, &headers, None, 6) {
                        let tlist = parse_models_list(proto, &tv);
                        if !tlist.is_empty() {
                            return Ok(tlist);
                        }
                    }
                }
            }
            Err("端点返回了空的模型列表，可改用「+ 添加模型」手动填写".into())
        }
        Err(first_err) => {
            // Ollama / 本地服务兜底 `/api/tags`
            if matches!(proto, Protocol::OpenAiChat | Protocol::OpenAiResponses) {
                let root = base.strip_suffix("/v1").unwrap_or(&base);
                let tags_url = format!("{root}/api/tags");
                if let Ok((tv, _)) = request_json("GET", &tags_url, &headers, None, 6) {
                    let tlist = parse_models_list(proto, &tv);
                    if !tlist.is_empty() {
                        return Ok(tlist);
                    }
                }
            }
            Err(format!("获取模型列表失败（{first_err}）"))
        }
    }
}

/* ================= 2. 协议转换（OpenAI 消息/工具 -> Anthropic / Responses / Gemini） ================= */

fn split_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("image/png").trim();
    if data.trim().is_empty() {
        return None;
    }
    Some((mime.to_string(), data.trim().to_string()))
}

fn sanitize_schema_for_gemini(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if matches!(
                    k.as_str(),
                    "additionalProperties" | "$schema" | "default" | "title"
                ) {
                    continue;
                }
                out.insert(k.clone(), sanitize_schema_for_gemini(val));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_schema_for_gemini).collect()),
        other => other.clone(),
    }
}

fn apply_openai_chat_reasoning(body: &mut Value, base_url: &str, model: &str, effort: &str) {
    let eff = normalize_reasoning_effort(effort);
    if eff.is_empty() {
        return;
    }
    let u = base_url.to_ascii_lowercase();
    let m = model.to_ascii_lowercase();
    // 阿里云百炼 / 硅基流动等 Qwen3 / DeepSeek-V3.2 接口兼容 `enable_thinking`
    let is_cn_toggle = u.contains("dashscope.aliyuncs.com")
        || (u.contains("siliconflow") && (m.contains("qwen3") || m.contains("deepseek")));
    if is_cn_toggle && eff == "none" {
        body["enable_thinking"] = json!(false);
        return;
    }
    body["reasoning_effort"] = json!(eff);
}

fn build_anthropic_body(
    model: &str,
    messages: &[Value],
    tools: Option<&Value>,
    max_tokens: u32,
    temperature: Option<f64>,
    effort: &str,
    stream: bool,
) -> Value {
    let mut system_parts: Vec<String> = Vec::new();
    let mut out_msgs: Vec<Value> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "system" => {
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.trim().is_empty() {
                        system_parts.push(s.to_string());
                    }
                }
            }
            "user" => {
                let mut blocks = Vec::new();
                match msg.get("content") {
                    Some(Value::String(s)) => {
                        if !s.is_empty() {
                            blocks.push(json!({ "type": "text", "text": s }));
                        }
                    }
                    Some(Value::Array(arr)) => {
                        for part in arr {
                            match part.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                                        blocks.push(json!({ "type": "text", "text": t }));
                                    }
                                }
                                "image_url" => {
                                    if let Some(u) = part
                                        .get("image_url")
                                        .and_then(|i| i.get("url"))
                                        .and_then(|x| x.as_str())
                                    {
                                        if let Some((mime, data)) = split_data_url(u) {
                                            blocks.push(json!({
                                                "type": "image",
                                                "source": {
                                                    "type": "base64",
                                                    "media_type": mime,
                                                    "data": data,
                                                }
                                            }));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": " " }));
                }
                if let Some(last) = out_msgs.last_mut() {
                    if last.get("role").and_then(|r| r.as_str()) == Some("user") {
                        if let Some(arr) = last.get_mut("content").and_then(|c| c.as_array_mut()) {
                            arr.extend(blocks);
                            continue;
                        }
                    }
                }
                out_msgs.push(json!({ "role": "user", "content": blocks }));
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.is_empty() {
                        blocks.push(json!({ "type": "text", "text": s }));
                    }
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("call_0");
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        let args_str = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("{}");
                        let input: Value = serde_json::from_str(args_str).unwrap_or(json!({}));
                        if !name.is_empty() {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": input,
                            }));
                        }
                    }
                }
                if !blocks.is_empty() {
                    out_msgs.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
            "tool" => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("call_0");
                let text = msg
                    .get("content")
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": text,
                });
                if let Some(last) = out_msgs.last_mut() {
                    if last.get("role").and_then(|r| r.as_str()) == Some("user") {
                        if let Some(arr) = last.get_mut("content").and_then(|c| c.as_array_mut()) {
                            arr.push(block);
                            continue;
                        }
                    }
                }
                out_msgs.push(json!({ "role": "user", "content": [block] }));
            }
            _ => {}
        }
    }

    let eff = normalize_reasoning_effort(effort);
    let think_budget: Option<u32> = match eff.as_str() {
        "low" => Some(2048),
        "medium" => Some(8192),
        "high" => Some(16384),
        _ => None,
    };
    // 预留正文空间。预算不够容纳最低思考额度时省略可选推理参数。
    let think_budget = think_budget.map(|n| n.min(max_tokens.saturating_sub(1024)))
        .filter(|n| *n >= 1024);

    let mut body = json!({
        "model": model,
        "messages": out_msgs,
        "max_tokens": max_tokens,
        "stream": stream,
    });
    if !system_parts.is_empty() {
        body["system"] = json!(system_parts.join("\n\n"));
    }
    if let Some(tb) = think_budget {
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": tb });
        // Anthropic 启用扩展思考时要求不得传非 1.0 的 temperature
    } else if let Some(t) = temperature {
        body["temperature"] = json!(t);
    }
    if let Some(ts) = tools.and_then(|t| t.as_array()) {
        let mut atools = Vec::new();
        for t in ts {
            if let Some(f) = t.get("function") {
                let name = f.get("name").and_then(|x| x.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let desc = f.get("description").and_then(|x| x.as_str()).unwrap_or("");
                let schema = f.get("parameters").cloned().unwrap_or_else(|| {
                    json!({"type": "object", "properties": {}})
                });
                atools.push(json!({
                    "name": name,
                    "description": desc,
                    "input_schema": schema,
                }));
            }
        }
        if !atools.is_empty() {
            body["tools"] = Value::Array(atools);
        }
    }
    body
}

fn build_responses_body(
    model: &str,
    messages: &[Value],
    tools: Option<&Value>,
    max_tokens: u32,
    temperature: Option<f64>,
    effort: &str,
    stream: bool,
) -> Value {
    let mut instructions = Vec::new();
    let mut input_items = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "system" => {
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.trim().is_empty() {
                        instructions.push(s.to_string());
                    }
                }
            }
            "user" => {
                let mut content = Vec::new();
                match msg.get("content") {
                    Some(Value::String(s)) => {
                        content.push(json!({ "type": "input_text", "text": s }));
                    }
                    Some(Value::Array(arr)) => {
                        for part in arr {
                            match part.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                                        content.push(json!({ "type": "input_text", "text": t }));
                                    }
                                }
                                "image_url" => {
                                    if let Some(u) = part
                                        .get("image_url")
                                        .and_then(|i| i.get("url"))
                                        .and_then(|x| x.as_str())
                                    {
                                        content.push(json!({
                                            "type": "input_image",
                                            "image_url": u,
                                        }));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                input_items.push(json!({ "role": "user", "content": content }));
            }
            "assistant" => {
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.trim().is_empty() {
                        input_items.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": s }],
                        }));
                    }
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        let call_id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("call_0");
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        let args = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("{}");
                        if !name.is_empty() {
                            input_items.push(json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": name,
                                "arguments": args,
                            }));
                        }
                    }
                }
            }
            "tool" => {
                let call_id = msg
                    .get("tool_call_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("call_0");
                let out = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
                input_items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": out,
                }));
            }
            _ => {}
        }
    }

    let mut body = json!({
        "model": model,
        "input": input_items,
        "max_output_tokens": max_tokens,
        "stream": stream,
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n\n"));
    }
    let eff = normalize_reasoning_effort(effort);
    if matches!(eff.as_str(), "low" | "medium" | "high") {
        body["reasoning"] = json!({ "effort": eff });
    } else if let Some(t) = temperature {
        body["temperature"] = json!(t);
    }
    if let Some(ts) = tools.and_then(|t| t.as_array()) {
        let mut rtools = Vec::new();
        for t in ts {
            if let Some(f) = t.get("function") {
                let name = f.get("name").and_then(|x| x.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                rtools.push(json!({
                    "type": "function",
                    "name": name,
                    "description": f.get("description").and_then(|x| x.as_str()).unwrap_or(""),
                    "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}})),
                }));
            }
        }
        if !rtools.is_empty() {
            body["tools"] = Value::Array(rtools);
            body["tool_choice"] = json!("auto");
        }
    }
    body
}

fn build_gemini_body(
    messages: &[Value],
    tools: Option<&Value>,
    max_tokens: u32,
    temperature: Option<f64>,
    effort: &str,
) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    // 记住 tool_call_id -> function.name，供 Gemini functionResponse 使用
    let mut id_to_name = std::collections::HashMap::<String, String>::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "system" => {
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.trim().is_empty() {
                        system_parts.push(json!({ "text": s }));
                    }
                }
            }
            "user" => {
                let mut parts = Vec::new();
                match msg.get("content") {
                    Some(Value::String(s)) => {
                        if !s.is_empty() {
                            parts.push(json!({ "text": s }));
                        }
                    }
                    Some(Value::Array(arr)) => {
                        for part in arr {
                            match part.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                                        parts.push(json!({ "text": t }));
                                    }
                                }
                                "image_url" => {
                                    if let Some(u) = part
                                        .get("image_url")
                                        .and_then(|i| i.get("url"))
                                        .and_then(|x| x.as_str())
                                    {
                                        if let Some((mime, data)) = split_data_url(u) {
                                            parts.push(json!({
                                                "inlineData": {
                                                    "mimeType": mime,
                                                    "data": data,
                                                }
                                            }));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if !parts.is_empty() {
                    if let Some(last) = contents.last_mut() {
                        if last.get("role").and_then(|r| r.as_str()) == Some("user") {
                            if let Some(arr) = last.get_mut("parts").and_then(|p| p.as_array_mut())
                            {
                                arr.extend(parts);
                                continue;
                            }
                        }
                    }
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
            }
            "assistant" => {
                let mut parts = Vec::new();
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.is_empty() {
                        parts.push(json!({ "text": s }));
                    }
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        let args_s = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("{}");
                        let args: Value = serde_json::from_str(args_s).unwrap_or(Value::Null);
                        if !name.is_empty() {
                            if !id.is_empty() {
                                id_to_name.insert(id.to_string(), name.to_string());
                            }
                            parts.push(json!({
                                "functionCall": { "name": name, "args": args }
                            }));
                        }
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
            "tool" => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let name = id_to_name
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string());
                let text = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
                let part = json!({
                    "functionResponse": {
                        "name": name,
                        "response": { "result": text },
                    }
                });
                if let Some(last) = contents.last_mut() {
                    if last.get("role").and_then(|r| r.as_str()) == Some("user") {
                        if let Some(arr) = last.get_mut("parts").and_then(|p| p.as_array_mut()) {
                            arr.push(part);
                            continue;
                        }
                    }
                }
                contents.push(json!({ "role": "user", "parts": [part] }));
            }
            _ => {}
        }
    }

    let mut gen_cfg = json!({ "maxOutputTokens": max_tokens });
    if let Some(t) = temperature {
        gen_cfg["temperature"] = json!(t);
    }
    let eff = normalize_reasoning_effort(effort);
    if !eff.is_empty() {
        let tb: i64 = match eff.as_str() {
            "none" => 0,
            "low" => 2048,
            "medium" => 8192,
            "high" => 24576,
            _ => -1,
        };
        if tb >= 0 {
            let room = max_tokens.saturating_sub(512) as i64;
            if tb == 0 || room >= 512 {
                gen_cfg["thinkingConfig"] = json!({ "thinkingBudget": tb.min(room) });
            }
        }
    }

    let mut body = json!({
        "contents": contents,
        "generationConfig": gen_cfg,
    });
    if !system_parts.is_empty() {
        body["systemInstruction"] = json!({ "parts": system_parts });
    }
    if let Some(ts) = tools.and_then(|t| t.as_array()) {
        let mut decls = Vec::new();
        for t in ts {
            if let Some(f) = t.get("function") {
                let name = f.get("name").and_then(|x| x.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let mut d = json!({
                    "name": name,
                    "description": f.get("description").and_then(|x| x.as_str()).unwrap_or(""),
                });
                if let Some(p) = f.get("parameters") {
                    d["parameters"] = sanitize_schema_for_gemini(p);
                }
                decls.push(d);
            }
        }
        if !decls.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }
    }
    body
}

/* ================= 3. 非流式响应统一解析 ================= */

fn build_raw_calls(calls: &[ToolCall]) -> Value {
    if calls.is_empty() {
        return Value::Null;
    }
    Value::Array(
        calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "type": "function",
                    "function": {
                        "name": c.name,
                        "arguments": c.args.to_string(),
                    }
                })
            })
            .collect(),
    )
}

pub fn parse_non_stream_response(proto: Protocol, v: &Value) -> (ChatResp, String, Generation) {
    let mut meta = Generation::default();
    meta.observe(proto, v);
    match proto {
        Protocol::OpenAiChat => {
            let msg = &v["choices"][0]["message"];
            let raw_content = msg["content"].as_str().unwrap_or("");
            let mut splitter = ThinkTagSplitter::default();
            let mut display_t = msg["reasoning_content"]
                .as_str()
                .or_else(|| msg["reasoning"].as_str())
                .unwrap_or("")
                .to_string();
            let mut clean_content = String::new();
            splitter.push(raw_content, &mut display_t, &mut clean_content);
            splitter.flush(&mut display_t, &mut clean_content);
            let api_reasoning = msg["reasoning_content"]
                .as_str()
                .filter(|r| !r.trim().is_empty())
                .map(|r| r.to_string());
            let raw = msg["tool_calls"].clone();
            let mut calls = Vec::new();
            if let Some(arr) = raw.as_array() {
                for c in arr {
                    let name = c["function"]["name"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .to_lowercase();
                    let args_s = c["function"]["arguments"].as_str().unwrap_or("{}");
                    let args = serde_json::from_str(args_s).unwrap_or(Value::Null);
                    calls.push(ToolCall {
                        id: c["id"].as_str().unwrap_or("").to_string(),
                        name,
                        args,
                    });
                }
            }
            (
                ChatResp {
                    content: clean_content.trim_start_matches('\n').to_string(),
                    calls,
                    raw_calls: raw,
                    reasoning: api_reasoning,
                },
                display_t,
                meta,
            )
        }
        Protocol::Anthropic => {
            let mut text = String::new();
            let mut think = String::new();
            let mut calls = Vec::new();
            if let Some(arr) = v.get("content").and_then(|c| c.as_array()) {
                for b in arr {
                    match b.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "thinking" => {
                            if let Some(t) = b.get("thinking").and_then(|x| x.as_str()) {
                                think.push_str(t);
                            }
                        }
                        "text" => {
                            if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                                text.push_str(t);
                            }
                        }
                        "tool_use" => {
                            let id = b.get("id").and_then(|x| x.as_str()).unwrap_or("call_0");
                            let name = b
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_lowercase();
                            let args = b.get("input").cloned().unwrap_or(json!({}));
                            if !name.is_empty() {
                                calls.push(ToolCall {
                                    id: id.to_string(),
                                    name,
                                    args,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            let raw_calls = build_raw_calls(&calls);
            (
                ChatResp {
                    content: text.trim_start_matches('\n').to_string(),
                    calls,
                    raw_calls,
                    reasoning: None,
                },
                think,
                meta,
            )
        }
        Protocol::OpenAiResponses => {
            let mut text = String::new();
            let mut think = String::new();
            let mut calls = Vec::new();
            if let Some(s) = v.get("output_text").and_then(|x| x.as_str()) {
                text.push_str(s);
            }
            if let Some(arr) = v.get("output").and_then(|x| x.as_array()) {
                for item in arr {
                    match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "reasoning" => {
                            if let Some(sum) = item.get("summary").and_then(|x| x.as_array()) {
                                for s in sum {
                                    if let Some(t) = s.get("text").and_then(|x| x.as_str()) {
                                        if !think.is_empty() {
                                            think.push('\n');
                                        }
                                        think.push_str(t);
                                    }
                                }
                            }
                        }
                        "message" => {
                            if text.is_empty() {
                                if let Some(cs) = item.get("content").and_then(|x| x.as_array()) {
                                    for c in cs {
                                        if let Some(t) = c.get("text").and_then(|x| x.as_str()) {
                                            text.push_str(t);
                                        }
                                    }
                                }
                            }
                        }
                        "function_call" => {
                            let id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("call_0");
                            let name = item
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_lowercase();
                            let args_s = item
                                .get("arguments")
                                .and_then(|x| x.as_str())
                                .unwrap_or("{}");
                            let args = serde_json::from_str(args_s).unwrap_or(Value::Null);
                            if !name.is_empty() {
                                calls.push(ToolCall {
                                    id: id.to_string(),
                                    name,
                                    args,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            let raw_calls = build_raw_calls(&calls);
            (
                ChatResp {
                    content: text.trim_start_matches('\n').to_string(),
                    calls,
                    raw_calls,
                    reasoning: None,
                },
                think,
                meta,
            )
        }
        Protocol::Gemini => {
            let mut text = String::new();
            let mut think = String::new();
            let mut calls = Vec::new();
            if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
                for (idx, p) in parts.iter().enumerate() {
                    let is_thought = p.get("thought").and_then(|x| x.as_bool()).unwrap_or(false);
                    if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                        if is_thought {
                            think.push_str(t);
                        } else {
                            text.push_str(t);
                        }
                    }
                    if let Some(fc) = p.get("functionCall") {
                        let name = fc
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_lowercase();
                        let args = fc.get("args").cloned().unwrap_or(json!({}));
                        if !name.is_empty() {
                            calls.push(ToolCall {
                                id: format!("gem_call_{idx}"),
                                name,
                                args,
                            });
                        }
                    }
                }
            }
            let raw_calls = build_raw_calls(&calls);
            (
                ChatResp {
                    content: text.trim_start_matches('\n').to_string(),
                    calls,
                    raw_calls,
                    reasoning: None,
                },
                think,
                meta,
            )
        }
    }
}

/* ================= 4. 连接测试 & 单轮文本/视觉补全 ================= */

pub(crate) struct Completion {
    pub text: String,
    pub reasoning: String,
    pub finish: Finish,
    pub usage: crate::token_budget::Usage,
}

pub(crate) fn complete_once(
    protocol: &str,
    url: &str,
    model: &str,
    key: &str,
    messages: &[Value],
    cap: u32,
    temperature: Option<f64>,
    effort: &str,
    json_mode: bool,
    remaining: &dyn Fn() -> Result<u64, String>,
    wire: &Wire,
) -> Result<Completion, String> {
    let (resp, reasoning, meta, _) = request_completion(
        protocol,
        url,
        model,
        key,
        messages,
        cap,
        temperature,
        effort,
        json_mode,
        remaining,
        wire,
    )?;
    Ok(Completion {
        finish: meta.classify(&resp, json_mode),
        usage: meta.normalized(Protocol::parse(protocol, url)),
        text: resp.content,
        reasoning,
    })
}

/// 只重试生成。调用者在返回成功之后才处理动作或业务状态。
pub(crate) fn generate(
    policy: crate::token_budget::OutputPolicy,
    trace: &mut Trace,
    limits: RequestBudget,
    messages: &[Value],
    deadline: std::time::Instant,
    cancelled: &dyn Fn() -> bool,
    mut request: impl FnMut(u32, u64, &Wire) -> Result<Completion, String>,
    valid: impl Fn(&str) -> bool,
) -> Result<Completion, String> {
    let mut policy = limits.policy(policy, messages, false);
    let mut cap = policy.initial;
    for attempt in 0..crate::token_budget::OutputPolicy::ATTEMPTS {
        if cancelled() {
            return Err("已打断".into());
        }
        token_trace::seconds_left(deadline)?;
        limits.check(messages, cap)?;
        let wire = Wire::new();
        let mut reply = match request(cap, trace.input.saturating_add(trace.output), &wire) {
            Ok(reply) => reply,
            Err(e) => {
                trace.record(wire, limits, messages, cap, attempt, Err(&e));
                if let Some(lower) = limits.lower_after_rejection(&mut policy, cap, &e, attempt) {
                    cap = lower;
                    continue;
                }
                if token_trace::backoff(&e, attempt, deadline, cancelled)? {
                    continue;
                }
                return Err(e);
            }
        };
        if reply.finish == Finish::Tools || (reply.finish == Finish::Stop && !valid(&reply.text)) {
            reply.finish = Finish::Invalid;
        }
        trace.record(
            wire,
            limits,
            messages,
            cap,
            attempt,
            Ok((reply.finish, &reply.usage)),
        );
        if cancelled() {
            return Err("已打断".into());
        }
        if std::time::Instant::now() >= deadline {
            return Err("模型请求已到时限".into());
        }
        if reply.finish == Finish::Stop {
            return Ok(reply);
        }
        // 上一次真实输入可能修正了窗口余量，固定消息不能靠裁剪腾出空间。
        if reply.finish == Finish::Length {
            policy = limits.policy(policy, messages, false);
        }
        let Some(next) = policy.next(attempt, cap, reply.finish) else {
            return Err(format!(
                "{}（输出上限 {cap}）",
                reply.finish.error().unwrap_or("响应异常")
            ));
        };
        cap = next;
    }
    unreachable!()
}

fn request_completion(
    protocol_raw: &str,
    base_url: &str,
    model: &str,
    api_key: &str,
    messages: &[Value],
    max_tokens: u32,
    temperature: Option<f64>,
    effort: &str,
    json_mode: bool,
    remaining: &dyn Fn() -> Result<u64, String>,
    wire: &Wire,
) -> Result<(ChatResp, String, Generation, u64), String> {
    let proto = Protocol::parse(protocol_raw, base_url);
    let headers = auth_headers(proto, api_key);
    let url = match proto {
        Protocol::OpenAiChat => openai_endpoint(base_url, "chat/completions"),
        Protocol::OpenAiResponses => openai_endpoint(base_url, "responses"),
        Protocol::Anthropic => anthropic_endpoint(base_url, "messages"),
        Protocol::Gemini => format!(
            "{}/models/{}:generateContent",
            gemini_base(base_url),
            model.trim()
        ),
    };

    let make_body = |eff_use: &str| -> Value {
        match proto {
            Protocol::OpenAiChat => {
                let mut b = json!({
                    "model": model,
                    "messages": messages,
                    "max_tokens": max_tokens,
                    "stream": false,
                });
                if let Some(t) = temperature {
                    b["temperature"] = json!(t);
                }
                if json_mode {
                    b["response_format"] = json!({ "type": "json_object" });
                }
                apply_openai_chat_reasoning(&mut b, base_url, model, eff_use);
                b
            }
            Protocol::OpenAiResponses => build_responses_body(
                model,
                messages,
                None,
                max_tokens,
                temperature,
                eff_use,
                false,
            ),
            Protocol::Anthropic => build_anthropic_body(
                model,
                messages,
                None,
                max_tokens,
                temperature,
                eff_use,
                false,
            ),
            Protocol::Gemini => {
                let mut b = build_gemini_body(messages, None, max_tokens, temperature, eff_use);
                if json_mode {
                    b["generationConfig"]["responseMimeType"] = json!("application/json");
                }
                b
            }
        }
    };

    let body = make_body(effort);
    let res = match guarded_request("POST", &url, &headers, Some(&body), remaining, wire) {
        Err(ref e)
            if !normalize_reasoning_effort(effort).is_empty()
                && is_reasoning_param_rejection(e) =>
        {
            wire.fallback("ReasoningParameter");
            let fallback_body = make_body("");
            guarded_request(
                "POST",
                &url,
                &headers,
                Some(&fallback_body),
                remaining,
                wire,
            )
        }
        other => other,
    };

    let (val, ms) = res?;
    let (resp, think, meta) = parse_non_stream_response(proto, &val);
    Ok((resp, think, meta, ms))
}

pub fn test_model(
    protocol_raw: &str,
    base_url: &str,
    model: &str,
    api_key: &str,
) -> crate::agent::TestModelResult {
    let _route=route_scope();
    let wire=Wire::new();
    let fallback_context = crate::runner::model_window(model) as u64;
    let msgs = vec![json!({ "role": "user", "content": "回复两个字：可用" })];
    let proto = Protocol::parse(protocol_raw, base_url);
    let max_tok = if proto == Protocol::OpenAiResponses { 24 } else { 16 };
    match request_completion(
        protocol_raw,
        base_url,
        model,
        api_key,
        &msgs,
        max_tok,
        None,
        "",
        false,
        &|| Ok(30),
        &wire,
    ) {
        Ok((resp, _, meta, latency_ms)) => {
            if matches!(meta.finish, Finish::Failed | Finish::Filtered | Finish::Context) {
                return crate::agent::TestModelResult {
                    network:wire.network.take(),
                    ok: false, latency_ms, reply: String::new(),
                    error: meta.finish.error().unwrap_or("响应错误").into(),
                    detected_context: None, detected_output: None, fallback_context,
                };
            }
            let reply = resp.content;
            let detected_context =
                probe_context_with_protocol(base_url, model, api_key, protocol_raw);
            crate::agent::TestModelResult {
                ok: true,
                network:wire.network.take(),
                latency_ms,
                reply,
                error: String::new(),
                detected_context,
                detected_output: crate::token_budget::known_output(base_url, model, protocol_raw),
                fallback_context,
            }
        }
        Err(error) => crate::agent::TestModelResult {
            ok: false,
            network:wire.network.take(),
            latency_ms: 0,
            reply: String::new(),
            error,
            detected_context: None,
            detected_output: None,
            fallback_context,
        },
    }
}

pub fn probe_context_with_protocol(
    base_url: &str,
    model: &str,
    api_key: &str,
    protocol_raw: &str,
) -> Option<u64> {
    let proto = Protocol::parse(protocol_raw, base_url);
    match proto {
        Protocol::Gemini => {
            let url = format!("{}/models/{}", gemini_base(base_url), model.trim());
            let headers = auth_headers(proto, api_key);
            if let Ok((v, _)) = request_json("GET", &url, &headers, None, 5) {
                crate::token_budget::observe_models(base_url,proto,Some(model),&v);
                return v
                    .get("inputTokenLimit")
                    .and_then(|n| n.as_u64())
                    .filter(|n| (1_024..=10_000_000).contains(n));
            }
            None
        }
        Protocol::Anthropic => None,
        Protocol::OpenAiChat | Protocol::OpenAiResponses => {
            crate::agent::probe_model_context(base_url, model, api_key, proto)
        }
    }
}

/* ================= 5. 全协议流式工具调用（供 runner::ask_tools 使用） ================= */

#[derive(Default)]
struct AnthropicSseAcc {
    thinking: String,
    content: String,
    blocks: std::collections::BTreeMap<usize, (String, String, String)>, // idx -> (id, name, json_args)
    saw_any: bool,
}

impl AnthropicSseAcc {
    #[cfg(test)]
    fn feed(&mut self, payload: &str) -> (bool, bool) {
        self.feed_value(&serde_json::from_str(payload).unwrap())
    }

    fn feed_value(&mut self, v: &Value) -> (bool, bool) {
        self.saw_any = true;
        let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match typ {
            "content_block_start" => {
                let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                if let Some(cb) = v.get("content_block") {
                    if cb.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                        let id = cb.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let name = cb.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        self.blocks.insert(idx, (id, name, String::new()));
                    }
                }
                (false, false)
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                let Some(delta) = v.get("delta") else {
                    return (false, false);
                };
                match delta.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(|x| x.as_str()) {
                            if !t.is_empty() {
                                self.thinking.push_str(t);
                                return (true, false);
                            }
                        }
                    }
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(|x| x.as_str()) {
                            if !t.is_empty() {
                                self.content.push_str(t);
                                return (false, true);
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(p) = delta.get("partial_json").and_then(|x| x.as_str()) {
                            if let Some(slot) = self.blocks.get_mut(&idx) {
                                slot.2.push_str(p);
                            }
                        }
                    }
                    _ => {}
                }
                (false, false)
            }
            _ => (false, false),
        }
    }

    fn finish(self) -> (ChatResp, String) {
        let mut calls = Vec::new();
        let mut incomplete = None;
        for (i, (id, name, args_s)) in self.blocks.into_values().enumerate() {
            let name_clean = name.trim().to_lowercase();
            if name_clean.is_empty() {
                continue;
            }
            let args = if args_s.is_empty() { json!({}) } else {
                serde_json::from_str(&args_s).unwrap_or(Value::Null)
            };
            if args.is_null() { incomplete=Some(args_s); }
            calls.push(ToolCall {
                id: if id.is_empty() { format!("anth_{i}") } else { id },
                name: name_clean,
                args,
            });
        }
        let mut raw_calls = build_raw_calls(&calls);
        if calls.len()==1 {
            if let Some(raw)=incomplete {raw_calls[0]["function"]["arguments"]=Value::String(raw);}
        }
        (
            ChatResp {
                content: self.content.trim_start_matches('\n').to_string(),
                calls,
                raw_calls,
                reasoning: None,
            },
            self.thinking,
        )
    }
}

#[derive(Default)]
struct ResponsesSseAcc {
    thinking: String,
    content: String,
    calls_by_id: std::collections::BTreeMap<String, (String, String, String)>, // item_id -> (call_id, name, args)
    completed_resp: Option<Value>,
    saw_any: bool,
}

impl ResponsesSseAcc {
    #[cfg(test)]
    fn feed(&mut self, payload: &str) -> (bool, bool) {
        self.feed_value(&serde_json::from_str(payload).unwrap())
    }

    fn feed_value(&mut self, v: &Value) -> (bool, bool) {
        self.saw_any = true;
        let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match typ {
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                    if !d.is_empty() {
                        self.thinking.push_str(d);
                        return (true, false);
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                    if !d.is_empty() {
                        self.content.push_str(d);
                        return (false, true);
                    }
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                        let item_id = item.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("call_0")
                            .to_string();
                        let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let args = item.get("arguments").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        self.calls_by_id.insert(item_id, (call_id, name, args));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = v.get("item_id").and_then(|x| x.as_str()).unwrap_or("");
                if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                    if let Some(slot) = self.calls_by_id.get_mut(item_id) {
                        slot.2.push_str(d);
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(r) = v.get("response") {
                    self.completed_resp = Some(r.clone());
                }
            }
            _ => {}
        }
        (false, false)
    }

    fn finish(self) -> (ChatResp, String) {
        if let Some(full) = self.completed_resp {
            let (mut resp, think, _) = parse_non_stream_response(Protocol::OpenAiResponses, &full);
            if resp.content.is_empty() && !self.content.is_empty() {
                resp.content = self.content.trim_start_matches('\n').to_string();
            }
            let t = if !self.thinking.is_empty() {
                self.thinking
            } else {
                think
            };
            if resp.calls.len()==1 && resp.calls[0].args.is_null() {
                if let Some((_,_,raw))=self.calls_by_id.values().next() {
                    resp.raw_calls[0]["function"]["arguments"]=Value::String(raw.clone());
                }
            }
            return (resp, t);
        }
        let mut calls = Vec::new();
        let mut incomplete = None;
        for (call_id, name, args_s) in self.calls_by_id.into_values() {
            let n = name.trim().to_lowercase();
            if n.is_empty() {
                continue;
            }
            let args = serde_json::from_str(&args_s).unwrap_or(Value::Null);
            if args.is_null() { incomplete=Some(args_s); }
            calls.push(ToolCall { id: call_id, name: n, args });
        }
        let mut raw_calls = build_raw_calls(&calls);
        if calls.len()==1 {
            if let Some(raw)=incomplete {raw_calls[0]["function"]["arguments"]=Value::String(raw);}
        }
        (
            ChatResp {
                content: self.content.trim_start_matches('\n').to_string(),
                calls,
                raw_calls,
                reasoning: None,
            },
            self.thinking,
        )
    }
}

#[derive(Default)]
struct GeminiSseAcc {
    thinking: String,
    content: String,
    calls: Vec<ToolCall>,
    saw_any: bool,
}

impl GeminiSseAcc {
    #[cfg(test)]
    fn feed(&mut self, payload: &str) -> (bool, bool) {
        self.feed_value(&serde_json::from_str(payload).unwrap())
    }

    fn feed_value(&mut self, v: &Value) -> (bool, bool) {
        self.saw_any = true;
        let mut dt = false;
        let mut dc = false;
        if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
            for p in parts {
                let is_thought = p.get("thought").and_then(|x| x.as_bool()).unwrap_or(false);
                if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                    if !t.is_empty() {
                        if is_thought {
                            self.thinking.push_str(t);
                            dt = true;
                        } else {
                            self.content.push_str(t);
                            dc = true;
                        }
                    }
                }
                if let Some(fc) = p.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_lowercase();
                    let args = fc.get("args").cloned().unwrap_or(json!({}));
                    if !name.is_empty() {
                        let id = format!("gem_call_{}", self.calls.len());
                        self.calls.push(ToolCall { id, name, args });
                    }
                }
            }
        }
        (dt, dc)
    }

    fn finish(self) -> (ChatResp, String) {
        let raw_calls = build_raw_calls(&self.calls);
        (
            ChatResp {
                content: self.content.trim_start_matches('\n').to_string(),
                calls: self.calls,
                raw_calls,
                reasoning: None,
            },
            self.thinking,
        )
    }
}

/// 统一四协议流式 POST（含代理直连退避、实时取消、不支持推理参数时自动 400 重试）。
pub fn post_tools_stream<F>(
    protocol_raw: &str,
    base_url: &str,
    model: &str,
    api_key: &str,
    messages: &[Value],
    tools: Option<&Value>,
    max_tokens: u32,
    effort: &str,
    deadline: std::time::Instant,
    idle: std::time::Duration,
    wire: &Wire,
    cancel: &Arc<AtomicBool>,
    mut on_progress: F,
    mut on_tool: Option<impl FnOnce()>,
) -> Result<(ChatResp, String, u64, Generation), String>
where
    F: FnMut(&str, &str),
{
    let proto = Protocol::parse(protocol_raw, base_url);
    let headers = auth_headers(proto, api_key);
    let url = match proto {
        Protocol::OpenAiChat => openai_endpoint(base_url, "chat/completions"),
        Protocol::OpenAiResponses => openai_endpoint(base_url, "responses"),
        Protocol::Anthropic => anthropic_endpoint(base_url, "messages"),
        Protocol::Gemini => format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            gemini_base(base_url),
            model.trim()
        ),
    };

    let make_body = |eff_use: &str| -> Value {
        match proto {
            Protocol::OpenAiChat => {
                let mut b = json!({
                    "model": model,
                    "messages": messages,
                    "temperature": 0.1,
                    "max_tokens": max_tokens,
                    "stream": true,
                    "stream_options": { "include_usage": true },
                });
                if let Some(defs) = tools {
                    b["tools"] = defs.clone();
                    b["tool_choice"] = json!("auto");
                }
                apply_openai_chat_reasoning(&mut b, base_url, model, eff_use);
                b
            }
            Protocol::OpenAiResponses => build_responses_body(
                model,
                messages,
                tools,
                max_tokens,
                Some(0.1),
                eff_use,
                true,
            ),
            Protocol::Anthropic => build_anthropic_body(
                model,
                messages,
                tools,
                max_tokens,
                Some(0.1),
                eff_use,
                true,
            ),
            Protocol::Gemini => {
                build_gemini_body(messages, tools, max_tokens, Some(0.1), eff_use)
            }
        }
    };

    let mut run_stream =
        |body: &Value, on_prog: &mut F| -> Result<(ChatResp, String, u64, Generation), String> {
            let started = std::time::Instant::now();
            let mut on_p = |thinking: &str, text: &str| {
                if let Some(t) = wire.network.borrow_mut().as_mut() {
                    let elapsed = started.elapsed().as_millis() as u64;
                    if !thinking.is_empty() {
                        t.thinking_ms.get_or_insert(elapsed);
                    }
                    if !text.is_empty() {
                        t.text_ms.get_or_insert(elapsed);
                    }
                }
                on_prog(thinking, text)
            };
            let mut meta = Generation::default();
            let mut oa_acc = SseAccumulator::default();
            let mut an_acc = AnthropicSseAcc::default();
            let mut rs_acc = ResponsesSseAcc::default();
            let mut gm_acc = GeminiSseAcc::default();
            let mut raw_fallback = String::new();
            let mut saw_sse = false;
            let (_, ms) = transport::send(
                "POST",
                &url,
                &headers,
                Some(body),
                true,
                wire,
                &|| {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("已打断".into());
                    }
                    token_trace::seconds_left(deadline)
                },
                idle,
                |line| {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        return Ok(false);
                    }
                    if let Some(rest) = trimmed.strip_prefix("data:") {
                        saw_sse = true;
                        let payload = rest.trim();
                        if payload == "[DONE]" || payload.is_empty() {
                            return Ok(false);
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(payload) else {
                            meta.finish = Finish::Invalid;
                            return Ok(false);
                        };
                        if on_tool.is_some()
                            && (frame.pointer("/choices/0/delta/tool_calls/0").is_some()
                                || frame.pointer("/delta/type").and_then(Value::as_str)
                                    == Some("input_json_delta")
                                || frame["type"] == "response.function_call_arguments.delta"
                                || frame
                                    .pointer("/candidates/0/content/parts/0/functionCall")
                                    .is_some())
                        {
                            if let Some(start) = on_tool.take() {
                                start();
                            }
                        }
                        meta.observe(proto, &frame);
                        wire.partial.replace(meta.normalized(proto));
                        match proto {
                            Protocol::OpenAiChat => {
                                let (dt, dc) = oa_acc.feed_value(&frame);
                                if dt || dc {
                                    on_p(&oa_acc.display_thinking, &oa_acc.content);
                                }
                            }
                            Protocol::Anthropic => {
                                let (dt, dc) = an_acc.feed_value(&frame);
                                if dt || dc {
                                    on_p(&an_acc.thinking, &an_acc.content);
                                }
                            }
                            Protocol::OpenAiResponses => {
                                let (dt, dc) = rs_acc.feed_value(&frame);
                                if dt || dc {
                                    on_p(&rs_acc.thinking, &rs_acc.content);
                                }
                            }
                            Protocol::Gemini => {
                                let (dt, dc) = gm_acc.feed_value(&frame);
                                if dt || dc {
                                    on_p(&gm_acc.thinking, &gm_acc.content);
                                }
                            }
                        }
                    } else if [":", "event:", "id:", "retry:"]
                        .iter()
                        .any(|k| trimmed.starts_with(k))
                    {
                        saw_sse = true;
                        return Ok(false);
                    } else if !saw_sse {
                        raw_fallback.push_str(line);
                    }
                    Ok(true)
                },
            )?;
            if cancel.load(Ordering::Relaxed) {
                return Err("已打断".into());
            }
            if saw_sse {
                match proto {
                    Protocol::OpenAiChat => {
                        let display_t = oa_acc.display_thinking.clone();
                        let resp = oa_acc.finish();
                        on_p(&display_t, &resp.content);
                        return Ok((resp, display_t, ms, meta));
                    }
                    Protocol::Anthropic if an_acc.saw_any => {
                        let (resp, display_t) = an_acc.finish();
                        on_p(&display_t, &resp.content);
                        return Ok((resp, display_t, ms, meta));
                    }
                    Protocol::OpenAiResponses if rs_acc.saw_any => {
                        let (resp, display_t) = rs_acc.finish();
                        on_p(&display_t, &resp.content);
                        return Ok((resp, display_t, ms, meta));
                    }
                    Protocol::Gemini if gm_acc.saw_any => {
                        let (resp, display_t) = gm_acc.finish();
                        on_p(&display_t, &resp.content);
                        return Ok((resp, display_t, ms, meta));
                    }
                    _ => {}
                }
            }

            // 兼容忽略 stream:true、返回整包 JSON 的非标准端点
            let v: Value = serde_json::from_str(raw_fallback.trim())
                .map_err(|e| format!("响应不是有效 SSE 或 JSON: {e}"))?;
            let (resp, display_t, meta) = parse_non_stream_response(proto, &v);
            on_p(&display_t, &resp.content);
            Ok((resp, display_t, ms, meta))
        };

    // 某些兼容端点不接受 include_usage。只对明确的参数拒绝去掉对应字段，
    // 两种降级各至多一次，且绝不能在用户取消后发起新请求。
    let mut use_effort = effort;
    let mut include_usage = proto == Protocol::OpenAiChat;
    loop {
        if cancel.load(Ordering::Relaxed) { return Err("已打断".into()); }
        let mut body = make_body(use_effort);
        if !include_usage {
            if let Some(obj) = body.as_object_mut() { obj.remove("stream_options"); }
        }
        match run_stream(&body, &mut on_progress) {
            Err(e) if include_usage && rejects_usage_option(&e) => {wire.fallback("UsageParameter"); include_usage = false},
            Err(e) if !normalize_reasoning_effort(use_effort).is_empty()
                && is_reasoning_param_rejection(&e) => {wire.fallback("ReasoningParameter"); use_effort = ""},
            other => return other,
        }
    }
}

fn rejects_usage_option(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    (e.contains("http 400") || e.contains("http 422"))
        && (e.contains("stream_options") || e.contains("include_usage"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_reply_does_not_restart_and_format_errors_do_not_expand() {
        use crate::token_budget::{OutputPolicy, Usage};
        for first in [Finish::Stop, Finish::Empty, Finish::Invalid, Finish::Length] {
            let mut trace = Trace::default();
            let mut caps = Vec::new();
            let result = generate(
                OutputPolicy::AGENT,
                &mut trace,
                RequestBudget::new(256000, None),
                &[],
                std::time::Instant::now() + std::time::Duration::from_secs(5),
                &|| false,
                |cap, _, _| {
                    caps.push(cap);
                    let finish = if caps.len() == 1 { first } else { Finish::Stop };
                    let output = if finish == Finish::Stop {
                        5000
                    } else {
                        u64::from(cap)
                    };
                    Ok(Completion {
                        text: "ok".into(),
                        reasoning: String::new(),
                        finish,
                        usage: Usage {
                            input: Some(120),
                            output: Some(output),
                            ..Default::default()
                        },
                    })
                },
                |_| true,
            );
            assert!(result.is_ok());
            match first {
                Finish::Stop => {
                    assert_eq!(caps, [65536]);
                    assert_eq!((trace.input, trace.output), (120, 5000));
                }
                Finish::Length => assert_eq!(caps, [65536, 131072]),
                _ => assert_eq!(caps, [65536, 65536]),
            }
        }
    }

    #[test]
    fn model_limit_rejection_retries_once_then_reuses_cap() {
        use crate::token_budget::OutputPolicy;
        let limits =
            RequestBudget::new(128000, None).bind("local-reject", "model", "openai_chat", "摘要");
        let mut caps = Vec::new();
        for _ in 0..2 {
            let result = generate(
                OutputPolicy::SUMMARY,
                &mut Trace::default(),
                limits,
                &[],
                std::time::Instant::now() + std::time::Duration::from_secs(5),
                &|| false,
                |cap, _, _| {
                    caps.push(cap);
                    if cap > 3000 {
                        return Err("HTTP 400: max_tokens must be in [1, 3000]".into());
                    }
                    Ok(Completion {
                        text: "ok".into(),
                        reasoning: String::new(),
                        finish: Finish::Stop,
                        usage: Default::default(),
                    })
                },
                |_| true,
            );
            assert!(result.is_ok());
        }
        assert_eq!(caps, [4096, 3000, 3000]);
    }

    #[test]
    fn 视觉消息经各协议适配后保留图像和元素表() {
        let url = "data:image/png;base64,iVBORw0KGgo=";
        let messages = vec![json!({"role":"user","content":[
            {"type":"text","text":"元素表"},
            {"type":"image_url","image_url":{"url":url}}
        ]})];
        let responses = build_responses_body("test", &messages, None, 220, None, "", false);
        let anthropic = build_anthropic_body("test", &messages, None, 220, None, "", false);
        let gemini = build_gemini_body(&messages, None, 220, None, "");
        assert_eq!(responses["input"][0]["content"][1]["image_url"], url);
        assert_eq!(anthropic["messages"][0]["content"][1]["source"]["data"], "iVBORw0KGgo=");
        assert_eq!(gemini["contents"][0]["parts"][1]["inlineData"]["data"], "iVBORw0KGgo=");
        for body in [responses, anthropic, gemini] {
            assert!(body.to_string().contains("元素表"));
        }
    }

    #[test]
    fn 推理预算不抬高请求上限且给正文留空间() {
        let a = build_anthropic_body("test",&[],None,2048,None,"high",true);
        assert_eq!(a["max_tokens"],2048);
        assert_eq!(a["thinking"]["budget_tokens"],1024);
        let small = build_anthropic_body("test",&[],None,260,None,"high",false);
        assert!(small.get("thinking").is_none());
        let g = build_gemini_body(&[],None,2048,None,"high");
        assert_eq!(g["generationConfig"]["thinkingConfig"]["thinkingBudget"],1536);
        assert!(rejects_usage_option("HTTP 400: unsupported stream_options"));
        assert!(!rejects_usage_option("HTTP 401: invalid key"));
    }

    #[test]
    fn 流式残缺参数不会退化为可执行空对象() {
        let mut a = AnthropicSseAcc::default();
        a.feed(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"tap"}}"#);
        a.feed(r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"id\":"}}"#);
        let (resp,_) = a.finish();
        assert_eq!(Generation::default().classify(&resp,false), Finish::Invalid);
        let mut oa = SseAccumulator::default();
        oa.feed_sse_json(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"tap","arguments":"{\"id\":"}}]}}]}"#);
        assert_eq!(Generation::default().classify(&oa.finish(),false),Finish::Invalid);
    }

    #[test]
    fn 协议解析与推理等级归一化() {
        assert_eq!(Protocol::parse("anthropic", ""), Protocol::Anthropic);
        assert_eq!(Protocol::parse("openai_responses", ""), Protocol::OpenAiResponses);
        assert_eq!(Protocol::parse("gemini", ""), Protocol::Gemini);
        assert_eq!(Protocol::parse("", "https://api.anthropic.com/v1"), Protocol::Anthropic);
        assert_eq!(
            Protocol::parse("", "https://generativelanguage.googleapis.com/v1beta"),
            Protocol::Gemini
        );
        assert_eq!(
            Protocol::parse("", "https://generativelanguage.googleapis.com/v1beta/openai"),
            Protocol::OpenAiChat
        );
        assert_eq!(normalize_reasoning_effort("HIGH"), "high");
        assert_eq!(normalize_reasoning_effort("off"), "none");
        assert_eq!(normalize_reasoning_effort("auto"), "");
    }

    #[test]
    fn 四协议模型列表解析() {
        let oa = json!({"data":[{"id":"deepseek-chat","context_length":65536,"max_output_tokens":24576},{"id":"deepseek-reasoner"}]});
        let l1 = parse_models_list(Protocol::OpenAiChat, &oa);
        assert_eq!(l1.len(), 2);
        assert_eq!(l1[0].id, "deepseek-chat");
        assert_eq!(l1[0].context_length, Some(65536));
        assert_eq!(l1[0].output_limit, Some(24576));

        let anth = json!({"data":[{"id":"claude-sonnet-4-5","display_name":"Claude Sonnet 4.5"}]});
        let l2 = parse_models_list(Protocol::Anthropic, &anth);
        assert_eq!(l2.len(), 1);
        assert_eq!(l2[0].label, "Claude Sonnet 4.5");

        let gem = json!({"models":[
            {"name":"models/gemini-2.5-pro","displayName":"Gemini 2.5 Pro","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]},
            {"name":"models/text-embedding-004","supportedGenerationMethods":["embedContent"]}
        ]});
        let l3 = parse_models_list(Protocol::Gemini, &gem);
        assert_eq!(l3.len(), 1);
        assert_eq!(l3[0].id, "gemini-2.5-pro");
        assert_eq!(l3[0].context_length, Some(1048576));
    }

    #[test]
    fn anthropic_responses_gemini_sse与响应解析() {
        let mut an = AnthropicSseAcc::default();
        an.feed(r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"先看屏"}}"#);
        an.feed(r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"好的"}}"#);
        an.feed(r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu_1","name":"tap"}}"#);
        an.feed(r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"x\":10}"}}"#);
        let (r1, t1) = an.finish();
        assert_eq!(t1, "先看屏");
        assert_eq!(r1.content, "好的");
        assert_eq!(r1.calls.len(), 1);
        assert_eq!(r1.calls[0].name, "tap");
        assert_eq!(r1.calls[0].args["x"], 10);

        let mut rs = ResponsesSseAcc::default();
        rs.feed(r#"{"type":"response.reasoning_summary_text.delta","delta":"分析中"}"#);
        rs.feed(r#"{"type":"response.output_text.delta","delta":"完成"}"#);
        rs.feed(r#"{"type":"response.output_item.added","item":{"id":"fc_1","call_id":"call_9","type":"function_call","name":"wait","arguments":""}}"#);
        rs.feed(r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"ms\":500}"}"#);
        let (r2, t2) = rs.finish();
        assert_eq!(t2, "分析中");
        assert_eq!(r2.content, "完成");
        assert_eq!(r2.calls.len(), 1);
        assert_eq!(r2.calls[0].id, "call_9");

        let mut gm = GeminiSseAcc::default();
        gm.feed(r#"{"candidates":[{"content":{"parts":[{"text":"思考","thought":true},{"text":"你好"},{"functionCall":{"name":"back","args":{}}}]}}]}"#);
        let (r3, t3) = gm.finish();
        assert_eq!(t3, "思考");
        assert_eq!(r3.content, "你好");
        assert_eq!(r3.calls.len(), 1);
        assert_eq!(r3.calls[0].name, "back");
    }
}
