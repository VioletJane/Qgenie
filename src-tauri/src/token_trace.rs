//! 一轮请求的脱敏统计。仅保存固定标签和数值，不持有请求体、错误原文或响应正文。
use crate::token_budget::{Finish, RequestBudget, Usage};
use serde_json::Value;
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Attempt {
    kind: String,
    attempt: usize,
    retry: bool,
    cap: u32,
    estimated_input: usize,
    pub usage: Usage,
    ms: u64,
    finish: String,
    parsed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub network: Option<Timing>,
}

impl Attempt {
    pub fn detail_kind(&self) -> &'static str {
        match self.finish.as_str() {
            "Proxy" => "网络回退",
            "ReasoningParameter" | "UsageParameter" => "参数兼容",
            _ => "Token 请求",
        }
    }

    pub fn display(&self) -> String {
        let n = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_else(|| "—".into());
        let u = &self.usage;
        let note = match self.finish.as_str() {
            "Proxy" => Some("代理连接失败，改用直连"),
            "ReasoningParameter" => Some("端点不支持推理参数，移除后再请求"),
            "UsageParameter" => Some("端点不支持用量参数，移除后再请求"),
            _ => None,
        };
        if let Some(note) = note {
            let usage = if u.input.is_some() || u.output.is_some() {
                format!("入 {} / 出 {}", n(u.input), n(u.output))
            } else {
                "未报告用量".into()
            };
            return format!("{} · {note} · {} ms · {usage}", self.kind, self.ms);
        }
        let mut text=format!("{}{} · 估入 {} · 入 {} / 出 {}（上限 {}）· 思考 {} · 缓存读 {} / 写 {} · {} ms · {} · 解析{}",
            self.kind, if self.retry {" 重试"} else {""}, self.estimated_input,
            n(u.input),n(u.output),self.cap,n(u.reasoning),n(u.cached),n(u.cache_write),
            self.ms,self.finish,match self.parsed {Some(true)=>"成功",Some(false)=>"失败",None=>"未完成"});
        if let Some(note) = &self.diagnostic {
            text.push_str(" · ");
            text.push_str(note);
        }
        text
    }
}

/// 每轮保存截至当前的任务合计，历史回放只需取最后一个快照。
#[derive(Default, serde::Serialize)]
pub(crate) struct TaskUsage {
    input: u64,
    output: u64,
    cached: u64,
    reasoning: u64,
    requests: usize,
    retries: usize,
    missing: usize,
    proxy: usize,
    proxy_ms: u64,
    model_ms: u64,
    last_input: Option<u64>,
    tokens_per_second: Option<f64>,
    cached_known: bool,
    cache_input: u64,
    reasoning_known: bool,
}

impl TaskUsage {
    pub fn add(&mut self, trace: &Trace, elapsed_ms: u64) {
        self.model_ms += elapsed_ms;
        self.input += trace.input;
        self.output += trace.output;
        for row in &trace.rows {
            let u = &row.usage;
            if row.kind == "主对话" && row.parsed == Some(true) {
                self.last_input = u.input;
                self.tokens_per_second = u.output.filter(|_| row.ms > 0)
                    .map(|n| n as f64 * 1000.0 / row.ms as f64);
            }
            if let (Some(cached),Some(input))=(u.cached,u.input) {
                self.cache_input+=input;
                self.cached+=cached.min(input);
            }
            self.reasoning += u.reasoning.unwrap_or_default();
            self.cached_known |= u.cached.is_some();
            self.reasoning_known |= u.reasoning.is_some();
            match row.detail_kind() {
                "网络回退" => {
                    self.proxy += 1;
                    self.proxy_ms += row.ms;
                }
                "Token 请求" => {
                    self.requests += 1;
                    self.retries += usize::from(row.retry);
                    self.missing += usize::from(u.input.is_none() || u.output.is_none());
                }
                _ => {}
            }
        }
    }
}

/// Each task contributes only its last cumulative snapshot, including the live task.
pub(crate) fn session_usage<'a>(tasks: impl Iterator<Item = &'a [crate::runner::Step]>) -> Value {
    let (mut input, mut output, mut missing) = (0u64, 0u64, false);
    let mut last = &Value::Null;
    let (mut cached,mut measured)=(0u64,0u64);
    for steps in tasks {
        let Some(stats) = steps.iter().rev().find_map(|s| s.detail.get("Token 统计")) else {
            continue;
        };
        if stats["cached_known"]==true {
            cached+=stats["cached"].as_u64().unwrap_or_default();
            measured+=stats["cache_input"].as_u64().or_else(||stats["input"].as_u64()).unwrap_or_default();
        }
        input += stats["input"].as_u64().unwrap_or_default();
        output += stats["output"].as_u64().unwrap_or_default();
        missing |= stats["missing"].as_u64().unwrap_or_default() > 0;
        if stats["requests"].as_u64().unwrap_or_default() > 0 {
            last = stats;
        }
    }
    serde_json::json!({
        "input":input, "output":output, "partial":missing,
        "speed":last["tokens_per_second"], "context":last["last_input"], "window":last["window"],
        "compact_at":last["compact_at"],"cache_rate":(measured>0).then(||cached as f64/measured as f64)
    })
}

#[derive(Default)]
pub(crate) struct Trace {
    pub rows: Vec<Attempt>,
    retry_next: bool,
    pub input: u64,
    pub output: u64,
}

// 同一次生成下的参数兼容降级与代理回退也各记一行。
#[derive(Clone,Default,Debug,serde::Serialize,serde::Deserialize)]
pub(crate) struct Timing {
    pub bytes: usize,
    pub protocol: String,
    pub reused: Option<bool>,
    pub headers_ms: Option<u64>,
    pub first_ms: Option<u64>,
    pub thinking_ms: Option<u64>,
    pub text_ms: Option<u64>,
}

pub(crate) struct Wire {
    pub network: RefCell<Option<Timing>>,
    started: RefCell<Instant>,
    prior: RefCell<Vec<(String, u64, Usage)>>,
    pub partial: RefCell<Usage>,
}
impl Wire {
    pub fn new() -> Self {
        Self {
            network: RefCell::default(),
            started: RefCell::new(Instant::now()),
            prior: RefCell::default(),
            partial: RefCell::default(),
        }
    }
    pub fn fallback(&self, label: &str) {
        self.network.take();
        let ms = self.started.replace(Instant::now()).elapsed().as_millis() as u64;
        self.prior
            .borrow_mut()
            .push((label.into(), ms, self.partial.take()));
    }
}

impl Trace {
    pub fn mark_retry(&mut self) {
        self.retry_next = true;
    }
    pub fn record(
        &mut self,
        wire: Wire,
        limits: RequestBudget,
        msgs: &[Value],
        cap: u32,
        attempt: usize,
        result: Result<(Finish, &Usage), &str>,
    ) {
        let estimate = limits.estimate(msgs);
        let ms = wire.started.into_inner().elapsed().as_millis() as u64;
        let retry = std::mem::take(&mut self.retry_next) || attempt > 0;
        let mut push = |finish: String, ms, usage: Usage, parsed| {
            self.input = self.input.saturating_add(usage.input.unwrap_or_default());
            self.output = self.output.saturating_add(usage.output.unwrap_or_default());
            self.rows.push(Attempt {
                kind: limits.kind.into(),
                attempt: attempt + 1,
                retry,
                cap,
                estimated_input: estimate,
                usage,
                ms,
                finish,
                parsed,
                diagnostic: None,
                network: None,
            });
        };
        let prior = wire.prior.into_inner();
        for (label, elapsed, usage) in prior {
            push(label, elapsed, usage, None);
        }
        match result {
            Ok((finish, usage)) => {
                let parsed = match finish {
                    Finish::Stop | Finish::Tools => Some(true),
                    Finish::Invalid | Finish::Empty => Some(false),
                    _ => None,
                };
                push(format!("{finish:?}"), ms, usage.clone(), parsed);
                limits.learn(msgs, usage.input);
            }
            Err(e) => {
                let label = category(e);
                let status = e
                    .split_once("HTTP ")
                    .and_then(|(_, tail)| tail.get(..3))
                    .filter(|code| code.bytes().all(|b| b.is_ascii_digit()))
                    .map(|code| format!("HTTP {code}"))
                    .unwrap_or_else(|| label.into());
                push(
                    if label == "Invalid" {
                        "Invalid · 响应不是有效 SSE 或 JSON".into()
                    } else {
                        status
                    },
                    ms,
                    wire.partial.into_inner(),
                    if label == "Invalid" {
                        Some(false)
                    } else {
                        None
                    },
                );
            }
        }
        if let Some(last)=self.rows.last_mut(){last.network=wire.network.into_inner();}
    }
}

pub fn category(e: &str) -> &'static str {
    if e.contains("取消") || e.contains("打断") || e.contains("暂停") {
        return "Cancelled";
    }
    if e.contains("时限") || e.contains("超时") || e.contains("curl: (28)") {
        return "Timeout";
    }
    if e.contains("额度") || e.contains("上下文不足") {
        return "Budget";
    }
    if e.contains("HTTP 429") {
        return "HTTP 429";
    }
    if e.contains("HTTP 408")
        || e.contains("HTTP 500")
        || e.contains("HTTP 502")
        || e.contains("HTTP 503")
        || e.contains("HTTP 504")
    {
        return "Transient HTTP";
    }
    if e.contains("HTTP ") {
        return "HTTP error";
    }
    if e.contains("响应不是有效") {
        return "Invalid";
    }
    if e.contains("连接失败")
        || e.contains("传输中断")
        || e.contains("读取模型响应失败")
        || ["(5)", "(6)", "(7)", "(18)", "(52)", "(55)", "(56)"]
            .iter()
            .any(|code| e.contains(&format!("curl: {code}")))
    {
        return "Network";
    }
    "Failed"
}

pub fn seconds_left(end: Instant) -> Result<u64, String> {
    let secs = end.saturating_duration_since(Instant::now()).as_secs();
    if secs == 0 {
        Err("模型请求已到时限".into())
    } else {
        Ok(secs)
    }
}

pub fn backoff(
    e: &str,
    attempt: usize,
    end: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    if attempt + 1 >= crate::token_budget::OutputPolicy::ATTEMPTS {
        return Ok(false);
    }
    let base = match category(e) {
        "Invalid" => 0,
        "HTTP 429" => 1000,
        "Transient HTTP" | "Network" | "Timeout" => 400,
        _ => return Ok(false),
    };
    let retry_after = e
        .split_once("Retry-After=")
        .and_then(|(_, n)| n.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0);
    let delay = Duration::from_millis((base << attempt).max(retry_after.saturating_mul(1000)));
    if end.saturating_duration_since(Instant::now()) < delay.saturating_add(Duration::from_secs(1))
    {
        return Ok(false);
    }
    let until = Instant::now() + delay;
    loop {
        if cancelled() {
            return Err("已打断".into());
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(true);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_usage_and_redaction() {
        let mut trace = Trace::default();
        let wire = Wire::new();
        wire.fallback("Proxy");
        trace.record(
            wire,
            RequestBudget::new(10000, None),
            &[serde_json::json!({"content":"SECRET"})],
            1024,
            0,
            Err("HTTP 429: SECRET"),
        );
        let encoded = serde_json::to_string(&trace.rows).unwrap();
        assert!(!encoded.contains("SECRET"));
        assert_eq!(trace.rows.len(), 2);
        assert_eq!(trace.rows[0].detail_kind(), "网络回退");
        assert!(!trace.rows[0].display().contains("估入"));
        assert!(trace.rows[0].display().contains("未报告用量"));
        assert_eq!(trace.rows[1].detail_kind(), "Token 请求");
        assert!(!trace.rows[1].retry);
        assert!(trace.rows[1].display().contains("入 — / 出 —"));
    }
    #[test]
    fn 网络回退不算重新生成且保留实际用量() {
        let mut trace = Trace::default();
        let wire = Wire::new();
        wire.partial.borrow_mut().input = Some(4);
        wire.fallback("Proxy");
        wire.fallback("UsageParameter");
        let usage = Usage {
            input: Some(9),
            output: Some(2),
            ..Default::default()
        };
        let budget = RequestBudget::new(10000, None);
        trace.record(wire, budget, &[], 1024, 0, Ok((Finish::Tools, &usage)));
        assert_eq!((trace.input, trace.output), (13, 2));
        assert!(trace.rows[0].display().contains("入 4"));
        assert_eq!(trace.rows[1].detail_kind(), "参数兼容");
        assert!(!trace.rows[2].display().contains("重试"));
        trace.record(
            Wire::new(),
            budget,
            &[],
            1024,
            1,
            Ok((Finish::Stop, &usage)),
        );
        assert!(trace.rows[3].display().contains("重试"));
    }

    #[test]
    fn 会话取每项任务最后快照和最近主请求() {
        use crate::runner::{Step, StepKind};
        let step = |n| {
            let mut s = Step::new(0, StepKind::Perceive, "test");
            s.detail.insert("Token 统计".into(),serde_json::json!({
                "input":n,"output":3,"requests":2,"last_input":n,"window":100,"tokens_per_second":5.0,
                "cached_known":true,"cache_input":10,"cached":5,"compact_at":80
            }));
            s
        };
        let saved = [step(10),step(30)];
        let live = [step(50)];
        let u = session_usage([saved.as_slice(),live.as_slice()].into_iter());
        assert_eq!(u["input"],80);
        assert_eq!(u["output"],6);
        assert_eq!(u["context"],50);
        assert_eq!(u["speed"],5.0);
        assert_eq!(u["compact_at"],80);
        assert_eq!(u["cache_rate"],0.5);
        assert_eq!(session_usage(std::iter::empty())["input"],0);
    }

    #[test]
    fn 任务只累计上报用量并拆分网络与重试() {
        let mut totals = TaskUsage::default();
        let mut trace = Trace::default();
        let wire = Wire::new();
        wire.fallback("Proxy");
        wire.fallback("UsageParameter");
        let usage = Usage {
            input: Some(100),
            cached: Some(90),
            output: Some(20),
            reasoning: Some(15),
            ..Default::default()
        };
        let budget = RequestBudget::new(10000, None);
        trace.record(wire, budget, &[], 1024, 0, Ok((Finish::Tools, &usage)));
        totals.add(&trace, 500);
        let mut next = Trace::default();
        next.record(Wire::new(), budget, &[], 1024, 0, Err("HTTP 503"));
        next.record(
            Wire::new(),
            budget,
            &[],
            1024,
            1,
            Ok((Finish::Stop, &usage)),
        );
        totals.add(&next, 1200);
        assert_eq!(
            (totals.input, totals.output, totals.cached, totals.reasoning),
            (200, 40, 180, 30)
        );
        assert_eq!(
            (
                totals.proxy,
                totals.requests,
                totals.retries,
                totals.missing,
                totals.model_ms
            ),
            (1, 3, 1, 1, 1700)
        );
    }

    #[test]
    fn deadline_and_interrupt() {
        let end = Instant::now() + Duration::from_secs(6);
        for msg in [
            "HTTP 401",
            "HTTP 400",
            "HTTP 429 Retry-After=30",
            "HTTP 403",
        ] {
            assert!(!backoff(msg, 0, end, &|| false).unwrap());
        }
        assert!(backoff("HTTP 503", 0, end, &|| true).is_err());
        assert!(!backoff("HTTP 429", 2, end, &|| false).unwrap());
    }
}
