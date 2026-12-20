//! Preflight an entire sequence before the first effect. Dispatch always uses the normal runner.
use super::*;
use serde_json::{json, Value};
const ALLOWED: [&str; 8] = ["wait", "screen", "tap", "type", "scroll", "gesture", "key", "wait_for"];

pub fn spec() -> Value {
    json!({"type":"function","function":{"name":"device_flow","description":"单独调用，顺序执行 2–6 个确定步骤。每项 tool 和 args 同单步。只允许首步使用编号，后续用语义目标或相对偏移。绝对坐标须首步。wait 1–3秒，wait_for 至多20秒，screen 可放末尾。失败即停，手势效果未确认时仅可继续等待和读屏，不重放。","parameters":{"type":"object","additionalProperties":false,"required":["steps"],"properties":{
    "steps":{"type":"array","minItems":2,"maxItems":6,"items":{"type":"object","additionalProperties":false,"required":["tool","args"],"properties":{
    "tool":{"type":"string","enum":ALLOWED},"args":{"type":"object","additionalProperties":true}
    }}}
    }}}})
}

pub fn expand(
    outer: &ToolCall,
    registry: &registry::Registry,
    tools: &Value,
) -> Result<Vec<ToolCall>, String> {
    registry.resolve(outer, tools)?;
    let steps = outer.args["steps"].as_array().ok_or("缺少 steps")?;
    let mut calls = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        let name = step["tool"].as_str().ok_or("缺少 tool")?;
        if !ALLOWED.contains(&name) {
            return Err(format!("第 {n} 步不支持该工具"));
        }
        let mut args = step["args"].clone();
        if i > 0
            && (args.get("id").is_some()
                || args.get("to").is_some_and(|v| v.is_number()))
        {
            return Err(format!("第 {n} 步不能预猜编号，请用语义目标或拆分调用"));
        }
        if name=="screen" && n!=steps.len(){return Err("screen 只能用于最后一步".into());}
        if name=="wait" && !args["seconds"].as_u64().is_some_and(|s|(1..=3).contains(&s)){
            return Err("批量固定等待限 1–3 秒".into());
        }
        if name=="gesture" && i>0 && gesture::absolute(&args){
            return Err("绝对坐标需要刚收到的截图，后续请用语义目标和 offset".into());
        }
        if name == "wait_for" && args.is_object() {
            if args.get("timeout").is_none() {
                args["timeout"] = json!(8);
            }
            if !args["timeout"]
                .as_u64()
                .is_some_and(|v| (1..=20).contains(&v))
            {
                return Err("批量等待限 1–20 秒".into());
            }
        }
        let call = ToolCall {
            name: name.into(),
            args,
            id: outer.id.clone(),
        };
        if !matches!(
            registry
                .resolve(&call, tools)
                .map_err(|e| format!("第 {n} 步：{e}"))?,
            registry::Owner::Core
        ) {
            return Err("只接受内置设备工具".into());
        }
        if matches!(name, "tap" | "type" | "gesture" | "scroll") {
            targets::Selector::parse(name, &call.args).map_err(|e| format!("第 {n} 步：{e}"))?;
        }
        calls.push(call);
    }
    Ok(calls)
}
pub fn check_device(rt: &Runtime) -> Result<(), String> {
    if let Some(app) = rt.ui.lock().unwrap().clone() {
        use crate::bridge::Manager;
        let (key, serial) = {
            let s = rt.session.lock().unwrap();
            (s.key.clone(), s.device_serial.clone())
        };
        crate::checked_device(&app.state::<crate::AppState>(), &key, &serial)?;
    }
    Ok(())
}
#[test]
fn reject_before_dispatch() {
    let reg = registry::Registry::new(false);
    let valid = json!({"tool":"tap","args":{"text":"保存"}});
    for bad in [
        json!({"tool":"tap","args":{"id":1}}),
        json!({"tool":"device_shell","args":{"cmd":"noop"}}),
        json!({"tool":"gesture","args":{"action":"swipe","from":[10,20],"to":[320,40]}}),
        json!({"tool":"gesture","args":{"action":"drag","label":"按钮","offset":[20,50],"hold_ms":99999}}),
        json!({"tool":"wait","args":{"seconds":4}}),
        json!({"tool":"tap","args":{}}),
        json!({"tool":"wait_for","args":{"kind":"loaded","timeout":100}}),
        json!({"tool":"device_flow","args":{}}),
    ] {
        let call = ToolCall {
            name: "device_flow".into(),
            id: "id".into(),
            args: json!({"steps":[valid,bad]}),
        };
        assert!(expand(&call, &reg, &reg.specs).is_err());
    }
}
