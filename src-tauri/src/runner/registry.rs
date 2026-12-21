//! One request snapshot for discovery and dispatch. Never look up a new owner by name after a model call.
use super::*;
use crate::plugin::{Execution, OutputKind, PluginTool};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) enum Owner {
    Core,
    Native(&'static str),
    Plugin(PluginTool),
    Mcp(crate::mcp::McpTool),
}
struct Entry {
    owner: Owner,
    policy: Execution,
}
pub(super) struct Registry {
    pub specs: Value,
    entries: HashMap<String, Entry>,
    mounts: HashMap<String, Owner>,
    project_only: bool,
    generation: u64,
}

fn file_tool(name: &str) -> bool {
    matches!(name,"read"|"write_file"|"edit_file"|"list_files"|"search_files"|"copy_file"|"remove_file")
}
impl Registry {
    pub fn new(debug: bool) -> Self {
        let specs = super::core_specs(debug);
        let entries = task::names(&specs)
            .into_iter()
            .map(|name| {
                let output = match name {
                    "logs" | "crash" | "run" | "device_shell" => OutputKind::Log,
                    _ => OutputKind::Standard,
                };
                (
                    name.to_string(),
                    Entry {
                        owner: Owner::Core,
                        policy: Execution {
                            output,
                            ..Default::default()
                        },
                    },
                )
            })
            .collect();
        let mut reg = Self {
            entries,
            mounts: HashMap::new(),
            project_only: false,
            specs,
            generation: crate::plugin::tool_generation(),
        };
        if PLUGIN_TOOLS_LIVE {
            for t in crate::plugin::plugin_tools() {
                let spec = json!({"type":"function","function":{"name":t.name,"description":format!("{}（来自插件「{}」）",t.description,t.plugin_name),"parameters":t.parameters}});
                reg.add(spec, t.execution.clone(), Owner::Plugin(t));
            }
        }
        for mt in crate::mcp::active_tools() {
            let desc = if mt.description.is_empty() {
                format!("调用 MCP「{}」的工具 {}", mt.server_name, mt.orig_name)
            } else {
                format!("{}（来自 MCP「{}」）", mt.description, mt.server_name)
            };
            reg.add(json!({"type":"function","function":{"name":mt.exposed_name,"description":desc,"parameters":mt.input_schema}}),Execution::default(),Owner::Mcp(mt));
        }
        reg
    }
    pub fn add(&mut self, spec: Value, policy: Execution, owner: Owner) {
        let Some(name) = spec["function"]["name"].as_str() else {
            return;
        };
        if self.entries.contains_key(name) {
            return;
        }
        self.entries
            .insert(name.to_owned(), Entry { owner, policy });
        self.specs.as_array_mut().unwrap().push(spec);
    }
    pub fn mount(&mut self, name: &str, id: &'static str) {
        let key = format!("@{name}");
        assert!(self.mounts.insert(key, Owner::Native(id)).is_none());
        if self.mounts.len() != 1 { return; }
        for (name,desc) in [("copy_file","从普通工作区复制文件到扩展挂载路径，默认不覆盖"),("remove_file","从扩展挂载中移除指定文件")] {
            let mut params = json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false});
            if name == "copy_file" {
                params["properties"]["source"] = json!({"type":"string"});
                params["properties"]["sha256"] = json!({"type":"string"});
                params["properties"]["replace"] = json!({"type":"boolean"});
                params["required"] = json!(["path","source"]);
            }
            self.add(json!({"type":"function","function":{"name":name,"description":desc,"parameters":params}}), Execution::default(), Owner::Core);
        }
        for (name, policy) in [("write_file",Execution::text("content",&["path"])),("edit_file",Execution::text("new",&["path","old"]))] {
            if let Some(entry) = self.entries.get_mut(name) { entry.policy = policy; }
        }
    }

    pub fn mounted_file(&self, name:&str) -> bool {
        !self.mounts.is_empty() && file_tool(name)
    }
    pub fn expose_files(&mut self, list: &mut Vec<Value>, project_only: bool) {
        self.project_only = project_only;
        if self.mounts.is_empty() {return;}
        let mut roots = self.mounts.keys().cloned().collect::<Vec<_>>();
        roots.sort();
        for spec in self.specs.as_array().unwrap() {
            let name = spec["function"]["name"].as_str().unwrap_or_default();
            if !file_tool(name) {continue;}
            list.retain(|s| s["function"]["name"] != name);
            let mut spec = spec.clone();
            let params = &mut spec["function"]["parameters"];
            params["properties"]["path"]["description"] = if project_only && name != "read" {
                json!(format!("仅限扩展路径 {}/…", roots.join(", ")))
            } else {
                json!(format!("普通工作区相对路径，或扩展路径 {}/…",roots.join(", ")))
            };
            if matches!(name,"read"|"edit_file") {
                params["properties"]["symbol"] = json!({"type":"string","description":"仅挂载工程内的符号"});
            }
            if name == "read" {
                params["properties"]["lines"]["maximum"] = json!(500);
                params["properties"]["lines"]["description"] = json!("普通工作区默认 200 行、上限 400，工程默认 160 行、上限 500");
            }
            if name == "edit_file" {
                params["properties"]["from"] = json!({"type":"integer","minimum":1});
                let item = params.clone();
                params["properties"]["edits"] = json!({"type":"array","minItems":1,"maxItems":12,"description":"同一挂载每批 1–12 项，超出请拆批。单批原子修改，不能混用单项参数","items":item});
                params["required"] = json!([]);
            }
            if name == "search_files" {
                params["properties"]["context"] = json!({"type":"integer","minimum":0,"maximum":4});
            }
            list.push(spec);
        }
    }
    fn route(&self, name: &str, args: &Value) -> Result<Option<&Owner>,String> {
        let root = |path: &str| -> Result<Option<&Owner>,String> {
            if !path.starts_with('@') {return Ok(None);}
            if path.contains(['\\',':','\0']) || path.trim_end_matches('/').split('/').any(|s| matches!(s,""|"."|"..")) {
                return Err("扩展路径无效".into());
            }
            self.mounts.get(path.split('/').next().unwrap()).map(Some).ok_or_else(||"扩展未加载或已停用".into())
        };
        if let Some(edits) = args.get("edits") {
            let items = edits.as_array().filter(|a| !a.is_empty() && args.as_object().is_some_and(|o|o.len()==1)).ok_or("请仅提供非空 edits")?;
            let mut owner: Option<&Owner> = None;
            for item in items {
                let next = root(item["path"].as_str().unwrap_or_default())?.ok_or("批量修改仅支持一个挂载")?;
                if owner.is_some_and(|o| !std::ptr::eq(o,next)) {return Err("禁止跨工程修改".into());}
                owner = Some(next);
            }
            return Ok(owner);
        }
        if name=="edit_file" && ["path","old","new"].iter().any(|k| !args[*k].is_string()) {return Err("缺少 path、old 或 new".into());}
        let owner = root(args["path"].as_str().unwrap_or_default())?;
        if name=="copy_file" && args["source"].as_str().is_some_and(|s|s.starts_with('@')) {return Err("来源必须是普通工作区文件".into());}
        if owner.is_none() && (!args["context"].is_null() || matches!(name,"copy_file"|"remove_file") || !args["symbol"].is_null() || (name=="edit_file" && !args["from"].is_null())) {
            return Err("此操作需要明确的扩展挂载路径".into());
        }
        Ok(owner)
    }
    pub fn group(&self, name: &str) -> Option<&str> {
        match &self.entries.get(name)?.owner {
            Owner::Plugin(p) => Some(&p.plugin),
            Owner::Native(id) => Some(id),
            _ => None,
        }
    }
    pub fn configure(&self, c: &mut continuation::Continuation, tools: &Value) {
        c.rules.clear();
        for name in task::names(tools) {
            if let Some(rule) = self
                .entries
                .get(name)
                .and_then(|e| e.policy.continuation.as_ref())
            {
                c.rules.insert(name.to_string(), rule.clone());
            }
        }
    }
    pub fn output(&self, name: &str) -> OutputKind {
        self.entries
            .get(name)
            .map(|e| e.policy.output)
            .unwrap_or_default()
    }
    pub fn resolve(&self, call: &ToolCall, tools: &Value) -> Result<&Owner, String> {
        self.resolve_with(call, tools, || "工具不可用，请核对本轮工具清单".into())
    }
    pub fn resolve_with(&self, call: &ToolCall, tools: &Value, missing: impl FnOnce() -> String) -> Result<&Owner, String> {
        let Some(spec) = tools.as_array().and_then(|l| {
            l.iter()
                .find(|d| d["function"]["name"] == call.name)
                .or_else(|| {
                    if call.name == "done" && !l.is_empty() {
                        self.specs
                            .as_array()?
                            .iter()
                            .find(|s| s["function"]["name"] == "done")
                    } else {
                        None
                    }
                })
        }) else {
            return Err(missing());
        };
        let entry = self.entries.get(&call.name).ok_or("未注册的工具")?;
        match &entry.owner {
            Owner::Plugin(p)
                if self.generation != crate::plugin::tool_generation()
                    && !crate::plugin::plugin_tools().contains(p) =>
            {
                return Err("插件已变更，本轮未执行，请重新加载工具。".into())
            }
            Owner::Mcp(mt) if !Self::current(mt) => return Err("MCP 工具已变更，未执行".into()),
            _ => {}
        }
        validate(&call.args, &spec["function"]["parameters"])?;
        if matches!(entry.owner, Owner::Core) {
            if file_tool(&call.name) {
                if let Some(owner) = self.route(&call.name,&call.args)? { return Ok(owner); }
                if self.project_only && call.name != "read" {
                    return Err(format!("请指定工程路径，例如 {}。workspace:// 引用供成果工具直接使用，不是工程目录。",
                        self.mounts.keys().min().map(String::as_str).unwrap_or("@…")));
                }
            }
            validate_core(&call.name, &call.args)?;
        }
        Ok(&entry.owner)
    }
    fn current(mt: &crate::mcp::McpTool) -> bool {
        crate::mcp::find_tool(&mt.exposed_name).is_some_and(|v| {
            v.server_id == mt.server_id
                && v.orig_name == mt.orig_name
                && v.input_schema == mt.input_schema
                && v.require_approval == mt.require_approval
        })
    }
}

fn validate_core(name: &str, a: &Value) -> Result<(), String> {
    let present = |k: &str| a[k].as_str().is_some_and(|s| !s.trim().is_empty());
    match name {
        "screen"=>marks::Board::validate(a)?,
        "logs" | "crash" if a.get("since").is_some() && a.get("seconds").is_some() => {
            return Err("since 与 seconds 二选一".into())
        }
        "emu_ctl" | "device_shell" => {
            let emu = name == "emu_ctl";
            let cmd = if emu {
                environment::command(a)?
            } else {
                a["cmd"].as_str().unwrap_or("").to_owned()
            };
            if cmd.trim().is_empty() {
                return Err("命令不能为空".into());
            }
            if a["temporary"] == true
                && (a["as_root"] == true || !environment::valid_temporary(&cmd, emu))
            {
                return Err("此命令无法安全恢复，未执行临时修改".into());
            }
        }
        "gesture" => gesture::validate(a)?,
        "open" if present("app") == present("page") => {
            return Err("open 请只提供 app 或 page 之一".into())
        }
        "check" if a["what"] == "installed" && !present("pkg") => {
            return Err("查询安装状态需要 pkg".into())
        }
        "wait_for" => {
            if a.get("condition").is_some() && (a.get("kind").is_some() || a.get("value").is_some())
            {
                return Err("请用 kind 和 value，或只提供 condition".into());
            }
            if parse_condition(&targets::condition(a)).is_none()
                || (a["kind"] == "change" && present("value"))
            {
                return Err(format!(
                    "等待条件无效，请指定 kind（{}）和对应 value",
                    WAIT_KINDS.join("、")
                ));
            }
        }
        "device_fs" => {
            let key = match a["action"].as_str() {
                Some("mv") => "dest_path",
                Some("pull" | "push") => "workspace_path",
                Some("write") if a["content"].is_null() => "content",
                _ => return Ok(()),
            };
            if !present(key) {
                return Err(format!("{} 缺少 {key}", a["action"]));
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn validate(args: &Value, schema: &Value) -> Result<(), String> {
    if !args.is_object() {
        return Err("参数必须为 JSON 对象".into());
    }
    check(args, schema, "参数", 0)
}
fn check(v: &Value, schema: &Value, path: &str, depth: u8) -> Result<(), String> {
    if depth > 24 {
        return Err("参数层级过深".into());
    }
    let valid = match schema["type"].as_str() {
        Some("string") => v.is_string(),
        Some("integer") => v.is_i64() || v.is_u64(),
        Some("number") => v.is_number(),
        Some("boolean") => v.is_boolean(),
        Some("array") => v.is_array(),
        Some("object") => v.is_object(),
        Some("null") => v.is_null(),
        _ => true,
    };
    if !valid {
        return Err(format!("{path} 需要 {}", schema["type"]));
    }
    if schema["enum"].as_array().is_some_and(|a| !a.contains(v)) {
        return Err(format!(
            "{path} 可选值：{}",
            schema["enum"]
                .to_string()
                .chars()
                .take(200)
                .collect::<String>()
        ));
    }
    let range = |n: f64, lo: &str, hi: &str| -> Result<(), String> {
        if let Some(min) = schema[lo].as_f64() {
            if n < min {
                return Err(format!("{path} 低于下限 {min}"));
            }
        }
        if let Some(max) = schema[hi].as_f64() {
            if n > max {
                return Err(format!("{path} 超过上限 {max}"));
            }
        }
        Ok(())
    };
    if let Some(n) = v.as_f64() {
        range(n, "minimum", "maximum")?;
    }
    if let Some(s) = v.as_str() {
        range(s.chars().count() as f64, "minLength", "maxLength")?;
    }
    if let Some(a) = v.as_array() {
        range(a.len() as f64, "minItems", "maxItems")?;
        if schema["items"].is_object() {
            for (i, entry) in a.iter().enumerate() {
                check(entry, &schema["items"], &format!("{path}[{i}]"), depth + 1)?;
            }
        }
    }
    if let Some(obj) = v.as_object() {
        if let Some(required) = schema["required"].as_array() {
            for k in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(k) {
                    return Err(format!("{path} 缺少必填参数 {k}"));
                }
            }
        }
        for (key, value) in obj {
            let prop = &schema["properties"][key];
            if prop.is_null()
                && schema["additionalProperties"] == false
                && schema.get("patternProperties").is_none()
            {
                return Err(format!("{path} 不支持字段 {key}"));
            }
            if !prop.is_null() {
                check(value, prop, &format!("{path}.{key}"), depth + 1)?;
            }
        }
    }
    Ok(())
}

pub(super) fn mcp(
    mt: &crate::mcp::McpTool,
    rt: &Runtime,
    dev: &dyn Device,
    round: usize,
    goal: &str,
    settings: &RunOpts,
    call: &ToolCall,
    cancel: &Arc<AtomicBool>,
) -> (String, Option<String>) {
    let auto_max = risk_level(&settings.auto_approve_below);
    let step_timeout = settings.step_timeout_secs.max(5);
    let out;
    let mut stop = None;
    let args_preview: String = call.args.to_string().chars().take(120).collect();
    let label = format!(
        "MCP「{}」.{}({})",
        mt.server_name, mt.orig_name, args_preview
    );
    let gate_res = if mt.require_approval {
        let action_m = ModelAction {
            action: "mcp_call".into(),
            reason: format!(
                "调用外部 MCP 服务「{}」的工具 {}",
                mt.server_name, mt.orig_name
            ),
        };
        let target = Target {
            label: label.clone(),
            checkable: false,
            password: false,
        };
        gate(
            rt,
            dev,
            round,
            &action_m,
            Some(&target),
            goal,
            auto_max,
            step_timeout,
            &cancel,
        )
    } else {
        Ok(())
    };
    match gate_res {
        Err(why) => {
            out = format!("{why}。未调用 MCP 工具 {}。", mt.orig_name);
            stop = Some(if cancel.load(Ordering::Relaxed) {
                "cancelled".into()
            } else {
                why
            });
        }
        Ok(()) => {
            if !Registry::current(mt) || cancel.load(Ordering::Relaxed) {
                return ("MCP 已变更或被取消，未执行".into(), None);
            }
            rt.push_step(Step::new(
                round,
                StepKind::Act,
                format!("MCP「{}」：{}", mt.server_name, mt.orig_name),
            ));
            let t = std::time::Instant::now();
            match crate::mcp::call_tool(
                &mt.server_id,
                &mt.orig_name,
                &call.args,
                step_timeout,
                &cancel,
            ) {
                Ok(text) => {
                    let preview = preview_detail(&text, 10, 500);
                    rt.patch_last(|s| {
                        s.status = StepState::Done;
                        s.ms = Some(t.elapsed().as_millis() as u64);
                        s.detail.insert("服务".into(), json_str(&mt.server_name));
                        s.detail.insert("工具".into(), json_str(&mt.orig_name));
                        if !args_preview.is_empty() && args_preview != "{}" {
                            s.detail.insert("参数".into(), json_str(&args_preview));
                        }
                        s.detail.insert("结果".into(), json_str(&preview));
                    });
                    out = text;
                }
                Err(e) => {
                    rt.patch_last(|s| {
                        s.status = StepState::Failed;
                        s.ms = Some(t.elapsed().as_millis() as u64);
                        s.detail.insert("错误".into(), json_str(&e));
                    });
                    out = format!(
                        "MCP「{}」工具 {} 执行失败：{e}",
                        mt.server_name, mt.orig_name
                    );
                }
            }
        }
    }

    (out, stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn web_text_continues_only_after_loading_and_keeps_identity() {
        let mut registry = Registry::new(false);
        let spec = json!({"type":"function","function":{"name":"website_write","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}});
        let policy = Execution::text("content", &["path"]);
        let plugin = PluginTool {
            plugin: "demo.web".into(),
            plugin_name: "demo".into(),
            execution: policy.clone(),
            runtime: true,
            name: "website_write".into(),
            description: "draft".into(),
            parameters: spec["function"]["parameters"].clone(),
        };
        registry.add(spec.clone(), policy, Owner::Plugin(plugin));
        registry.add(spec.clone(), Execution::default(), Owner::Core);
        assert_eq!(registry.group("website_write"), Some("demo.web"));
        let mut c = continuation::Continuation::new();
        registry.configure(&mut c, &json!([]));
        assert!(c.rules.is_empty());
        registry.configure(&mut c, &json!([spec]));
        let mut resp = ChatResp {
            content: String::new(),
            reasoning: None,
            raw_calls: json!([{"function":{"name":"website_write","arguments":"{\"path\":\"index.html\",\"content\":\"<main>\\n<pa"}}]),
            calls: vec![ToolCall {
                id: "a".into(),
                name: "website_write".into(),
                args: Value::Null,
            }],
        };
        assert!(c.recover(&resp, &Default::default()).unwrap().is_some());
        let mut m = vec![];
        c.resume(&mut m, 0).unwrap();
        assert!(m[0]["content"].as_str().unwrap().contains("content"));
        resp.calls[0].args = json!({"path":"other.html","content":"</main>"});
        assert!(c.join(&mut resp).is_err());
        resp.calls[0].args["path"] = json!("index.html");
        c.join(&mut resp).unwrap();
        assert_eq!(resp.calls[0].args["content"], "<main>\n</main>");
        assert_eq!(
            serde_json::from_str::<Value>(
                resp.raw_calls[0]["function"]["arguments"].as_str().unwrap()
            )
            .unwrap(),
            resp.calls[0].args
        );
        assert!(registry.resolve(&resp.calls[0], &json!([])).is_err());
    }
    #[test]
    fn validates_and_refuses_undeclared_tools() {
        let schema = json!({"properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false});
        for input in [
            json!({}),
            json!({"text":false}),
            json!({"text":"ok","extra":1}),
        ] {
            assert!(validate(&input, &schema).is_err());
        }
        assert!(validate(&json!({"text":"ok"}), &schema).is_ok());
        let reg = Registry::new(false);
        let call = ToolCall {
            id: "a".into(),
            name: "screen".into(),
            args: json!({}),
        };
        assert!(reg.resolve(&call, &json!([])).is_err());
        assert!(reg.resolve(&call, &reg.specs).is_ok());
    }
}

#[cfg(test)]
#[test]
fn enforce_tool_boundaries() {
    let reg = Registry::new(false);
    let ok = |name: &str, args| {
        reg.resolve(
            &ToolCall {
                id: "t".into(),
                name: name.into(),
                args,
            },
            &reg.specs,
        )
        .is_ok()
    };
    assert!(ok("wait", json!({"seconds":300})));
    assert!(!ok("wait", json!({"seconds":301})));
    assert!(!ok("wait_for", json!({"condition":"text:ok","timeout":0})));
    assert!(ok("screen", json!({"compare":["A","B"]})));
    assert!(!ok("screen", json!({"compare":["A"]})));
    assert!(ok("logs", json!({})));
    assert!(!ok("logs", json!({"clear":true})));
    assert!(crate::debug::classify_shell_cmd("logcat -d -c", false).is_err());
    assert!(crate::debug::classify_shell_cmd("logcat -d -t 100", false).is_ok());
    assert!(!ok("open", json!({"page":"wifi","app":"demo"})));
    assert!(!ok("device_fs", json!({"action":"push","path":"/a"})));
    assert!(!ok("collect", json!({"direction":"down","max_reads":9})));
    assert!(ok("wait_for", json!({"condition":"text:开始"})));
    assert!(ok("wait_for", json!({"kind":"resource_id","value":"btn"})));
    assert!(!ok("wait_for", json!({"kind":"text","condition":"loaded"})));
    assert!(!ok("wait_for", json!({"kind":"installed"})));
    let schema = json!({"properties":{"steps":{"type":"array","items":{"type":"object","required":["text"],"properties":{"text":{"type":"string","maxLength":2}}}}}});
    assert!(validate(&json!({"steps":[{"text":"中文"}]}), &schema).is_ok());
    assert!(validate(&json!({"steps":[{"text":"三个字"}]}), &schema)
        .unwrap_err()
        .contains("steps[0].text"));
}
