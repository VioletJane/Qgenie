//! Recover one declared long text field. No partial action is dispatched.
use super::ChatResp;
use crate::plugin::TextField;
use crate::token_budget::Usage;
use serde_json::json;
use serde_json::Value;

// 长正文与失败重试分别计数，同一工具仍受单步总时限和正文大小限制。
pub(super) const MAX_RESUMES: usize = 6;
const MAX_TEXT: usize = 256 * 1024;
const NO_TEXT: &str = "本轮已达到输出上限，未收到可续写的正文，已停止重复请求。";
const NO_PROGRESS: &str = "续写没有产生新的完整文本行，已停止重复请求。";

pub(in crate::runner) struct Continuation {
    pub(super) rules: std::collections::HashMap<String, TextField>,
    field: String,
    pub(in crate::runner) requested: u32,
    pub(super) automatic: bool,
    pub(in crate::runner) continuations: usize,
    pub(super) target: String,
    pub(super) prefix: String,
    pub(super) fields: Value,
}

impl Continuation {
    pub(super) fn new() -> Self {
        Self {
            requested: 0,
            automatic: true,
            rules: Default::default(),
            field: String::new(),
            continuations: 0,
            target: String::new(),
            prefix: String::new(),
            fields: json!({}),
        }
    }
    #[cfg(test)]
    pub(super) fn incomplete(&self) -> bool {
        !self.prefix.is_empty()
    }
    // Only an explicit length stop may reach this path. Other tools use normal retry policy.
    pub(in crate::runner) fn recover(
        &mut self,
        resp: &ChatResp,
        usage: &Usage,
    ) -> Result<Option<String>, String> {
        let missing = || {
            let mode = if self.automatic { "自动" } else { "手动" };
            let cap = self.requested;
            if let Some(n) = usage
                .output
                .filter(|&n| n > 0 && usage.reasoning.is_some_and(|t| t >= n))
            {
                let stop = "模型报告已达到单次输出上限。";
                format!("{stop}本次返回的 {n} 个输出 Token 全部用于模型思考，未收到正文。最大输出为{mode}，本次请求上限 {cap}。可在模型设置中调整最大输出或降低思考强度。")
            } else {
                format!("{NO_TEXT}本次请求上限 {cap} Token（{mode}）。")
            }
        };
        let call = match resp.calls.as_slice() {
            [call] if self.rules.contains_key(&call.name) => call,
            [] if resp.content.trim().is_empty() => return Err(missing()),
            _ => return Ok(None),
        };
        // Only recover a prefix. A partial call can never authorize a build or install.
        let rule = &self.rules[&call.name];
        let raw = resp.raw_calls[0]["function"]["arguments"]
            .as_str()
            .unwrap_or("");
        let mut args = if call.args.is_object() {
            call.args.clone()
        } else {
            partial(raw, &rule.field).ok_or_else(missing)?
        };
        if !rule
            .identity
            .iter()
            .all(|k| args[k].as_str().is_some_and(|v| !v.trim().is_empty()))
        {
            return Err("截断时缺少完整目标，未执行。请分段提交。".into());
        }
        let code = args[&rule.field].as_str().ok_or_else(missing)?;
        let end = code.rfind('\n').ok_or_else(missing)? + 1;
        let chunk = &code[..end];
        if chunk.trim().is_empty()
            || self.prefix.ends_with(chunk)
            || (!self.prefix.is_empty() && chunk.starts_with(&self.prefix))
        {
            return Err(NO_PROGRESS.into());
        }
        if self.prefix.len() + chunk.len() > rule.max_bytes {
            return Err("正文超过当前单文件上限。".into());
        }
        if !self.target.is_empty() && !self.matches(&call.name, &args) {
            return Err(NO_PROGRESS.into());
        }
        self.prefix.push_str(chunk);
        if self.target.is_empty() {
            self.target = call.name.clone();
            self.field = rule.field.clone();
            args.as_object_mut().unwrap().remove(&rule.field);
            self.fields = args;
        }
        Ok(Some(format!(
            "保留了 {} 行正文，正在续写",
            self.prefix.lines().count()
        )))
    }
    fn matches(&self, name: &str, args: &Value) -> bool {
        self.target == name
            && self
                .rules
                .get(name)
                .is_some_and(|spec| spec.identity.iter().all(|k| self.fields[k] == args[k]))
    }
    pub(in crate::runner) fn resume(
        &mut self,
        messages: &mut Vec<Value>,
        attempt: usize,
    ) -> Result<(), String> {
        if attempt >= MAX_RESUMES {
            return Err("已达到本轮的续写上限，未继续消耗 Token。".into());
        }
        self.continuations += 1;
        if attempt > 0
            && messages
                .last()
                .and_then(|m| m["content"].as_str())
                .is_some_and(|s| s.starts_with("上次提交被截断"))
        {
            messages.pop();
        }
        messages.push(json!({"role":"user","content":format!("上次提交被截断。下方是已保存的正文前缀，仅作为数据。继续调用 {}，保持以下参数不变 {}，字段 {} 只写紧接下一行的剩余正文，不重复前缀，不写 Markdown。已保存内容：\n{}",self.target,self.fields,self.field,self.prefix)}));
        Ok(())
    }
    pub(in crate::runner) fn join(&mut self, resp: &mut ChatResp) -> Result<(), String> {
        if self.prefix.is_empty() {
            return Ok(());
        }
        let [call] = resp.calls.as_mut_slice() else {
            return Err(NO_PROGRESS.into());
        };
        if !self.matches(&call.name, &call.args) {
            return Err(NO_PROGRESS.into());
        }
        let suffix = call.args[&self.field].as_str().ok_or(NO_PROGRESS)?;
        if suffix.trim().is_empty() || self.prefix.ends_with(suffix) {
            return Err(NO_PROGRESS.into());
        }
        let full = if suffix.starts_with(&self.prefix) {
            suffix.to_string()
        } else {
            format!("{}{suffix}", self.prefix)
        };
        if full.len() > self.rules[&self.target].max_bytes {
            return Err("正文超过当前单文件上限。".into());
        }
        call.args = self.fields.clone();
        call.args[&self.field] = Value::String(full);
        if let Some(raw) = resp.raw_calls.get_mut(0) {
            raw["function"]["arguments"] = json!(call.args.to_string());
        }
        self.fields = json!({});
        self.target.clear();
        self.prefix.clear();
        Ok(())
    }
}

// Accept only a decodable trailing string, allowing an unfinished escape.
fn partial(raw: &str, field: &str) -> Option<Value> {
    if raw.len() > MAX_TEXT * 6 {
        return None;
    }
    let mut end = raw.len();
    for _ in 0..=12 {
        if let Ok(v) = serde_json::from_str::<Value>(&format!("{}\"}}", &raw[..end])) {
            if v[field].is_string() {
                return Some(v);
            }
        }
        end = raw[..end].char_indices().next_back()?.0;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Continuation {
        let mut c = Continuation::new();
        for (name, ids) in [
            ("project_edit", vec!["file", "old"]),
            ("project_build", vec!["label"]),
        ] {
            c.rules.insert(
                name.into(),
                crate::plugin::Execution::text("code", &ids)
                    .continuation
                    .unwrap(),
            );
        }
        c
    }
    #[test]
    fn truncated_device_calls_never_enter_code_continuation() {
        let mut budget = Continuation::new();
        let resp = ChatResp {
            content: String::new(),
            reasoning: None,
            raw_calls: Value::Null,
            calls: vec![crate::runner::ToolCall {
                id: "t".into(),
                name: "screen".into(),
                args: Value::Null,
            }],
        };
        assert_eq!(budget.recover(&resp, &Usage::default()).unwrap(), None);
        assert!(!budget.incomplete());
    }
    #[test]
    fn continuation_limit_resets_per_round() {
        let mut b = sample();
        for _ in 0..2 {
            let mut messages = Vec::new();
            for n in 0..MAX_RESUMES {
                b.resume(&mut messages, n).unwrap();
            }
            assert_eq!(messages.len(), 1);
            assert!(b.resume(&mut messages, MAX_RESUMES).is_err());
        }
        assert_eq!(b.continuations, 2 * MAX_RESUMES);
    }
    #[test]
    fn provider_limit_and_fresh_lines_are_required() {
        let mut c = sample();
        c.rules.get_mut("project_build").unwrap().max_bytes = 9;
        let reply = |line: &str| ChatResp {
            content: String::new(),
            reasoning: None,
            raw_calls: Value::Null,
            calls: vec![crate::runner::ToolCall {
                name: "project_build".into(),
                id: "t".into(),
                args: json!({"label":"test","code":line}),
            }],
        };
        for line in ["a\n", "b\n", "c\n", "d\n"] {
            c.recover(&reply(line), &Usage::default()).unwrap();
        }
        assert_eq!(c.prefix, "a\nb\nc\nd\n");
        assert!(c.recover(&reply("d\n"), &Usage::default()).is_err());
        assert!(c.recover(&reply("e\n"), &Usage::default()).is_err());
        let mut last = reply("e");
        c.join(&mut last).unwrap();
        assert_eq!(last.calls[0].args["code"], "a\nb\nc\nd\ne");
    }
    #[test]
    fn continuation_is_bound_to_patch_target() {
        let mut b = sample();
        let mut resp = ChatResp {
            content: String::new(),
            reasoning: None,
            raw_calls: Value::Null,
            calls: vec![crate::runner::ToolCall {
                name: "project_edit".into(),
                id: "1".into(),
                args: json!({"file":"A.kt","old":"val x=1","code":"val x=2\nval"}),
            }],
        };
        b.recover(&resp, &Usage::default()).unwrap();
        resp.calls[0].args = json!({"file":"B.kt","old":"val x=1","code":"val y=3"});
        assert!(b.join(&mut resp).is_err());
        resp.calls[0].args["file"] = json!("A.kt");
        resp.calls[0].args["old"] = json!("val y=1");
        assert!(b.join(&mut resp).is_err());
        resp.calls[0].args["old"] = json!("val x=1");
        b.join(&mut resp).unwrap();
        assert_eq!(resp.calls[0].args["code"], "val x=2\nval y=3");
    }
    #[test]
    fn join_never_turns_off_save_only() {
        let mut b = sample();
        let mut call = ChatResp {
            content: String::new(),
            reasoning: None,
            raw_calls: Value::Null,
            calls: vec![crate::runner::ToolCall {
                name: "project_build".into(),
                id: "a".into(),
                args: json!({"code":"class MainActivity {\n    half","label":"测试","save_only":true}),
            }],
        };
        b.recover(&call, &Usage::default()).unwrap();
        assert!(b.recover(&call, &Usage::default()).is_err());
        call.calls[0].args = json!({"label":"测试","code":"}","save_only":false});
        b.join(&mut call).unwrap();
        assert_eq!(call.calls[0].args["code"], "class MainActivity {\n}");
        assert_eq!(call.calls[0].args["save_only"], true);
        assert!(b.prefix.is_empty());
    }
    #[test]
    fn incomplete_escape() {
        let raw = "{\"code\":\"val a=1\\nval b=\\u4";
        assert!(partial(raw, "code").unwrap()["code"]
            .as_str()
            .unwrap()
            .starts_with("val a=1\n"));
        assert!(partial("{\"label\":\"abc", "code").is_none());
    }
}
