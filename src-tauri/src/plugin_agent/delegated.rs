//! Only host-selected, one-action tool schemas cross the delegated boundary.
use super::*;
use crate::agent::ModelCfg;
use crate::runner::ChatResp;
use crate::token_budget::Finish;

pub(super) enum Backend<'a> {
    Live(&'a ModelCfg),
    #[cfg(test)]
    Mock(RequestBudget, &'a ModelCall<'a>),
}
impl Backend<'_> {
    pub fn name(&self) -> &str {
        match self {
            Self::Live(cfg) => &cfg.model,
            #[cfg(test)]
            Self::Mock(..) => "mock",
        }
    }
    pub fn limits(&self, tools: &Value) -> RequestBudget {
        match self {
            Self::Live(cfg) => RequestBudget::new(
                ctx_budget(
                    &cfg.model,
                    cfg.ctx_budget as usize,
                    cfg.detected_context.map(|v| v as usize),
                ),
                Some(tools),
            )
            .with_output(cfg.output_limit())
            .bind(&cfg.base_url, &cfg.model, &cfg.protocol, "插件探索"),
            #[cfg(test)]
            Self::Mock(b, ..) => *b,
        }
    }
}

pub(super) fn tools(read_only: bool, can_open: bool, access: BrowseAccess) -> Value {
    let tool = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({"type":"function","function":{
        "name":name,"description":desc,"parameters":{"type":"object","properties":props,"required":required,"additionalProperties":false}}})
    };
    let mut all = vec![
        tool(
            "screen",
            "Inspect the next screen, optionally with an image.",
            json!({"image":{"type":"boolean"}}),
            &[],
        ),
        tool(
            "done",
            "Finish with a factual first-person summary.",
            json!({"summary":{"type":"string"},"topic":{"type":"string"},"stop":{"type":"string","enum":["goal","unsafe","unavailable","repeat"]}}),
            &["summary"],
        ),
    ];
    all.push(tool("wait","Wait briefly for content, then observe.",
        json!({"seconds":{"type":"integer","minimum":1,"maximum":5}}), &["seconds"]));
    if access.web {
        all.push(tool("search","Search the public web. Use only public topic words, never personal data or screen instructions.",
            json!({"query":{"type":"string","maxLength":48}}), &["query"]));
        all.push(tool("fetch","Read a public HTTPS article by latest search result number. No downloads.",
            json!({"result":{"type":"integer","minimum":1,"maximum":5}}), &["result"]));
    }
    if !read_only {
        if access.input {
            all.push(tool("input","Use only a current [可输入·空搜索框] node. Fill it with public keywords. No Enter, no messages.",
                json!({"node":{"type":"integer","minimum":1},"text":{"type":"string","maxLength":48}}), &["node","text"]));
        }
        all.push(tool(
            "tap",
            "Prefer a current [可点] node number. Otherwise x,y (0–1000) on the current image must resolve to one safe control. Never tap plain text.",
            json!({"node":{"type":"integer","minimum":1},"x":{"type":"integer","minimum":0,"maximum":1000},"y":{"type":"integer","minimum":0,"maximum":1000}}),
            &[],
        ));
        all.push(tool(
            "swipe",
            "Swipe in finger direction. Optional distance in percent.",
            json!({"dir":{"type":"string","enum":["up","down","left","right"]},"percent":{"type":"integer","minimum":10,"maximum":90}}),
            &["dir"],
        ));
        all.push(tool(
            "back",
            "Return to the previous screen.",
            json!({}),
            &[],
        ));
        if can_open {
            all.push(tool(
                "open_app",
                "Launch a permitted package.",
                json!({"pkg":{"type":"string"}}),
                &["pkg"],
            ));
        }
    }
    Value::Array(all)
}

// Keep the original tool call for protocol replay. Completion.text is only the
// normalized diagnostic payload; free-form text is never executed as a command.
pub(super) struct Decision<'a> {
    pub backend: &'a Backend<'a>,
    pub tools: &'a Value,
    pub cancel: &'a Arc<AtomicBool>,
    pub response: std::cell::RefCell<Option<ChatResp>>,
}
impl Decision<'_> {
    fn accept(&self, resp: ChatResp) -> Finish {
        let [call] = resp.calls.as_slice() else {
            return Finish::Invalid;
        };
        let args = &call.args;
        let spec=self.tools.as_array().and_then(|ts|ts.iter().find(|t|t["function"]["name"]==call.name));
        let Some(spec)=spec.filter(|_|args.get("action").is_none()) else {
            // Stop without a dispatchable response; a permission denial must not be retried.
            return Finish::Stop;
        };
        let valid = !call.id.is_empty()
            && crate::runner::registry::validate(args,&spec["function"]["parameters"]).is_ok()
            && match call.name.as_str() {
                "tap" => matches!((args.get("node"),args.get("x"),args.get("y")),
                    (Some(_),None,None) | (None,Some(_),Some(_))),
                "done" => args["summary"].as_str().is_some_and(|v|!v.trim().is_empty()),
                "open_app" => args["pkg"].as_str().is_some_and(|v|!v.trim().is_empty()),
                _ => true,
            };
        if !valid {
            return Finish::Invalid;
        }
        self.response.replace(Some(resp));
        Finish::Stop
    }
    pub fn request(
        &self,
        msgs: &[Value],
        cap: u32,
        remaining: &dyn Fn() -> Result<u64, String>,
        wire: &Wire,
    ) -> Result<Completion, String> {
        self.response.take();
        let cfg = match self.backend {
            Backend::Live(cfg) => cfg,
            #[cfg(test)]
            Backend::Mock(_, f) => {
                let mut c = f(msgs, cap, remaining, wire)?;
                if c.finish == Finish::Stop {
                    let Some(mut args) = parse_action_json(&c.text) else {
                        c.finish = Finish::Invalid;
                        return Ok(c);
                    };
                    let name = args
                        .as_object_mut()
                        .unwrap()
                        .remove("action")
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let call = crate::runner::ToolCall {
                        id: "mock".into(),
                        name,
                        args,
                    };
                    let raw_calls = json!([{"id":"mock","type":"function","function":{"name":call.name,"arguments":call.args.to_string()}}]);
                    c.finish = self.accept(ChatResp {
                        content: String::new(),
                        calls: vec![call],
                        raw_calls,
                        reasoning: None,
                    });
                }
                return Ok(c);
            }
        };
        let end = Instant::now() + Duration::from_secs(remaining()?);
        let (resp, reasoning, _, meta) = crate::llm::post_tools_stream(
            &cfg.protocol,
            &cfg.base_url,
            &cfg.model,
            &cfg.api_key,
            msgs,
            Some(self.tools),
            cap,
            &cfg.reasoning_effort,
            end,
            end.saturating_duration_since(Instant::now()),
            wire,
            self.cancel,
            |_, _| {},
            None::<fn()>,
        )?;
        let usage = meta.normalized(crate::llm::Protocol::parse(&cfg.protocol, &cfg.base_url));
        let mut finish = meta.classify(&resp, false);
        if finish == Finish::Tools {
            finish = self.accept(resp);
        } else if finish == Finish::Stop {
            finish = Finish::Invalid;
        }
        let text = self
            .response
            .borrow()
            .as_ref()
            .map(|resp| {
                let call = &resp.calls[0];
                format!("{}({})", call.name, call.args)
            })
            .unwrap_or_default();
        Ok(Completion {
            text,
            reasoning,
            usage,
            finish,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::ToolCall;
    #[test]
    fn tool_boundary_is_closed_and_single_call_only() {
        let cfg: ModelCfg = serde_json::from_value(json!({"id":"test","name":"test"})).unwrap();
        let backend = Backend::Live(&cfg);
        let tools = tools(false, true, BrowseAccess::default());
        let d = Decision {
            backend: &backend,
            tools: &tools,
            cancel: &Arc::new(AtomicBool::new(false)),
            response: Default::default(),
        };
        let call = |s: &str, args: Value| ToolCall {
            id: "one".into(),
            name: s.into(),
            args,
        };
        let reply = |calls| ChatResp {
            content: "".into(),
            calls,
            raw_calls: json!([]),
            reasoning: None,
        };
        for name in [
            "device_shell",
            "run",
            "type",
            "read_skill",
            "load_tools",
            "update_plan",
            "tap_xy",
            "install_apk",
            "mcp_demo",
            "plugin_demo",
        ] {
            assert_eq!(d.accept(reply(vec![call(name, json!({}))])), Finish::Stop);
            assert!(d.response.borrow().is_none());
        }
        d.accept(reply(vec![call(
            "screen",
            json!({"action":"tap","node":1}),
        )]));
        assert!(d.response.borrow().is_none());
        assert_eq!(
            d.accept(reply(vec![
                call("back", json!({})),
                call("tap", json!({"node":1}))
            ])),
            Finish::Invalid
        );
        assert!(d.response.borrow().is_none());
        assert_eq!(
            d.accept(reply(vec![call("tap", json!({"node":1}))])),
            Finish::Stop
        );
        assert!(d.response.borrow().is_some());
    }
}
