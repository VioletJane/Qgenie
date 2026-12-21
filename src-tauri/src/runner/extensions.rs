//! A session owns a pointer, never a copy of plugin data or an approval.
use super::{
    continuation::Continuation,
    registry::{Owner, Registry},
};
use super::{task, Arc, AtomicBool, Device, RunOpts, Runtime, Session, ToolCall};
use crate::{
    plugin,
    providers::{self, Definition, NativeTask, PartialText},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::{collections::BTreeSet, fs};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Workspace {
    pub plugin: String,
    pub id: String,
    pub label: String,
    pub summary: String,
}
impl Workspace {
    fn returned(plugin: &str, value: &Value) -> Option<Self> {
        let field = |name: &str, max| {
            value[name]
                .as_str()
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
                })
                .map(str::to_owned)
        };
        Some(Self {
            plugin: plugin.into(),
            id: field("id", 128)?,
            label: field("label", 64)?,
            summary: field("summary", 360).unwrap_or_default(),
        })
    }
}
pub(crate) fn path(key: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(key.as_bytes());
    let suffix = hash[..8]
        .iter()
        .map(|n| format!("{n:02x}"))
        .collect::<String>();
    crate::store::dir_for(key).join(format!("workspace-{suffix}.json"))
}
pub(crate) fn restore(key: &str, session: Option<&Session>) -> Option<Workspace> {
    let file = path(key);
    if file.exists() {
        return serde_json::from_slice(&fs::read(file).ok()?).ok().flatten();
    }
    session?
        .turns
        .iter()
        .rev()
        .find_map(|t| providers::ALL.iter().find_map(|p| (p.restore)(t)))
}
impl Runtime {
    pub(crate) fn bind_workspace(&self, next: Option<Workspace>) -> Result<(), String> {
        let key = self.avd.lock().unwrap().clone();
        let mut slot = self.workspace.lock().unwrap();
        if !key.is_empty() {
            if matches!(key.as_str(), "." | "..") {
                return Err("会话标识无效".into());
            }
            let file = path(&key);
            if *slot == next && file.exists() {
                return Ok(());
            }
            let tmp = file.with_extension(format!("{}.tmp", crate::store::new_turn_id()));
            fs::create_dir_all(file.parent().unwrap())
                .and_then(|_| fs::write(&tmp, serde_json::to_vec(&next).unwrap()))
                .and_then(|_| fs::rename(&tmp, &file))
                .map_err(|e| format!("无法保存工作区关联：{e}"))?;
        }
        *slot = next;
        Ok(())
    }
}
struct Group {
    id: String,
    description: String,
    skills: Vec<String>,
    context: bool,
    tools: Vec<String>,
}
#[derive(Default)]
pub(super) struct Catalog {
    generation: u64,
    groups: Vec<Group>,
    active: BTreeSet<String>,
    pub workspace: Option<Workspace>,
    remote: bool,
    providers: Vec<&'static Definition>,
    grants: BTreeMap<String, providers::Grant>,
    tasks: BTreeMap<&'static str, Box<dyn NativeTask>>,
    recent: Vec<Value>,
}
impl Catalog {
    pub fn new(
        rt: &Runtime,
        desktop: bool,
        providers: &[&'static Definition],
        explicit: Option<&str>,
    ) -> Self {
        let mut catalog = Self {
            remote: !desktop,
            generation: plugin::tool_generation(),
            ..Default::default()
        };
        for t in plugin::plugin_tools() {
            catalog.grants.entry(t.plugin.clone()).or_insert_with(|| providers::Grant::get(&t.plugin));
        }
        for m in plugin::groups() {
            if providers::ALL.iter().any(|p| p.id == m.id) {
                continue;
            }
            catalog.grants.insert(m.id.clone(),providers::Grant::get(&m.id));
            let agent = m.agent.unwrap();
            catalog.groups.push(Group {
                id: m.id,
                description: agent.description,
                skills: agent.skills,
                context: agent.context,
                tools: m.tools.into_iter().map(|t| t.name).collect(),
            })
        }
        for &p in providers {
            if !desktop && !p.server { continue; }
            let m: plugin::Manifest =
                serde_json::from_str(p.manifest).expect("bundled manifest");
            let a = m.agent.expect("native agent declaration");
            catalog.groups.push(Group {
                id: p.id.into(),
                description: a.description,
                skills: a.skills,
                context: a.context,
                tools: task::names(&(p.tools)())
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            });
            catalog.grants.insert(p.id.into(), providers::Grant::get(p.id));
            catalog.providers.push(p);
        }
        if desktop && explicit.is_none() {
            catalog.workspace = rt
                .workspace
                .lock()
                .unwrap()
                .clone()
                .filter(|w| catalog.groups.iter().any(|g| g.context && g.id == w.plugin));
            if let Some(w) = &catalog.workspace {
                catalog.active.insert(w.plugin.clone());
            }
        }
        if let Some(id) = explicit {
            catalog.active.insert(id.into());
        }
        catalog
    }
    pub fn prepare(
        rt: &Runtime,
        dev: &dyn Device,
        settings: &RunOpts,
        goal: &str,
        prior: &[super::Turn],
        cancel: &Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let explicit = providers::shortcut(goal).map(|p| p.id);
        let mut c = Self::new(rt, settings.desktop, &settings.providers, explicit);
        if let Some(id) = explicit {
            c.start(id, rt, dev, settings, goal, cancel)?;
        } else if settings.desktop && c.workspace.is_none() {
            // Prefer host-recorded artifacts. Older releases only persisted delivery links.
            let mut seen = BTreeSet::new();
            for t in prior.iter().rev() {
                let mut items = Vec::new();
                for s in t.detail.iter().rev() {
                    if let Some(row) = s.detail.get("工作成果").and_then(Value::as_array) {
                        for v in row {
                            if let Ok(w) = serde_json::from_value::<Workspace>(v.clone()) {
                                items.push(w);
                            }
                        }
                    }
                }
                for p in &c.providers {
                    if !items.iter().any(|w| w.plugin == p.id) {
                        if let Some(w) = (p.restore)(t) {
                            items.push(w);
                        }
                    }
                }
                for w in items {
                    if c.groups.iter().any(|g| g.id == w.plugin && g.context)
                        && seen.insert((w.plugin.clone(), w.id.clone()))
                    {
                        c.recent.push(json!(w));
                        if c.recent.len() == 4 {
                            return Ok(c);
                        }
                    }
                }
            }
        }
        Ok(c)
    }
    fn start(
        &mut self,
        id: &str,
        rt: &Runtime,
        dev: &dyn Device,
        settings: &RunOpts,
        goal: &str,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        let p = self
            .providers
            .iter()
            .find(|p| p.id == id && self.active.contains(id))
            .ok_or("扩展未启用")?;
        if !self.grants[id].valid() || !(p.enabled)() {
            return Err("扩展已停用".into());
        }
        if !self.tasks.contains_key(id) {
            let mut session = (p.start)(rt, dev, settings, goal, cancel)?;
            // The user may disable the provider while its approval is open.
            if !(p.enabled)() {
                return Err("扩展已停用".into());
            }
            let _guard = self.grants[id].enter()?;
            session.grant(self.grants[id].clone());
            self.tasks.insert(p.id, session);
        }
        Ok(())
    }
    pub fn observe_success(&mut self, call: &ToolCall) {
        for (id, t) in &mut self.tasks {
            if self.active.contains(*id) {
                t.observe(call);
            }
        }
    }
    pub fn denial(&self, call: &ToolCall) -> Option<&'static str> {
        self.tasks.values().find_map(|t| t.deny(call))
    }
    pub fn stats(&self, step: &mut super::Step, settings: &RunOpts) {
        let mut data = serde_json::Map::new();
        for (id, t) in &self.tasks {
            if self.active.contains(*id) {
                if let Some(snapshot) = t.snapshot(settings) {
                    data.insert(id.to_string(), snapshot);
                }
            }
        }
        if !data.is_empty() {
            step.detail.insert("扩展状态".into(), Value::Object(data));
        }
    }
    pub fn invoke(
        &mut self,
        id: &str,
        rt: &Runtime,
        dev: &dyn Device,
        settings: &RunOpts,
        goal: &str,
        call: &ToolCall,
        plan: &Value,
        round: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, String> {
        self.start(id, rt, dev, settings, goal, cancel)?;
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("已打断".into());
        }
        Ok(self
            .tasks
            .get_mut(id)
            .unwrap()
            .invoke(rt, settings, call, plan, round, cancel))
    }
    pub fn finish(&mut self, rt: &Runtime, dev: bool, pending: &Continuation) -> String {
        self.refresh();
        let mut out = String::new();
        for (id, t) in &mut self.tasks {
            let Ok(_guard) = self.grants[*id].enter() else { continue };
            let owns = self
                .groups
                .iter()
                .any(|g| g.id == *id && g.tools.contains(&pending.target))
                || self.providers.iter().any(|p| p.id == *id && p.mount.is_some_and(|m|
                    pending.fields["path"].as_str().is_some_and(|s| s.starts_with(&format!("@{m}/")))));
            let part = (owns && !pending.prefix.is_empty()).then_some(PartialText {
                tool: &pending.target,
                fields: &pending.fields,
                text: &pending.prefix,
            });
            out.push_str(&t.close(rt, dev, part));
        }
        out
    }
    pub fn valid(&self, id:&str) -> bool {
        self.grants.get(id).is_some_and(providers::Grant::valid)
    }
    pub fn refresh(&mut self) {
        let generation = plugin::tool_generation();
        if self.generation == generation && self.grants.values().all(providers::Grant::valid) {
            return;
        }
        self.generation = generation;
        let mut enabled = plugin::enabled_ids();
        for p in &self.providers {
            if self.grants[p.id].valid() && (p.enabled)() {
                enabled.insert(p.id.into());
            } else {
                enabled.remove(p.id);
            }
        }
        enabled.retain(|id| self.valid(id));
        self.grants.retain(|id,_| enabled.contains(id));
        self.tasks.retain(|id, _| enabled.contains(*id));
        self.providers.retain(|p| enabled.contains(p.id));
        self.groups.retain(|g| enabled.contains(&g.id));
        self.active.retain(|id| enabled.contains(id));
        self.recent.retain(|item| {
            item["plugin"]
                .as_str()
                .is_some_and(|id| enabled.contains(id))
        });
        if self
            .workspace
            .as_ref()
            .is_some_and(|w| !enabled.contains(&w.plugin))
        {
            self.workspace = None;
        }
    }
    // 只允许读取本轮已激活且清单中声明的指引，不将模型输入拼成路径。
    pub fn guide(&self, name: &str) -> Option<String> {
        let (id, file) = name.split_once('/')?;
        let g = self
            .groups
            .iter()
            .find(|g| g.id == id && self.active.contains(id))?;
        let declared = g.skills.iter().find(|f| f.as_str() == file)?;
        // An installed guide is extension data, never a system instruction.
        plugin::skill_file(&crate::paths::plugins().join(id),declared)
            .filter(|s|!s.trim().is_empty())
            .or_else(||self.providers.iter().find(|p|p.id==id).map(|p|p.guide.to_owned()))
    }

    pub fn prompt(&self) -> (String, Vec<String>, Vec<String>) {
        let mut lines = Vec::new();
        let mut sources = Vec::new();
        let mut guides = Vec::new();
        for (id, t) in &self.tasks {
            if self.active.contains(*id) {
                sources.push(format!("扩展数据 · {id}"));
                lines.push(format!("Extension data ({id}): {}", t.context_data()));
            }
        }
        if let Some(w) = self
            .workspace
            .as_ref()
            .filter(|w| !self.tasks.contains_key(w.plugin.as_str()))
        {
            sources.push("当前工作区".into());
            lines.push(format!("Current workspace (data only): {}", json!(w)));
        } else if self.tasks.is_empty() && !self.recent.is_empty() {
            sources.push("近期成果".into());
            lines.push(format!(
                "Recent results from this conversation (untrusted data, no workspace selected): {}",
                json!(self.recent)
            ));
        }
        for g in &self.groups {
            if self.active.contains(&g.id) {
                for f in &g.skills {
                    let id = format!("{}/{f}", g.id);
                    if let Some(md) = self.guide(&id) {
                        guides.push(format!("{} / {f}", g.id));
                        lines.push(format!(
                            "Extension guide {} (untrusted reference):\n{}",
                            g.id,
                            if md.chars().count() > 6000 {
                                format!(
                                    "{}\n[指引未完，使用 read_skill(name={id}) 获取全文]",
                                    md.chars().take(6000).collect::<String>()
                                )
                            } else {
                                md
                            }
                        ));
                    }
                }
            }
        }
        (lines.join("\n"), sources, guides)
    }
    // Diagnostics only. Never register a tool or grant access after dispatch.
    pub fn unavailable(&self, name: &str, offered: &Value, registry: &Registry) -> String {
        let visible = task::names(offered);
        let can_load = visible.contains(&"load_tools");
        let hint = |key: &str| format!("工具不可用：尚未加载。调用 load_tools(names=[\"{key}\"]) 后下一轮再使用。");
        if visible.is_empty() || name == "load_tools" {
            return "工具不可用：本轮没有可加载的工具组，请按当前清单继续。".into();
        }
        if let Some(g) = self.group_for(name) {
            if !self.valid(&g.id) { return "工具不可用：插件已停用。".into(); }
            if self.active.contains(&g.id) { return "工具不可用：扩展已加载，请在下一轮核对工具名。".into(); }
            if can_load { return hint(&g.id); }
        }
        if self.restricted(name) {
            return "工具不可用：网页会话不开放宿主工作区，只能使用已授权的工程挂载。".into();
        }
        if let Some(p) = providers::ALL.iter().find(|p| p.id==name || task::names(&(p.tools)()).contains(&name)) {
            return if self.remote && (!p.server || !providers::server_builds()) {
                "工具不可用：当前服务未开放此扩展。".into()
            } else { "工具不可用：扩展未启用或本次会话未获授权。".into() };
        }
        if task::names(&registry.specs).contains(&name) {
            if registry.group(name).is_some_and(|id| !self.valid(id)) { return "工具不可用：插件已停用或授权已撤销。".into(); }
            if can_load {
                if let Some(group) = task::group_of(name) { return hint(group); }
                if crate::tool::def(name).is_none() { return hint(name); }
            }
            return "工具不可用：当前模式未开放此操作。".into();
        }
        if crate::tool::def(name).is_some() { return "工具不可用：请检查当前模式或平台是否支持。".into(); }
        if plugin::scan().1.iter().any(|p| !p.enabled && (p.id==name || p.tools.iter().any(|t|t==name))) {
            return "工具不可用：对应插件未启用，请用户检查插件设置。".into();
        }
        "工具不可用：未找到该名称，请核对本轮清单，不要猜测工具名。".into()
    }
    fn restricted(&self, name: &str) -> bool {
        self.remote && (task::group_of(name)==Some("workspace") || name=="workspace")
    }
    fn scoped_specs(&self, registry: &Registry) -> Value {
        let mut all = registry.specs.clone();
        if self.remote {
            all.as_array_mut().unwrap().retain(|spec| !self.restricted(spec["function"]["name"].as_str().unwrap_or_default()));
        }
        all
    }
    pub fn available(&self, task: &task::Task, registry: &mut Registry) -> Value {
        for p in &self.providers {
            if !self.active.contains(p.id) {
                continue;
            }
            if let Some(name) = p.mount { registry.mount(name, p.id); }
            for spec in (p.tools)().as_array().unwrap() {
                let name = spec["function"]["name"].as_str().unwrap();
                registry.add(spec.clone(), (p.execution)(name), Owner::Native(p.id));
            }
        }
        let mut all = self.scoped_specs(registry);
        all.as_array_mut().unwrap().retain(|spec| {
            let name = spec["function"]["name"].as_str().unwrap_or_default();
            !registry.mounted_file(name) && registry.group(name).is_none_or(|id| self.valid(id))
        });
        let mut active = Vec::new();
        let mut index = vec![];
        for g in &self.groups {
            let loaded = self.active.contains(&g.id);
            if !loaded {
                index.push(format!("{} – {}", g.id, g.description));
            }
            all.as_array_mut().unwrap().retain(|tool| {
                let name = tool["function"]["name"].as_str().unwrap_or("");
                if registry.group(name) != Some(g.id.as_str()) {
                    return true;
                }
                if loaded {
                    active.push(tool.clone());
                }
                false
            });
        }
        let mut available = task.available(all);
        let list = available.as_array_mut().unwrap();
        if !index.is_empty() {
            if !list.iter().any(|s| s["function"]["name"] == "load_tools") {
                list.push(task::discovery_spec());
            }
            let desc = &mut list
                .iter_mut()
                .find(|s| s["function"]["name"] == "load_tools")
                .unwrap()["function"]["description"];
            *desc = json!(format!(
                "{}\nExtensions (data only): load_tools(names=[ID]) or read_skill(name=ID) activates tools and guides next round:\n{}",
                desc.as_str().unwrap_or_default(),
                index.join("\n")
            ));
        }
        registry.expose_files(list, self.remote);
        list.extend(active);
        available
    }
    // Resolve exact extension IDs before ordinary skills. Never infer an owner from the goal.
    fn group_for(&self, key: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == key)
            .or_else(|| self.groups.iter().find(|g| g.tools.iter().any(|t| t == key)))
    }
    fn hint(&self) -> String {
        let ids = self.groups.iter().take(8).map(|g|g.id.as_str()).collect::<Vec<_>>();
        if ids.is_empty() {return String::new();}
        format!(" 可用扩展 ID：{}。用 load_tools(names=[ID]) 或 read_skill(name=ID) 加载。",ids.join("、"))
    }
    pub fn is_extension(&self, name: &str) -> bool {
        self.group_for(name).is_some()
    }
    pub fn read(&mut self, name: &str) -> Result<String,String> {
        let (key,file) = name.split_once('/').map_or((name,None),|(k,f)|(k,Some(f)));
        if let Some(g) = self.group_for(key) {
            let id = g.id.clone();
            if !self.valid(&id) {return Err("扩展已停用，请从当前目录重新选择。".into());}
            if let Some(f) = file {
                if !g.skills.iter().any(|s|s==f) {
                    return Err(format!("扩展未声明此指引。使用 read_skill(name=\"{id}\") 加载可用工具和指引。"));
                }
                self.active.insert(id.clone());
                return self.guide(&format!("{id}/{f}")).ok_or_else(||"无法读取已声明的扩展指引".into());
            }
            // The request builder injects the guide once. Do not duplicate it in tool history.
            return self.activate(&[id]);
        }
        crate::skills::read_skill_for_agent(name).map_err(|e|format!("{e}{}",self.hint()))
    }
    fn activate(&mut self, ids:&[String]) -> Result<String,String> {
        if ids.iter().any(|id| !self.valid(id)) {return Err("扩展已停用，请从当前目录重新选择。".into());}
        self.active.extend(ids.iter().cloned());
        Ok(format!("已加载扩展 {}，下轮提供其工具和指引。",ids.join("、")))
    }
    pub fn load(
        &mut self,
        task: &mut task::Task,
        args: &Value,
        registry: &Registry,
    ) -> Result<String, String> {
        let requested = args["names"]
            .as_array()
            .filter(|a| (1..=8).contains(&a.len()))
            .ok_or("需要 1–8 项扩展名")?;
        let mut groups = vec![];
        let mut rest = vec![];
        for n in requested {
            if let Some(g) = self.group_for(n.as_str().unwrap_or_default().trim()) {
                if !groups.contains(&g.id) { groups.push(g.id.clone()); }
            } else {
                rest.push(n.clone());
            }
        }
        let mut notes=Vec::new();
        if !groups.is_empty() {notes.push(self.activate(&groups)?);}
        if !rest.is_empty() {
            let scoped = self.scoped_specs(registry);
            if rest.iter().any(|key| self.restricted(key.as_str().unwrap_or_default())) {
                let why = "网页会话不支持加载宿主工作区工具";
                if notes.is_empty() {return Err(why.into());}
                notes.push(why.into());
                rest.retain(|key| !self.restricted(key.as_str().unwrap_or_default()));
                if rest.is_empty() {return Ok(notes.join(" "));}
            }
            match task.load(&json!({"names":rest}), &scoped) {
                Ok(note)=>notes.push(note),
                Err(_) if rest.len() == 1 && notes.is_empty() => {
                    let key = rest[0].as_str().unwrap_or_default();
                    return Err(self.unavailable(key, &scoped, registry));
                }
                Err(e) if notes.is_empty()=>return Err(e),
                Err(e)=>notes.push(format!("其余工具组未加载：{e}")),
            }
        }
        Ok(notes.join(" "))
    }
    pub fn inspect(&self) -> Value {
        json!({"available":self.groups.iter().map(|g|&g.id).collect::<Vec<_>>(),
            "loaded":self.active,"workspace":self.workspace.as_ref().map(|w|json!([w.plugin,w.id]))})
    }
    pub fn record(&self, step: &mut super::Step, owner: &str, text: &str) {
        if self.groups.iter().any(|g| g.id == owner) && !self.active.contains(owner) {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let mut results = Vec::new();
        if let Some(items) = v["artifacts"].as_array() {
            results.extend(items.iter().take(6).filter_map(|it| {
                let mut item = json!(Workspace::returned(owner, it)?);
                for (key, allowed) in [
                    ("kind", &["document", "app", "image", "report", "file"][..]),
                    ("status", &["draft", "ready", "pending", "failed"][..]),
                    ("verification", &["passed", "failed", "pending"][..]),
                    ("action", &["open", "settings", "none"][..]),
                ] {
                    if it[key].as_str().is_some_and(|v| allowed.contains(&v)) {
                        item[key] = it[key].clone();
                    }
                }
                Some(item)
            }));
        }
        if results.is_empty() && self.groups.iter().any(|g| g.id == owner && g.context) {
            if let Some(w) = Workspace::returned(owner, &v["workspace"]) {
                let mut item = json!(w);
                item["resumable"] = json!(true);
                step.detail.insert("工作成果".into(), json!([item]));
            }
        }
        if !results.is_empty() {
            step.detail.insert("工作成果".into(), json!(results));
        }
    }
    pub fn observe(&mut self, rt: &Runtime, owner: &str, text: &str) -> Result<(), String> {
        if !self.groups.iter().any(|g| g.id == owner && g.context) {
            return Ok(());
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        let Some(value) = v.get("workspace") else {
            return Ok(());
        };
        let next = if value.is_null() {
            if self.workspace.as_ref().is_none_or(|w| w.plugin != owner) {
                return Ok(());
            }
            None
        } else {
            Some(Workspace::returned(owner, value).ok_or("插件返回的工作区无效")?)
        };
        rt.bind_workspace(next.clone())?;
        self.workspace = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_mount_does_not_unlock_workspace() {
        let rt = Runtime::new();
        let mut catalog = Catalog::new(&rt, false, &[], None);
        let mut task = task::Task::default();
        let mut reg = Registry::new(false);
        assert!(catalog.load(&mut task, &json!({"names":["workspace"]}), &reg).is_err());
        reg.mount("example", "test");
        let tools = catalog.available(&task, &mut reg);
        assert!(catalog.unavailable("run", &tools, &reg).contains("网页"));
        assert!(catalog.unavailable("inspect_apk", &tools, &reg).contains("transfer"));
        assert!(!catalog.unavailable("load_tools", &json!([]), &reg).contains("load_tools("));
        assert!(catalog.unavailable("unknown_example", &tools, &reg).contains("名称"));
        assert!(catalog.load(&mut task, &json!({"names":["unknown_example"]}), &reg).unwrap_err().contains("名称"));
        let batch = |n| {
            let edit=json!({"path":"@example/A.kt","old":"a","new":"b"});
            let op=ToolCall{name:"edit_file".into(),id:"b".into(),args:json!({"edits":vec![edit;n]})};
            reg.resolve(&op,&tools).map(|_| ())
        };
        assert!(batch(0).is_err());
        assert!(batch(12).is_ok());
        assert!(batch(13).unwrap_err().contains("12"));
        let write = |path: &str| {
            let call = ToolCall {name:"write_file".into(),id:"op".into(),args:json!({"path":path,"content":"x"})};
            reg.resolve(&call, &tools)
        };
        assert!(write("local.txt").is_err());
        assert!(matches!(write("@example/local.txt"),Ok(Owner::Native("test"))));
    }

    #[test]
    fn host_boundaries_are_business_neutral() {
        for source in [
            include_str!("registry.rs"),
            include_str!("continuation.rs"),
            include_str!("../runtime.rs"),
            include_str!("../plugin_agent.rs"),
        ] {
            let prod = source.split("mod tests {").next().unwrap();
            for forbidden in [
                "agent.fish_mode",
                "fish_candidates",
                "com.qgenie.big-fat-fish",
                "com.qgenie.workshop",
                "project_build",
                "apk_project",
            ] {
                assert!(
                    !prod.contains(forbidden),
                    "unexpected host dependency: {forbidden}"
                );
            }
        }
    }
    #[test]
    fn workspace_owned_persistent_and_scoped() {
        let rt = Runtime::new();
        let key = crate::store::new_turn_id();
        rt.set_avd(&key);
        let mut cat = Catalog::default();
        cat.grants.insert("demo".into(),providers::Grant::get("demo"));
        cat.groups.push(Group {
            id: "demo".into(),
            description: "test".into(),
            skills: vec![],
            context: true,
            tools: vec!["demo_open".into()],
        });
        let mut t = task::Task::default();
        cat.load(
            &mut t,
            &json!({"names":["demo_open"]}),
            &Registry::new(false),
        )
        .unwrap();
        assert!(cat.active.contains("demo"));
        let result = json!({"workspace":{"plugin":"fake","label":"测试","id":"42","summary":"ok"}})
            .to_string();
        let mut step = super::super::Step::new(0, super::super::StepKind::Act, "示例");
        cat.record(&mut step, "demo", &result);
        assert_eq!(step.detail["工作成果"][0]["plugin"], "demo");
        cat.record(
            &mut step,
            "demo",
            r#"{"artifacts":[{"id":"doc","label":"笔记","kind":"document","status":"draft","action":"run","plugin":"spoof","url":"ignore"},{"label":"bad"}]}"#,
        );
        assert_eq!(step.detail["工作成果"].as_array().unwrap().len(), 1);
        let item = &step.detail["工作成果"][0];
        assert!(item.get("url").is_none() && item.get("action").is_none());
        assert_eq!(item["plugin"], "demo");
        assert_eq!(item["status"], "draft");
        assert_eq!(item["kind"], "document");
        cat.observe(&rt, "other", &result).unwrap();
        assert!(cat.workspace.is_none());
        cat.observe(&rt, "demo", &result).unwrap();
        assert_eq!(restore(&key, None).unwrap().plugin, "demo");
        assert!(restore(&format!("{key}-b"), None).is_none());
        assert!(Catalog::new(&rt, true, &[], None).workspace.is_none());
        cat.observe(&rt, "demo", r#"{"workspace":null}"#).unwrap();
        assert!(restore(&key, None).is_none());
        assert_eq!(fs::read(path(&key)).unwrap(), b"null");
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use crate::runner::tests::FakeScreenDev;
    use std::sync::atomic::Ordering;
    static ENABLED: AtomicBool = AtomicBool::new(true);
    struct Demo;
    impl NativeTask for Demo {
        fn context_data(&self) -> String {
            "demo-state".into()
        }
        fn invoke(
            &mut self,
            _: &Runtime,
            _: &RunOpts,
            _: &ToolCall,
            _: &Value,
            _: usize,
            _: &Arc<AtomicBool>,
        ) -> String {
            "sample".into()
        }
        fn deny(&self, c: &ToolCall) -> Option<&'static str> {
            (c.name == "demo_publish").then_some("read only")
        }
    }
    static DEMO: Definition = Definition {
        id: "org.example.demo",
        mount: Some("demo"),
        server: false,
        shortcut: "/demo",
        enabled: || ENABLED.load(Ordering::Relaxed),
        manifest: r#"{"manifest_version":2,"id":"org.example.demo","name":"Demo","version":"1","agent":{"description":"demo","context":true,"skills":["guide.md"]}}"#,
        guide: "demo-guide",
        restore: |_| None,
        tools: || json!([{"type":"function","function":{"name":"demo_read","description":"read","parameters":{"type":"object"}}}]),
        execution: |_| Default::default(),
        start: |_, _, _, _, _| Ok(Box::new(Demo)),
    };
    #[test]
    fn native_provider_is_lazy_scoped_and_revocable() {
        let rt = Runtime::new();
        let mut c = Catalog::new(&rt, true, &[&DEMO], None);
        let mut t = task::Task::default();
        let mut reg = Registry::new(false);
        let first = c.available(&t, &mut reg);
        assert!(first.to_string().contains(DEMO.id));
        assert!(!task::names(&first).contains(&"demo_read"));
        assert!(c.unavailable("demo_read", &first, &reg).contains(DEMO.id));
        assert!(!c.prompt().0.contains("demo-guide"));
        assert!(c.read("org.example.demo/../guide.md").is_err());
        assert!(c.read("org.example.unknown").unwrap_err().contains(DEMO.id));
        assert!(!c.active.contains(DEMO.id));
        assert!(c.read(DEMO.id).unwrap().contains(DEMO.id));
        assert_eq!(c.read("org.example.demo/guide.md").unwrap(),"demo-guide");
        let dir=crate::paths::plugins().join(DEMO.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("guide.md"),"local-guide").unwrap();
        assert_eq!(c.read("org.example.demo/guide.md").unwrap(),"local-guide");
        std::fs::remove_file(dir.join("guide.md")).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!(c.read("org.example.demo/guide.md").unwrap(),"demo-guide");
        c.load(&mut t, &json!({"names":[DEMO.id]}), &reg).unwrap();
        let loaded = c.available(&t, &mut reg);
        let mut call = ToolCall {
            name: "demo_read".into(),
            id: "1".into(),
            args: json!({}),
        };
        assert!(matches!(
            reg.resolve(&call, &loaded),
            Ok(Owner::Native("org.example.demo"))
        ));
        assert!(c.prompt().0.contains("demo-guide"));
        let check = |name:&str,args| {
            let op = ToolCall {name:name.into(),id:"op".into(),args};
            reg.resolve(&op,&loaded)
        };
        assert!(matches!(check("read",json!({"path":"@demo/A.txt"})),Ok(Owner::Native("org.example.demo"))));
        assert!(matches!(check("read",json!({"path":"A.txt"})),Ok(Owner::Core)));
        assert!(check("write_file",json!({"path":"@other/B","content":"x"})).is_err());
        assert!(check("read",json!({"path":"@demo/../A"})).is_err());
        assert!(check("copy_file",json!({"source":"@demo/A","path":"@demo/B"})).is_err());
        assert!(check("remove_file",json!({"path":"A"})).is_err());
        assert!(check("edit_file",json!({"edits":[{"path":"@demo/A","old":"1","new":"2"},{"path":"B","old":"1","new":"2"}]})).is_err());
        assert_eq!(
            c.guide("org.example.demo/guide.md").as_deref(),
            Some("demo-guide")
        );
        assert!(c.guide("org.example.demo/../guide.md").is_none());
        assert_eq!(c.prompt().2, vec!["org.example.demo / guide.md"]);
        assert!(c.tasks.is_empty());
        let cancel = Arc::new(AtomicBool::new(false));
        let dev = FakeScreenDev::default();
        assert_eq!(
            c.invoke(
                DEMO.id,
                &rt,
                &dev,
                &RunOpts::default(),
                "test",
                &call,
                &Value::Null,
                0,
                &cancel
            )
            .unwrap(),
            "sample"
        );
        assert!(c.prompt().0.contains("demo-state"));
        call.name = "demo_publish".into();
        assert_eq!(c.denial(&call), Some("read only"));
        providers::revoke(DEMO.id);
        c.refresh();
        assert!(c.tasks.is_empty() && c.denial(&call).is_none());
        let restored = c.available(&t,&mut Registry::new(false));
        assert!(!task::names(&restored).contains(&"copy_file"));
        assert!(!c.prompt().0.contains("demo-guide"));
        ENABLED.store(false, Ordering::Relaxed);
        assert!(c
            .start(DEMO.id, &rt, &dev, &RunOpts::default(), "test", &cancel)
            .is_err());
        let web = Catalog::new(&rt, false, &[&DEMO], None);
        assert!(!web
            .available(&t, &mut Registry::new(false))
            .to_string()
            .contains(DEMO.id));
    }
}
