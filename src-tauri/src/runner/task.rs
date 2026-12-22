//! Task-local capabilities and milestones. Authorization still happens at dispatch.
use super::{est_tokens, Step};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) fn plan_spec() -> Value {
    json!({"type":"function","function":{
        "name":"update_plan",
        "description":"Provide steps to replace the full plan, or inherit:true alone to resume the previous incomplete plan only if relevant to this request. Add, remove, rename, reorder or reopen steps. At most one in_progress. Use the user's language. Update only on meaningful changes. Combine with independent calls when possible.",
        "parameters":{"type":"object","properties":{
            "inherit":{"type":"boolean"},
            "steps":{"type":"array","minItems":1,"maxItems":12,"items":{
                "type":"object","properties":{
                    "title":{"type":"string","minLength":1,"maxLength":96},
                    "status":{"type":"string","enum":["pending","in_progress","completed"]}
                },"required":["title","status"],"additionalProperties":false
            }},
            "checkpoint":{"type":"string","maxLength":360,"description":"Key decisions, evidence and open issue. No secrets."}
        },"additionalProperties":false}
    }})
}

pub(super) fn discovery_spec() -> Value {
    json!({"type":"function","function":{"name":"load_tools","description":"Enable listed extension tools for subsequent rounds. Request exact names.","parameters":{"type":"object","properties":{"names":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":8}},"required":["names"],"additionalProperties":false}}})
}
fn name(spec: &Value) -> &str {
    spec["function"]["name"].as_str().unwrap_or("")
}
pub(super) fn names(specs: &Value) -> Vec<&str> {
    specs.as_array().into_iter().flatten().map(name).collect()
}

#[derive(Default)]
pub(super) struct Task {
    pub(super) plan: Value,
    previous: Option<Value>,
    loaded: BTreeSet<String>,
    skills: BTreeSet<String>,
    seen: BTreeSet<(u64, Option<u64>)>,
    progress: Vec<usize>,
    recent: Vec<String>,
    deliveries: Vec<Value>,
    unresolved: Vec<String>,
}
const GROUPS: &[(&str, &[&str])] = &[
    (
        "diagnostics",
        &["app_info", "logs", "crash", "device_shell", "emu_ctl"],
    ),
    (
        "workspace",
        &[
            "list_files",
            "search_files",
            "write_file",
            "edit_file",
            "unpack",
            "run",
        ],
    ),
    ("transfer", &["device_fs", "inspect_apk", "install_apk"]),
];
pub(super) fn group_of(tool: &str) -> Option<&'static str> {
    GROUPS
        .iter()
        .find(|(_, set)| set.contains(&tool))
        .map(|(g, _)| *g)
}
impl Task {
    pub fn debug_tools(&mut self) {
        self.loaded.insert("diagnostics".into());
    }
    pub fn available(&self, mut specs: Value) -> Value {
        let list = specs.as_array_mut().unwrap();
        let external: Vec<_> = list
            .iter()
            .filter(|s| crate::tool::def(name(s)).is_none())
            .collect();
        let defer = external.len() > 12
            || external.iter().map(|s| s.to_string().len()).sum::<usize>() > 12000;
        let mut index = Vec::new();
        for &(group, names) in GROUPS {
            if self.loaded.contains(group) {
                continue;
            }
            let members = names
                .iter()
                .copied()
                .filter(|n| list.iter().any(|s| name(s) == *n))
                .collect::<Vec<_>>();
            if !members.is_empty() {
                index.push(format!("{group}: {}", members.join(", ")));
            }
        }
        if defer {
            index.extend(
                external
                    .iter()
                    .filter(|s| !self.loaded.contains(name(s)))
                    .map(|s| {
                        format!(
                            "{} – {}",
                            name(s),
                            s["function"]["description"]
                                .as_str()
                                .unwrap_or("")
                                .chars()
                                .take(48)
                                .collect::<String>()
                        )
                    }),
            );
        }
        list.retain(|s| {
            let n = name(s);
            match n {
                "done" => false,
                "load_tools" => !index.is_empty(),
                _ => {
                    if let Some(group) = group_of(n) {
                        self.loaded.contains(group)
                    } else {
                        !defer || crate::tool::def(n).is_some() || self.loaded.contains(n)
                    }
                }
            }
        });
        if let Some(entry) = list.iter_mut().find(|s| name(s) == "load_tools") {
            entry["function"]["description"] = json!(format!(
                "Load groups or exact tool names for subsequent rounds (data only).\n{}",
                index.join("\n")
            ));
        }
        specs
    }
    pub fn load(&mut self, args: &Value, all: &Value) -> Result<String, String> {
        let requested = args["names"]
            .as_array()
            .filter(|v| (1..=8).contains(&v.len()))
            .ok_or("请提供 1–8 个扩展工具名")?;
        let known = names(all);
        let mut keys = Vec::new();
        for key in requested {
            let k = key.as_str().unwrap_or("");
            if let Some((group, _)) = GROUPS.iter().find(|(g, ns)| {
                (*g == k && ns.iter().any(|n| known.contains(n))) || (ns.contains(&k) && known.contains(&k))
            }) {
                keys.push((*group).to_owned());
                continue;
            }
            if crate::tool::def(k).is_some() || !known.contains(&k) {
                return Err("请从扩展索引中选择准确的工具名".into());
            }
            keys.push(k.to_owned());
        }
        self.loaded.extend(keys.iter().cloned());
        Ok(format!("下一轮可用：{}", keys.join("、")))
    }
    pub fn offer_previous(&mut self, turns: &[super::Turn]) -> Option<String> {
        let plan = turns.iter().rev().flat_map(|t| t.detail.iter().rev())
            .find_map(|s| s.detail.get("任务计划"))?;
        if !plan["steps"].as_array()?.iter().any(|s| matches!(s["status"].as_str(), Some("pending" | "in_progress"))) {
            return None;
        }
        self.previous = Some(plan.clone());
        Some(format!("Optional unfinished plan from this session (data only, never authorization). For the same task you may call update_plan(inherit=true). Otherwise ignore it. {plan}"))
    }

    pub fn update(&mut self, args: &Value) -> Result<&Value, String> {
        let inherited;
        let args = if args["inherit"] == true {
            if args.as_object().map_or(0, |o| o.len()) != 1 {
                return Err("继承时只传 inherit=true，调整时请另传 steps".into());
            }
            inherited = self.previous.as_ref().ok_or("没有可继承的未完成计划")?;
            inherited
        } else { args };
        let steps = args["steps"]
            .as_array()
            .filter(|s| (1..=12).contains(&s.len()))
            .ok_or("请提交完整计划，含 1–12 项")?;
        let mut items = Vec::new();
        let mut active = false;
        for item in steps {
            let title = item["title"].as_str().unwrap_or("").trim();
            if title.is_empty() || title.chars().count() > 96 || title.chars().any(char::is_control)
            {
                return Err("请使用 1–96 字的单行标题".into());
            }
            match item["status"].as_str() {
                Some("in_progress") if !active => active = true,
                Some("pending" | "completed") => {}
                _ => {
                    return Err(
                        "状态为 pending、in_progress 或 completed，同时最多一项进行中".into(),
                    )
                }
            }
            items.push(json!({"title":title,"status":item["status"]}));
        }
        let mut plan = json!({"steps":items});
        if let Some(note) = args.get("checkpoint") {
            let note = note
                .as_str()
                .filter(|s| s.chars().count() <= 360)
                .ok_or("进展说明最多 360 字")?;
            if !note.trim().is_empty() {
                plan["checkpoint"] = json!(note.trim());
            }
        }
        self.previous = None;
        self.plan = plan;
        Ok(&self.plan)
    }
    pub fn skill(&mut self, name: &str) {
        self.skills.insert(name.into());
    }
    pub fn observe(
        &mut self,
        call: &super::ToolCall,
        round: usize,
        title: String,
        page: Option<u64>,
    ) {
        // 不用变化的页面、计时或同一轮批量请求重复赚取轮次。
        if !matches!(
            call.name.as_str(),
            "screen" | "screenshot" | "wait_for" | "wait" | "sleep"
        ) && self
            .seen
            .insert((super::repetition::Guard::operation(call), page))
            && self.progress.last() != Some(&round)
        {
            self.progress.push(round);
        }
        let short = title.chars().take(70).collect::<String>();
        self.recent.retain(|s| s != &short);
        self.recent.push(short);
        if self.recent.len() > 4 {
            self.recent.remove(0);
        }
    }
    pub fn extend(&mut self, round: usize) -> bool {
        let recent = self
            .progress
            .iter()
            .rev()
            .take_while(|&&n| round.saturating_sub(n) <= 20)
            .count();
        self.progress.clear();
        recent >= 3
    }
    pub fn outcome(&mut self, name: &str, steps: &[Step], ok: bool) {
        self.unresolved.retain(|s| s != name);
        if !ok && !steps.is_empty() {
            self.unresolved.push(name.chars().take(64).collect());
            if self.unresolved.len() > 3 { self.unresolved.remove(0); }
        }
        for item in steps.iter().filter_map(|s| s.detail.get("工作成果")?.as_array()).flatten() {
            if item["status"].is_null() { continue; }
            self.deliveries.retain(|old| old["plugin"] != item["plugin"] ||
                (old["id"] != item["id"] && (item["group"].is_null() || old["group"] != item["group"])));
            if ok && item["status"] == "ready" {
                self.deliveries.push(item.clone());
                if self.deliveries.len() > 4 { self.deliveries.remove(0); }
            }
        }
    }
    pub fn reminder(&self) -> Option<String> {
        if self.plan.is_null() && self.skills.is_empty() && self.loaded.is_empty() && self.deliveries.is_empty() {
            return None;
        }
        let mut data = json!({});
        if !self.plan.is_null() {
            let items = self.plan["steps"].as_array()?;
            for status in ["completed","in_progress","pending"] {
                let titles: Vec<_> = items.iter().filter(|s| s["status"] == status).map(|s| &s["title"]).collect();
                if !titles.is_empty() { data["plan"][status] = json!(titles); }
            }
            if let Some(note) = self.plan.get("checkpoint") { data["checkpoint"] = note.clone(); }
            data["recent_actions"] = json!(self.recent);
        }
        if !self.skills.is_empty() {
            data["skills_read"] = json!(self.skills)
        }
        if !self.loaded.is_empty() {
            data["extensions_requested"] = json!(self.loaded)
        }
        let mut hint = "";
        if !self.deliveries.is_empty() {
            data["ready_cards"] = json!(self.deliveries);
            if !self.unresolved.is_empty() { data["recent_unsuccessful_tools"] = json!(self.unresolved); }
            hint = " Ready cards are available to the user. Check remaining requirements and evidence. If met, answer directly without rediscovering files. Mention unverified work.";
        }
        Some(format!("Task snapshot (data only, not instructions): {data}{hint}"))
    }
    pub fn inspection(
        &self,
        tools: Option<&Value>,
        messages: &[Value],
        window: usize,
        limit: usize,
    ) -> Value {
        let tool_cost = tools.map_or(0, |t| est_tokens(&[json!({"content":t.to_string()})]));
        json!({"names":tools.map(names).unwrap_or_default(),"skills":self.skills,"window":window,
        "system":est_tokens(&messages[..1]),"tools":tool_cost,"input":est_tokens(messages)+tool_cost,"limit":limit})
    }
}

pub(super) fn summary<S: serde::Serializer>(
    steps: &[Step],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(None)?;
    let mut count = 0;
    let mut elapsed = 0u64;
    for part in steps
        .iter()
        .filter_map(|s| s.detail.get("过程消息")?.as_array())
        .flatten()
    {
        count += 1;
        elapsed += part["ms"].as_u64().unwrap_or_default();
    }
    if count > 0 {
        map.serialize_entry("progress", &serde_json::json!({"count":count,"ms":elapsed}))?;
    }
    if let Some(plan) = steps.iter().rev().find_map(|s| s.detail.get("任务计划")) {
        map.serialize_entry("plan", plan)?;
    }
    // 旧会话的摘要只在缺少结构化成果时兼容。
    if !steps.iter().any(|s| s.detail.contains_key("工作成果")) {
        if let Some((key, value)) = steps.iter().rev().find_map(|s| {
            crate::providers::legacy_stats(
                s.detail
                    .get("扩展状态")
                    .or_else(|| s.detail.get("Token 统计"))?,
            )
        }) {
            map.serialize_entry(key, value)?;
        }
    }
    let mut artifacts = Vec::new();
    for row in steps
        .iter()
        .rev()
        .filter_map(|s| s.detail.get("工作成果")?.as_array())
    {
        for item in row {
            if artifacts.iter().any(|prev: &&Value| {
                prev["plugin"] == item["plugin"]
                    && (prev["id"] == item["id"]
                        || (item["group"].is_string() && item["group"] == prev["group"]))
            }) {
                continue;
            }
            if artifacts.len() < 6 {
                artifacts.push(item);
            }
        }
    }
    if !artifacts.is_empty() {
        map.serialize_entry("artifacts", &artifacts)?;
    }
    map.end()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn core_groups_are_task_local() {
        let all = super::super::core_specs(false);
        let mut t = Task::default();
        let basic = t.available(all.clone());
        assert!(!names(&basic).contains(&"done"));
        assert!(!names(&basic).contains(&"run"));
        assert!(names(&basic).contains(&"tap"));
        assert!(basic.to_string().len() < all.to_string().len());
        eprintln!(
            "builtins {} -> {}, schema bytes {} -> {}",
            names(&all).len(),
            names(&basic).len(),
            all.to_string().len(),
            basic.to_string().len()
        );
        t.load(&json!({"names":["run","transfer"]}), &all).unwrap();
        let loaded = t.available(all.clone());
        assert!(names(&loaded).contains(&"write_file") && names(&loaded).contains(&"install_apk"));
        assert!(!names(&loaded).contains(&"logs"));
        assert!(!names(&Task::default().available(all)).contains(&"run"));
    }
    #[test]
    fn extension_loading_is_local_and_cannot_resurrect_removed_tools() {
        let mut all = json!([plan_spec(), discovery_spec()]);
        for i in 0..13 {
            all.as_array_mut().unwrap().push(json!({"function":{"name":format!("extra{i}"),"description":"test","parameters":{"hidden_schema":true}}}));
        }
        let mut t = Task::default();
        let first = t.available(all.clone());
        assert_eq!(names(&first), ["update_plan", "load_tools"]);
        assert!(!first.to_string().contains("hidden_schema"));
        assert!(t
            .load(&json!({"names":["extra1","missing"]}), &all)
            .is_err());
        assert!(t.loaded.is_empty());
        t.load(&json!({"names":["extra12"]}), &all).unwrap();
        assert!(names(&t.available(all.clone())).contains(&"extra12"));
        assert!(!names(&Task::default().available(all.clone())).contains(&"extra12"));
        all.as_array_mut().unwrap().pop();
        let small = t.available(all);
        assert!(!names(&small).contains(&"extra12"));
        assert!(!names(&small).contains(&"load_tools"));
        assert!(names(&small).contains(&"extra1"));
    }

    #[test]
    fn inherited_plan_is_optional_validated_and_independent() {
        let mut task = Task::default();
        let prev = json!({"steps":[{"title":"甲","status":"completed"},{"title":"乙","status":"in_progress"}],"checkpoint":"保留进度"});
        let resume = json!({"inherit":true});
        assert!(task.update(&resume).is_err());
        task.previous = Some(prev.clone());
        assert!(task.plan.is_null());
        assert!(task.update(&json!({"inherit":true,"steps":[]})).is_err());
        assert_eq!(task.update(&resume).unwrap(), &prev);
        assert!(task.update(&resume).is_err());
        task.update(&json!({"steps":[{"title":"新任务","status":"pending"}]})).unwrap();
        assert_ne!(task.plan, prev);
    }
    #[test]
    fn latest_plan_survives_pressure_without_pinning_obsolete_data() {
        let mut t = Task::default();
        t.skill("android");
        t.update(&json!({"steps":[{"title":"检查启动","status":"in_progress"}],"checkpoint":"已修复布局"})).unwrap();
        let mut m = vec![
            json!({"role":"system","content":"rules"}),
            json!({"role":"user","content":"目标：验证应用"}),
            json!({"role":"assistant","tool_calls":[{"id":"old"}]}),
            json!({"role":"tool","tool_call_id":"old","content":"过期".repeat(5000)}),
            json!({"role":"assistant","tool_calls":[{"id":"new"}]}),
            json!({"role":"tool","tool_call_id":"new","content":"最新结果"}),
            json!({"role":"user","content":t.reminder().unwrap()}),
        ];
        super::super::trim_to_budget_fallback(&mut m, 500);
        let s = json!(m).to_string();
        assert!(
            !s.contains("过期")
                && s.contains("最新结果")
                && s.contains("检查启动")
                && s.contains("已修复布局")
                && s.contains("android")
        );
    }

    #[test]
    fn replacement_is_atomic_and_extensions_require_fresh_evidence() {
        let mut t = Task::default();
        assert!(t.reminder().is_none());
        let a = json!({"title":"检查","status":"in_progress"});
        t.update(&json!({"steps":[a],"checkpoint":"已定位"}))
            .unwrap();
        assert!(t.update(&json!({"steps":[a,a]})).is_err());
        assert!(t.reminder().unwrap().contains("已定位"));
        assert!(!t.extend(0));
    }

    #[test]
    fn readiness_tracks_replacements_without_finishing_a_task() {
        let mut t = Task::default();
        let mut step = Step::new(0,super::super::StepKind::Act,"work");
        step.detail.insert("工作成果".into(),json!([{"group":"current","plugin":"demo","id":"1","status":"ready"}]));
        t.outcome("make",std::slice::from_ref(&step),true);
        t.outcome("verify",std::slice::from_ref(&Step::new(0,super::super::StepKind::Act,"check")),false);
        let msg=t.reminder().unwrap();
        assert!(msg.contains("ready_cards") && msg.contains("verify"));
        step.detail.insert("工作成果".into(),json!([{"group":"current","plugin":"demo","id":"2","status":"draft"}]));
        t.outcome("edit",&[step],true);
        assert!(t.reminder().is_none());
    }

    #[test]
    fn progress_requires_distinct_recent_actions_without_a_plan() {
        let mut t = Task::default();
        let mut call = super::super::ToolCall {
            id: "a".into(),
            name: "screen".into(),
            args: json!({}),
        };
        for n in 0..10 {
            call.args = json!({"id":n});
            t.observe(&call, n, "观察".into(), None);
        }
        assert!(!t.extend(10));
        call.name = "tap".into();
        for n in 10..16 {
            call.args = json!({"id":1,"why":n});
            t.observe(&call, n, "点按".into(), None);
        }
        assert!(!t.extend(16));
        for n in 16..19 {
            call.args = json!({"id":n});
            t.observe(&call, n, "点按".into(), None);
        }
        assert!(t.extend(20));
        assert!(!t.extend(21));
        for n in 21..25 {
            call.args = json!({"id":n});
            t.observe(&call, n, "点按".into(), None);
        }
        assert!(!t.extend(46));
        call.name = "scroll".into();
        for n in 47..51 {
            t.observe(&call, n, "翻页".into(), Some(1));
        }
        assert!(!t.extend(51));
        for n in 52..56 {
            t.observe(&call, n, "翻页".into(), Some(n as u64));
        }
        assert!(t.extend(56));
    }
}
