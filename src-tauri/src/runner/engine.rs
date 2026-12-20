//! One round scheduler for foreground tasks and isolated device leases.
//! A caller supplies either the main registry or a restricted capability set, never both.
use super::{
    repetition::{Guard, Signal},
    task::Task,
    ChatResp, ToolCall,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) enum Flow {
    Next,
    Stop,
}
pub(crate) enum Scope {
    Main { ceiling: usize },
    Delegated { tools: Value },
}
pub(crate) struct Engine {
    scope: Scope,
    pub(super) task: Task,
    pub limit: usize,
    pub repeating: bool,
    pub warning: bool,
    actions: Guard,
    meta: Guard,
}
impl Engine {
    pub fn run(
        scope: Scope,
        limit: usize,
        cancel: &AtomicBool,
        mut step: impl FnMut(&mut Self, usize) -> Flow,
    ) {
        let mut e = Self {
            scope,
            limit,
            repeating: false,
            warning: false,
            task: Task::default(),
            actions: Guard::default(),
            meta: Guard::default(),
        };
        let mut n = 0;
        while n < e.limit && !cancel.load(Ordering::Acquire) {
            if let Scope::Main { ceiling } = e.scope {
                // 在最后四个可操作轮次之前决定续期，给恢复和核验留出空间。
                if n + 5 == e.limit && e.limit < ceiling && !e.repeating && !e.warning && e.task.extend(n) {
                    e.limit = (e.limit + 20).min(ceiling);
                }
            }
            if matches!(step(&mut e, n), Flow::Stop) {
                break;
            }
            n += 1;
        }
    }
    pub fn tools(&self, debug: bool) -> Value {
        match &self.scope {
            Scope::Main { .. } => self.task.available(super::tool_specs_for_mode(debug)),
            Scope::Delegated { tools } => tools.clone(),
        }
    }
    pub fn exposes(tools: &Value, name: &str) -> bool {
        tools
            .as_array()
            .is_some_and(|list| list.iter().any(|s| s["function"]["name"] == name))
    }
    pub fn observe(&mut self, call: &ToolCall, result: &str, screen: Option<u64>) {
        let meta = matches!(
            call.name.as_str(),
            "update_plan" | "load_tools" | "read_skill"
        );
        let guard = if meta {
            &mut self.meta
        } else {
            self.meta = Guard::default();
            &mut self.actions
        };
        match guard.observe(call, result, screen) {
            Signal::Continue if !meta => self.warning = false,
            Signal::Warn => self.warning = true,
            Signal::Finish => self.repeating = true,
            _ => {}
        }
    }
}

#[cfg(test)]
#[test]
fn only_productive_main_tasks_extend_and_keep_a_final_window() {
    for (active,expected) in [(true,200),(false,40)] {
        let mut count=0;
        Engine::run(Scope::Main{ceiling:200},40,&AtomicBool::new(false),|e,n|{
            count+=1;
            if active {
                let call=ToolCall{id:String::new(),name:"tap".into(),args:json!({"id":n})};
                e.task.observe(&call,n,String::new(),None);
            }
            if n+5>=expected {assert_eq!(e.limit,expected);}
            Flow::Next
        });
        assert_eq!(count,expected);
    }
}

pub fn assistant(resp: &ChatResp) -> Value {
    let mut message = json!({"role":"assistant","content":if resp.content.trim().is_empty(){Value::Null}else{json!(resp.content)},"tool_calls":resp.raw_calls});
    if let Some(r) = &resp.reasoning {
        message["reasoning_content"] = json!(r);
    }
    message
}
pub fn result(id: &str, text: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":text})
}
