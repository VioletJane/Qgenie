//! Host-owned engineering capabilities for the main Agent.
use super::{Definition, NativeTask, PartialText, Workspace};
use crate::plugin::WORKSHOP;
use crate::runner::{Device, RunOpts, Runtime, Step, StepKind, StepState, ToolCall, Turn};
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc};
mod files;
mod index;
mod project;
use crate::downloads::android::developer::app::{compile, Outcome};

use project::Project;
use serde_json::json;
use std::time::{Duration, Instant};

pub(super) fn private_entry(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("apk-") else {return false};
    rest.starts_with("draft-") || (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}
pub(super) const PROVIDER: Definition = Definition {
    id: WORKSHOP,
    mount: Some("android"),
    server: true,
    shortcut: "/apk",
    manifest: include_str!("../../templates/examples/workshop/manifest.json"),
    guide: include_str!("../../templates/examples/workshop/SKILL.md"),
    enabled: crate::plugin::workshop_enabled,
    tools: tool,
    execution,
    start: |rt, dev, settings, goal, cancel| {
        Ok(Box::new(Workshop::start(rt, dev, settings, goal, cancel)?))
    },
    restore: legacy_turn,
};

fn requested(goal: &str) -> bool {
    super::shortcut(goal).is_some_and(|p| p.id == WORKSHOP)
}
pub(crate) fn validate_request(
    goal: &str,
    desktop: bool,
    base: Option<&str>,
    image: Option<&str>,
    files: bool,
) -> Result<(), String> {
    let explicit = requested(goal);
    if !explicit && base.is_none() && image.is_none() {
        return Ok(());
    }
    if !desktop && (!super::server_builds() || base.is_some() || image.is_some()) {
        return Err("此服务未开放该工程操作".into());
    }
    if !(PROVIDER.enabled)() {
        return Err("请先启用应用工坊".into());
    }
    if let Some(image) = image {
        if image.len() > 2_500_000
            || !image.starts_with("data:image/png;base64,iVBORw0KGgo")
            || !image[22..]
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c))
        {
            return Err("参考图无效或过大".into());
        }
    }
    if !explicit && base.is_some() {
        return Err("只能在生成 APK 时选择原工程".into());
    }
    if explicit {
        if files {
            return Err("生成 APK 仅支持文字需求".into());
        }
        crate::downloads::android::developer::app::ready()?;
    }
    Ok(())
}
pub(crate) fn legacy_status(status: &str) -> Option<&'static str> {
    match status {
        "apk_pending" => Some("partial"),
        "apk_review" => Some("review"),
        _ => None,
    }
}
pub(crate) fn legacy_stats(data: &Value) -> Option<(&'static str, &Value)> {
    let v = data.get(WORKSHOP).unwrap_or(data);
    v["apk_project"].is_object().then_some(("apk_stats", v))
}
pub(crate) fn legacy_workspace(id: &str) -> Result<Workspace, String> {
    let base = crate::workshop::metadata(id)?;
    let state = match &base.resume {
        Some(d) if !d.errors.is_empty() => "待修复",
        Some(_) => "草稿 · 待构建",
        None => "已构建",
    };
    let summary = format!(
        "{} · {} 个文件 · {state}",
        if base.compose { "Compose" } else { "View" },
        base.files.len() + base.assets.len()
    );
    Ok(Workspace {
        plugin: WORKSHOP.into(),
        id: id.into(),
        label: base.label,
        summary,
    })
}

const PROJECT_LINKS: [(&str, &str); 2] = [
    ("[定位开发草稿](workspace://apk-", ".json)"),
    ("[定位 APK](workspace://apk-", "/app-debug.apk)"),
];

fn legacy_turn(t: &Turn) -> Option<Workspace> {
    if !t.detail.iter().any(|s| {
        s.detail
            .get("扩展状态")
            .or_else(|| s.detail.get("Token 统计"))
            .is_some_and(|v| legacy_stats(v).is_some())
    }) {
        return None;
    }
    let reply = if t.attachments.is_empty() {
        t.reply.as_deref()?
    } else {
        &t.attachments
    };
    PROJECT_LINKS.iter().find_map(|&(prefix, end)| {
        let (id, _) = reply.rsplit_once(prefix)?.1.split_once(end)?;
        legacy_workspace(id).ok()
    })
}

pub(super) fn tool() -> serde_json::Value {
    let string = json!({"type":"string"});
    let action = |name: &str,
                  description: &str,
                  properties: serde_json::Value,
                  required: &[&str]| json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}});
    json!([
        action("project_list","按名称、包名、ID 或草稿需求查找本机作品，每页 30 项",json!({"query":string,"offset":{"type":"integer","minimum":0}}),&[]),
        action("project_open","按 ID 打开，new 创建空工程。已返回文件索引，无需再列目录。仅本次任务有效。",json!({"id":string,"template":{"type":"string","enum":["compose","view"]}}),&["id"]),
        {"type":"function","function":{"name":"project_build","description":"只编译和验签。成功返回已验签的 APK 引用、版本和权限，可直接交付。失败返回编译诊断。",
        "parameters":{"type":"object","properties":{
          "label":{"type":"string","description":"应用名，最多32字，已有工程可省略"},
          "summary":{"type":"string","description":"版本简述"},
          "icon":{"type":"string","enum":["timer","wallet","notes","chart","play","heart","leaf","check","star","layers"]},
          "color":{"type":"string","description":"与界面搭配的图标背景色 #RRGGBB"},
          "save_only":{"type":"boolean","description":"用户要求只生成、不安装或稍后手动安装时为 true"},
          "code":{"type":"string","description":"仅空工程可附带完整 MainActivity.kt，其余省略"}
        },"required":[],"additionalProperties":false}}}])
}

fn save_only(request: &str) -> bool {
    let s = request.to_lowercase().replace(char::is_whitespace, "");
    [
        "--no-install",
        "仅生成",
        "只生成",
        "只需生成",
        "只要apk",
        "只打包",
        "仅打包",
        "不要装",
        "别装",
        "不装",
        "不安装",
        "不要安装",
        "不用安装",
        "不需要安装",
        "无需安装",
        "别安装",
        "不自动安装",
        "不要自动安装",
        "先别安装",
        "不必安装",
        "不要帮我安装",
        "只需要生成",
        "只要生成",
        "只保存",
        "仅保存",
        "仅导出",
        "手动安装",
        "稍后安装",
        "donotinstall",
        "don'tinstall",
        "withoutinstall",
    ]
    .iter()
    .any(|k| s.contains(k))
}

pub(super) fn execution(name: &str) -> crate::plugin::Execution {
    use crate::plugin::Execution;
    match name {
        "project_build" => Execution::text("code", &["label"]),
        _ => Execution::default(),
    }
}
pub(super) struct Workshop {
    grant: super::Grant,
    tree: Option<files::Tree>,
    verify: bool,
    deadline: Instant,
    project: Option<Project>,
    base: Option<String>,
    origin: String,
    only: bool,
    dirty: bool,
    version: Option<String>,
    pub installed: bool,
    permission_declined:bool,
}
impl Workshop {
    pub fn start(
        rt: &Runtime,
        dev: &dyn Device,
        settings: &RunOpts,
        goal: &str,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let explicit = requested(goal);
        let raw = if explicit {
            goal.trim_start()[4..].trim()
        } else {
            goal
        };
        let raw = raw.strip_prefix("--verify ").unwrap_or(raw);
        let request = raw.strip_prefix("--compose ").unwrap_or(raw);
        if request.is_empty() {
            return Err("请输入应用需求".into());
        }
        let linked = if explicit {
            settings.initial_workspace.clone()
        } else {
            rt.workspace
                .lock()
                .unwrap()
                .as_ref()
                .filter(|w| w.plugin == crate::plugin::WORKSHOP)
                .map(|w| w.id.clone())
        };
        if settings.desktop {
            crate::runner::authorize_host(rt,dev,settings,goal,cancel,"使用应用工坊","本次任务可读取本机应用工程、打包工作区资源、修改草稿和编译，源码可能发送给当前模型。安装按设备权限另行处理。")?;
        } else {
            crate::runner::confirm_operation(rt, 0, "device_mutate",
                "允许本次任务读取服务器应用工程、修改草稿和编译？源码可能发送给当前模型。".into(),
                "使用应用工坊".into(), settings.step_timeout_secs, cancel, false)?;
        }
        let mut w = Self {
            grant: super::Grant::get(WORKSHOP),
            tree: None,
            verify: explicit && goal.split_whitespace().nth(1) == Some("--verify"),
            deadline: Instant::now() + Duration::from_secs(7200),
            project: None,
            base: None,
            origin: request.to_string(),
            only: save_only(request),
            dirty: false,
            version: None,
            installed: false,
            permission_declined:false,
        };
        if let Some(id) = linked {
            if let Err(error) = w.open(&id, false) {
                if explicit {
                    return Err(error);
                }
                // A removed version must not prevent listing or opening a different project.
                rt.bind_workspace(None)?;
            }
        } else if explicit {
            w.open("new", raw.starts_with("--compose "))?;
        }
        Ok(w)
    }
    fn open(&mut self, id: &str, compose: bool) -> Result<String, String> {
        if self.dirty && self.id() == Some(id) {
            return Ok(self.context());
        }
        let base = if id == "new" {
            None
        } else {
            Some(crate::workshop::base(id)?)
        };
        let mut p = Project::new(base.as_ref());
        if base.is_none() {
            p.compose = compose;
        }
        let resume = base.as_ref().and_then(|b| b.resume.as_ref());
        if resume.is_none() && base.is_some(){p.parent=Some(id.to_owned());}
        let original = resume
            .map(|d| d.progress.request.clone())
            .or_else(|| {
                base.as_ref()?;
                crate::workshop::memory(id).ok()?["version"]["request"]
                    .as_str()
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        p.request = if original.is_empty() {
            if base.is_none(){self.origin.clone()}else{String::new()}
        } else {
            original
        };
        p.only = self.only || resume.is_some_and(|d| d.progress.only);
        self.tree = Some(files::Tree::create(&p,None)?);
        self.dirty = false;
        self.base = base.map(|_| id.to_owned());
        self.project = Some(p);
        self.version = None;
        self.installed = false;
        Ok(self.context())
    }
    fn overview(&self, ctx: &str, filter: Option<&str>) -> Result<String, String> {
        let Some(p) = &self.project else {
            return Ok(ctx.to_owned());
        };
        if filter.is_some_and(|f| !p.files.contains_key(f)) {
            return Err("文件不存在，请用 list_files 查看全部文件".into());
        }
        let mut data: serde_json::Value = serde_json::from_str(ctx).map_err(|e| e.to_string())?;
        if filter.is_none(){
            data["available_dependencies"]=serde_json::json!(crate::downloads::android::developer::catalog::aliases()?);
            if let Some(note)=p.files.get("PROJECT.md"){
                data["note_preview"]=json!(note.chars().take(480).collect::<String>());
            }
        }
        data["assets"] = json!(p.assets);
        data["index"] = p.overview(filter);
        Ok(data.to_string())
    }
    pub fn context(&self) -> String {
        let Some(p) = &self.project else {
            return "No project open. Use project_list and project_open for existing work or project_open(id=new) for a new project.".into();
        };
        json!({"mount":"@android","source_dir":"@android/src/main/java/","assets_dir":"@android/src/main/assets/","id":self.base,"package":p.package,"label":p.label,"template":if p.compose{"compose"}else{"view"},
        "request_file":"@android/REQUEST.md","parent_version":p.parent,
        "project_note":p.files.contains_key("PROJECT.md").then_some("@android/PROJECT.md"),
        "original_goal":p.request.chars().take(1200).collect::<String>(),"save_only":p.only,"state":p.snapshot(),
        "diagnostics":p.errors.chars().take(900).collect::<String>()}).to_string()
    }
    pub fn observe_install(&mut self, file: &str) {
        self.installed |= self
            .version
            .as_ref()
            .is_some_and(|id| crate::host::workspace_relative(file) == format!("apk-{id}/app-debug.apk"));
    }
    pub fn save_only(&self) -> bool {
        self.only || self.project.as_ref().is_some_and(|p| p.only)
    }
    pub fn stats(&self, stats: &mut serde_json::Value, settings: &RunOpts) {
        if let Some(p) = &self.project {
            let mut snapshot = p.snapshot();
            snapshot["version"] = json!(self.version);
            snapshot["installed"] = json!(self.installed);
            snapshot["dirty"] = json!(self.dirty);
            stats["apk_project"] = snapshot;
            stats["apk_base"] = json!(self.base);
            stats["apk_model"] = json!(settings.model_id);
        }
    }
    fn bind(&self, rt: &Runtime) -> Result<(), String> {
        if let Some(id) = self.id() {
            rt.bind_workspace(Some(legacy_workspace(id)?))?;
        }
        Ok(())
    }
    fn id(&self) -> Option<&str> {
        if self.dirty {
            self.project.as_ref()?.saved_id()
        } else {
            self.version.as_deref()
        }
    }
    pub fn finish(&mut self, rt: &Runtime, dev: bool, pending: Option<PartialText<'_>>) -> String {
        if let Some(p) = &mut self.project {
            if pending.is_some_and(|part| save_partial(part, p)) {
                self.dirty = true;
            }
        }
        let mut links = String::new();
        if let Some(id) = &self.version {
            links = format!("\n\n[定位 APK](workspace://apk-{id}/app-debug.apk)");
            if dev {
                links.push_str(&format!(" · [源码工程](workspace://apk-{id}) · [构建日志](workspace://apk-{id}/build.log)"));
            }
        }
        if self.dirty {
            if let Some(p) = &self.project {
                links += &p.finish(false);
            }
        }
        if let Err(e) = self.bind(rt) {
            links.push_str(&format!("\n{e}"));
        }
        links
    }
    fn execute(
        &mut self,
        call: &ToolCall,
        plan: &serde_json::Value,
        rt: &Runtime,
        index: usize,
        round:usize, timeout:u64,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(String, String), String> {
        let args = &call.args;
        let name = call.name.as_str();
        if name == "project_list" {
            return Ok((
                "查看工程列表".into(),
                crate::workshop::inventory(args)?.to_string(),
            ));
        }
        if name == "project_open" {
            let id = args["id"].as_str().ok_or("请提供 ID 或 new")?;
            let ctx = self.open(id, args["template"] == "compose")?;
            return Ok(("打开工程".into(), self.overview(&ctx, None)?));
        }
        let translated;
        let args = if name == "project_build" { args } else {
            translated = files::args(name,args)?;
            &translated
        };
        if name == "list_files" {
            if let Some(prefix) = args["folder"].as_str() {
                let p = self.project.as_ref().ok_or("请先打开工程")?;
                return Ok(("查看工程目录".into(),p.overview(Some(prefix)).to_string()));
            }
            if let Some(prefix) = args["prefix"].as_str() {
                let p = self.project.as_ref().ok_or("请先打开工程")?;
                let items = p.assets.iter().filter(|(k,_)|k.starts_with(&format!("{prefix}/")) || *k == prefix).collect::<std::collections::BTreeMap<_,_>>();
                return Ok(("查看工程资源".into(),json!(items).to_string()));
            }
            return Ok((
                "查看工程文件".into(),
                self.overview("{}", args["file"].as_str())?,
            ));
        }
        let p = self
            .project
            .as_mut()
            .ok_or("尚未打开工程，请先 project_open")?;
        p.files = self.tree.as_ref().ok_or("工程未挂载")?.sources(p)?;
        if name == "read" {
            return Ok(("读取工程文件".into(), p.read(args)?));
        }
        if name == "search_files" {
            let title = p.search(args)?;
            return Ok((title, p.feedback.clone()));
        }
        if !plan.is_null() {
            p.sync_plan(plan);
        }
        if name != "project_build" {
            let mut next = p.clone();
            let asset = args["target"].is_string();
            let note = if asset {
                crate::workshop::assets::change(&mut next.assets,args,&crate::host::work_dir()?)?
            } else if name == "remove_file" {
                let key = args["file"].as_str().ok_or("缺少文件")?;
                if key=="MainActivity.kt" {return Err("入口文件只能编辑".into());}
                next.files.remove(key).ok_or("找不到文件")?;
                next.errors.clear();
                format!("已移除 {key}")
            } else if name == "edit_file" && args.get("edits").is_some() {
                if ["file", "old", "code", "symbol", "start"]
                    .iter()
                    .any(|key| args.get(*key).is_some())
                {
                    return Err("批量修改请将定位参数放入各条 edits 中".into());
                }
                next.patch(args)?
            } else {
                next.act(name, args)?
            };
            let tree = files::Tree::create(&next,if asset {None} else {self.tree.as_ref()})?;
            let _guard = self.grant.enter()?;
            next.save(asset.then_some(&p.assets))?;
            self.tree = Some(tree);
            *p = next;
            self.dirty = true;
            let mut response = json!({"change":note,"draft":p.saved_id()});
            if let Some(asset) = args["target"].as_str().and_then(|t|p.assets.get(t)) {
                response["resource"] = json!(asset);
            }
            return Ok((note, response.to_string()));
        }
        let config=crate::downloads::android::developer::app::config::parse(p.files.get("app.json").map(String::as_str).unwrap_or("{}"))?;
        let label=config.name.as_deref().or_else(||args["label"].as_str()).unwrap_or(&p.label).trim().to_owned();
        if label.is_empty() || label.chars().count() > 32 {
            return Err("需要 1–32 字的应用名".into());
        }
        if self.permission_declined{return Err("本次任务的权限请求未通过，已停止构建。".into());}
        let mut next = p.clone();
        next.prepare(args)?;
        if next.package.is_empty(){
            next.package=format!("dev.qgenie.a{}",crate::store::new_turn_id().replace('-', ""));
        }
        let tree = files::Tree::create(&next,self.tree.as_ref())?;
        next.files = tree.sources(&next)?;
        next.only |= args["save_only"] == true;
        next.label = label.clone();
        {
            let _guard = self.grant.enter()?;
            next.checkpoint()?;
            self.tree = Some(tree);
            *p = next;
        }
        self.dirty = true;
        let mut build = args.clone();
        build["compose"] = json!(p.compose);
        build["version"]=json!({"request":p.request,"parent":p.parent,"status":"编译与验签通过",
            "summary":args["summary"].as_str().unwrap_or("").chars().take(320).collect::<String>()});
        p.builds += 1;
        rt.patch_at(index, |s| s.title = "正在编译 APK".into());
        match compile(
            &label,
            &p.files,
            &p.assets,
            (!p.package.is_empty()).then_some(p.package.as_str()),
            self.deadline,
            &build,
            |extra|crate::runner::confirm_operation(rt,round,"device_mutate",
                format!("「{label}」将新增以下权限（含依赖引入）。允许保存此安装包？运行时授权仍由 Android 确认。"),
                extra.iter().map(|p|match p.as_str(){
                    "android.permission.INTERNET"=>"访问网络",
                    "android.permission.POST_NOTIFICATIONS"=>"发送通知",
                    "android.permission.CAMERA"=>"使用摄像头",
                    "android.permission.RECORD_AUDIO"=>"使用麦克风",
                    "android.permission.VIBRATE"=>"振动",
                    "android.permission.SCHEDULE_EXACT_ALARM"=>"安排精确定时提醒",
                    "android.permission.ACCESS_NETWORK_STATE"=>"查看网络状态",
                    "android.permission.WAKE_LOCK"=>"保持设备唤醒",
                    _=>p.as_str()
                }).collect::<Vec<_>>().join("\n"),timeout,cancel,false).inspect_err(|_|self.permission_declined=true),
            || rt.patch_at(index, |s| s.title = "正在验证 APK 文件与签名".into()),
            cancel,
            &self.grant,
        )? {
            Outcome::Fix(e) => {
                let _guard = self.grant.enter()?;
                p.errors = e;
                p.error_context();
                p.checkpoint()?;
                Err(format!("{}\n{}", p.errors, p.feedback))
            }
            Outcome::Built(dir) => {
                let _guard = self.grant.enter()?;
                let id = dir.strip_prefix("apk-").ok_or("无效的构建产物")?.to_owned();
                self.installed = false;
                p.errors.clear();
                p.feedback.clear();
                p.finish(true);
                p.detach();
                self.dirty = false;
                self.version = Some(id.clone());
                self.base = Some(id.clone());
                p.parent=Some(id.clone());
                Ok(("编译与验签通过".into(), json!({
                    "built":true, "signed":true, "installed":false, "save_only":p.only,
                    "file":format!("workspace://{dir}/app-debug.apk"),
                    "source":format!("workspace://{dir}"),
                    "package":p.package, "id":id, "version":crate::workshop::build_version(&id),
                    "verified_assets":p.assets.len(),
                    "actions":if p.only { &["inspect_apk"][..] } else { &["inspect_apk","install_apk"][..] }
                }).to_string()))
            }
        }
    }
    pub fn handle(
        &mut self,
        rt: &Runtime,
        settings: &RunOpts,
        call: &ToolCall,
        plan: &serde_json::Value,
        round: usize,
        cancel: &Arc<AtomicBool>,
    ) -> String {
        let index = rt.push_indexed(Step::new(round, StepKind::Act, "处理工程"));
        let start = Instant::now();
        let result = self.execute(call, plan, rt, index, round,settings.step_timeout_secs,cancel);
        let binding = self.grant.enter().and_then(|_guard| self.bind(rt));
        rt.patch_at(index, |step| {
            step.ms = Some(start.elapsed().as_millis() as u64);
            step.status = if result.is_ok() {
                StepState::Done
            } else {
                StepState::Failed
            };
            step.title = result
                .as_ref()
                .map(|v| {
                    if !settings.dev_mode && v.0.contains(".kt") {
                        "已修改应用代码".into()
                    } else {
                        v.0.clone()
                    }
                })
                .unwrap_or_else(|_| "工程操作未完成".into());
            if settings.dev_mode {
                step.detail
                    .insert("构建诊断 · 工具".into(), json!(call.name));
                if let Err(e) = &result {
                    step.detail
                        .insert("构建诊断".into(), json!(e.lines().next()));
                }
            }
            if matches!(
                call.name.as_str(),
                "edit_file" | "write_file" | "project_build" | "copy_file" | "remove_file"
            ) {
                if let (Some(id), Some(p)) = (self.id(), &self.project) {
                    let (status, state) = if self.dirty {
                        ("draft", "开发草稿")
                    } else {
                        ("ready", "已签名 APK")
                    };
                    step.detail.insert(
                        "工作成果".into(),
                        json!([{
                            "plugin":crate::plugin::WORKSHOP,"group":"current","id":id,
                            "kind":"app","status":status,"action":"open",
                            "label":if p.label.is_empty(){"Android 应用"}else{&p.label},
                            "summary":format!("{state} · {} 个文件",p.files.len()+p.assets.len())
                        }]),
                    );
                }
            }
        });
        let mut out = result
            .map(|(_, v)| v)
            .unwrap_or_else(|e| json!({"error":e}).to_string());
        if let Err(e) = binding {
            out.push_str(&format!("\n{e}"));
        }
        out
    }
}

// Never apply an incomplete replacement to an existing file.
fn save_partial(pending: PartialText<'_>, project: &mut Project) -> bool {
    if pending.text.is_empty() {
        return false;
    }
    let file = match pending.tool {
        "project_build" if !project.files.keys().any(|k|k.ends_with(".kt")) => "MainActivity.kt",
        "write_file" => pending.fields["path"].as_str().and_then(|s|files::source(s).ok()).unwrap_or(""),
        _ => return false,
    };
    if project
        .act("write_file", &json!({"file":file,"code":pending.text}))
        .is_err()
    {
        return false;
    }
    project.only |= pending.fields["save_only"] == true;
    project.errors = format!(
        "{file}:{}: 输出中断，读取文件末尾并用 edit_file 补齐剩余代码。",
        pending.text.lines().count()
    );
    project.checkpoint().is_ok()
}

impl NativeTask for Workshop {
    fn grant(&mut self, grant: super::Grant) { self.grant = grant; }
    fn context_data(&self) -> String {
        let intent = if self.verify {
            "用户要求在当前设备安装、启动并实际验收。\n"
        } else {
            ""
        };
        format!("{intent}Project data: {}", self.context())
    }
    fn invoke(
        &mut self,
        rt: &Runtime,
        settings: &RunOpts,
        call: &ToolCall,
        plan: &Value,
        round: usize,
        cancel: &Arc<AtomicBool>,
    ) -> String {
        self.handle(rt, settings, call, plan, round, cancel)
    }
    fn deny(&self, call: &ToolCall) -> Option<&'static str> {
        if self.permission_declined && matches!(call.name.as_str(),"project_build"|"install_apk"){return Some("新增权限未获批准，已停止构建和安装");}
        (call.name == "install_apk" && self.save_only()).then_some("用户要求仅生成文件，未安装")
    }
    fn observe(&mut self, call: &ToolCall) {
        if call.name == "install_apk" {
            self.observe_install(call.args["file"].as_str().unwrap_or_default());
        }
    }
    fn snapshot(&self, settings: &RunOpts) -> Option<Value> {
        self.project.as_ref()?;
        let mut v = json!({});
        self.stats(&mut v, settings);
        Some(v)
    }
    fn close(&mut self, rt: &Runtime, dev: bool, pending: Option<PartialText<'_>>) -> String {
        self.finish(rt, dev, pending)
    }
}
