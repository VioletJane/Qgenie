//! Shared view over APK builds and resumable Kotlin drafts. No index or background watcher.
#[cfg(all(feature="server",not(feature="desktop"),target_os="linux",target_arch="x86_64"))]
mod jobs;
#[cfg(all(feature="server",not(feature="desktop"),target_os="linux",target_arch="x86_64"))]
pub(crate) mod web;
pub(crate) mod assets;
pub(crate) mod checks;
use assets::Assets;
use crate::downloads::android::developer::app::{check_source, source_name, Sources, MAIN};
use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(serde::Serialize)]
pub(crate) struct Entry {
    compose: bool,
    id: String,
    label: String,
    package: String,
    pub version:Option<serde_json::Value>,
    bytes: u64,
    assets: Assets,
    modified: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<serde_json::Value>,
    editable: bool,
    log: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<Progress>,
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) async fn workshop_deliver(id:String,dest:String,mode:String,password:Option<String>)->Result<String,String>{
    crate::bridge::async_runtime::spawn_blocking(move||{
        let (item,dir)=entry(&root()?,&id).ok_or("构建不存在")?;
        check_file(&item,&dir.join("app-debug.apk"))?;
        crate::downloads::android::developer::delivery::deliver(&dir,&item.package,&id,Path::new(&dest),&mode,password.as_deref().unwrap_or(""))
    }).await.map_err(|e|e.to_string())?
}

fn version_tag(dir:&Path)->Option<serde_json::Value>{
    let m:serde_json::Value=serde_json::from_str(&text(dir,"project.json",800*1024)?).ok()?;
    Some(serde_json::json!({"code":m["versionCode"].as_u64()?,"name":m["versionName"].as_str()?,
        "sha256":m["sha256"].as_str()?,"build":m["build"].as_str()?,"permissions":m["permissions"]}))
}
pub(crate) fn apk_digest(path:&Path)->Result<String,String>{
    use sha2::{Digest,Sha256};
    let mut f=fs::File::open(path).map_err(|e|e.to_string())?;
    let mut hash=Sha256::new();
    use std::io::Read;
    let mut buf=[0u8;32768];
    loop{
        let n=f.read(&mut buf).map_err(|e|e.to_string())?;
        if n==0{break;}
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|v|format!("{v:02x}")).collect())
}
fn check_file(item:&Entry,path:&Path)->Result<(),String>{
    if let Some(tag)=&item.version{
        if tag["build"]!=item.id || tag["sha256"]!=apk_digest(path)?{return Err("安装包已变化，请重新构建".into());}
    }
    Ok(())
}
fn check_installed(item:&Entry,adb:&str,serial:&str)->Result<(),String>{
    if let Some(tag)=&item.version{
        let actual=crate::debug::installed_build(adb,serial,&item.package)?;
        if actual["sha256"]!=tag["sha256"]{return Err("设备上的安装包与选定版本不符，未继续验收".into());}
    }
    Ok(())
}
pub(crate) fn latest_code(package:&str)->Result<u64,String>{
    let root=root()?;
    Ok(fs::read_dir(&root).map_err(|e|e.to_string())?.flatten().filter_map(|d|{
        let name=d.file_name();
        let (entry,_)=entry(&root,name.to_str()?.strip_prefix("apk-")?)?;
        if entry.package!=package{return None;}
        Some(entry.version.and_then(|v|v["code"].as_u64()).unwrap_or(1))
    }).max().unwrap_or(0))
}
pub(crate) fn match_apk(package:&str,hash:&str)->Option<serde_json::Value>{
    if hash.len()!=64 || !hash.bytes().all(|b|b.is_ascii_hexdigit()){return None;}
    let root=root().ok()?;
    fs::read_dir(&root).ok()?.flatten().find_map(|d|{
        let name=d.file_name();
        let id=name.to_str()?.strip_prefix("apk-")?;
        let (e,dir)=entry(&root,id)?;
        let v=e.version?;
        (e.package==package && v["sha256"]==hash && v["build"]==id &&
            apk_digest(&dir.join("app-debug.apk")).ok()?==hash).then_some(v)
    })
}
fn valid(id: &str) -> bool {
    (2..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn text(dir: &Path, name: &str, max: u64) -> Option<String> {
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > max || !path.canonicalize().ok()?.starts_with(dir) {
        return None;
    }
    fs::read_to_string(path).ok()
}

// Read only the fields emitted by our launcher icon generator, never embed XML in the UI.
fn icon(dir: &Path) -> Option<serde_json::Value> {
    let vector = text(dir, "src/main/res/drawable/mark.xml", 4096)?;
    let colors = text(dir, "src/main/res/values/icon.xml", 2048)?;
    let path = vector
        .split_once("android:pathData=\"")?
        .1
        .split_once('"')?
        .0;
    let fg = vector
        .split_once("android:fillColor=\"")?
        .1
        .split_once('"')?
        .0;
    let bg = colors
        .split_once("icon_background\">")?
        .1
        .split_once('<')?
        .0;
    let hex = |s: &str| {
        s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|c| c.is_ascii_hexdigit())
    };
    if !hex(fg)
        || !hex(bg)
        || path.is_empty()
        || !path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" ., -".contains(&c))
    {
        return None;
    }
    Some(serde_json::json!({"path":path,"fg":fg,"bg":bg}))
}

fn entry(root: &Path, id: &str) -> Option<(Entry, PathBuf)> {
    if !valid(id) {
        return None;
    }
    let dir = root.join(format!("apk-{id}"));
    if !fs::symlink_metadata(&dir).ok()?.is_dir() || dir.canonicalize().ok()? != dir {
        return None;
    }
    let apk = dir.join("app-debug.apk");
    let meta = fs::symlink_metadata(&apk).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let manifest = text(&dir, "src/main/AndroidManifest.xml", 16384)?;
    let label = manifest
        .split_once("<application android:label=\"")?
        .1
        .split_once('"')?
        .0;
    let gradle = text(&dir, "build.gradle", 16384)?;
    let package = gradle.split_once("namespace '")?.1.split_once('\'')?.0;
    if !valid(package.strip_prefix("dev.qgenie.a")?)
        || label.is_empty()
        || label.chars().count() > 32
    {
        return None;
    }
    let e = Entry {
        compose: gradle.contains("plugin.compose"),
        id: id.into(),
        label: label.into(),
        package: package.into(),
        version:version_tag(&dir),
        bytes: meta.len(),
        assets: match fs::symlink_metadata(dir.join("assets.json")) {
            Err(e) if e.kind()==std::io::ErrorKind::NotFound => Assets::new(),
            _ => serde_json::from_str(&text(&dir,"assets.json",65536)?).ok()?,
        },
        modified: meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis() as u64,
        icon: icon(&dir),
        editable: dir.join(SOURCE).is_file(),
        log: dir.join("build.log").is_file(),
        draft: None,
    };
    assets::validate(&e.assets).ok()?;
    Some((e, dir))
}

const SOURCE: &str = "src/main/java/MainActivity.kt";
fn root() -> Result<PathBuf, String> {
    crate::host::work_dir()?
        .canonicalize()
        .map_err(|e| e.to_string())
}

fn list(root: &Path) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|item| {
            let file = item.file_name();
            let id = file.to_str()?.strip_prefix("apk-")?;
            if let Some(id) = id.strip_suffix(".json") {
                let base = read_draft(root, id)?;
                let meta = item.metadata().ok()?;
                return Some(Entry {
                    compose: base.compose,
                    id: id.into(),
                    label: base.label,
                    package: base.package,
                    version:None,
                    bytes: meta.len()+base.assets.values().map(|v|v.bytes).sum::<u64>(),
                    assets: base.assets,
                    modified: meta
                        .modified()
                        .ok()?
                        .duration_since(UNIX_EPOCH)
                        .ok()?
                        .as_millis() as u64,
                    icon: None,
                    editable: true,
                    log: false,
                    draft: base.resume.map(|d| d.progress),
                });
            }
            entry(root, id).map(|(e, _)| e)
        })
        .collect();
    entries.sort_by_key(|x| std::cmp::Reverse(x.modified));
    Ok(entries)
}

pub(crate) fn inventory(args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let query = args["query"].as_str().unwrap_or("").trim().to_lowercase();
    let offset = args["offset"].as_u64().unwrap_or_default() as usize;
    let entries = list(&root()?)?;
    let matches: Vec<_> = entries
        .iter()
        .filter(|e| {
            e.editable
                && (query.is_empty()
                    || [&e.id, &e.label, &e.package]
                        .iter()
                        .any(|v| v.to_lowercase().contains(&query))
                    || e.draft
                        .as_ref()
                        .is_some_and(|d| d.request.to_lowercase().contains(&query)))
        })
        .collect();
    let items:Vec<_>=matches.iter().skip(offset).take(30).map(|e|serde_json::json!({
        "id":e.id,"version":e.version,"label":e.label,"package":e.package,"draft":e.draft.is_some(),"compose":e.compose,"modified":e.modified
    })).collect();
    Ok(serde_json::json!({"total":matches.len(),"items":items}))
}

// A removal is reversible on disk. Only an exact validated draft or build is eligible.
fn item_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if let Some((_, dir)) = entry(root, id) {
        return Ok(dir);
    }
    if read_draft(root, id).is_some() {
        return Ok(root.join(format!("apk-{id}.json")));
    }
    Err("作品不存在或文件已变化".into())
}

pub(crate) fn export(root: &Path, id: &str, dest: &Path) -> Result<String, String> {
    let _lock = assets::DRAFT_LOCK.lock().unwrap();
    let item = item_path(root, id)?;
    let (source, name) = if item.is_dir() {
        (item.join("app-debug.apk"), format!("apk-{id}.apk"))
    } else {
        (item, format!("apk-{id}.json"))
    };
    if !dest.is_absolute() || !dest.is_dir() {
        return Err("请选择有效的导出目录".into());
    }
    if source.is_file() && id.starts_with("draft-") {
        let mut draft = read_draft(root,id).ok_or("草稿已变化")?;
        if !draft.assets.is_empty() {
            assets::hydrate(root,id,&mut draft.assets)?;
            let out = dest.join(format!("apk-{id}.zip"));
            let file = fs::File::create_new(&out).map_err(|e|e.to_string())?;
            if let Err(e) = assets::archive(file,&source,&draft.assets) {
                let _ = fs::remove_file(&out);
                return Err(e);
            }
            return Ok(out.display().to_string());
        }
    }
    let out = dest.join(name);
    let mut src = fs::File::open(source).map_err(|e| e.to_string())?;
    let mut file = fs::File::create_new(&out).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            "目标已存在同名文件，请换一个目录".into()
        } else {
            e.to_string()
        }
    })?;
    if let Err(e) = std::io::copy(&mut src, &mut file) {
        drop(file);
        let _ = fs::remove_file(&out);
        return Err(e.to_string());
    }
    Ok(out.display().to_string())
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) async fn workshop_export(id: String, dest: String) -> Result<String, String> {
    crate::bridge::async_runtime::spawn_blocking(move || export(&root()?, &id, Path::new(&dest)))
        .await
        .map_err(|e| e.to_string())?
}

fn discard(root: &Path, id: &str) -> Result<(), String> {
    let _lock = assets::DRAFT_LOCK.lock().unwrap();
    let item = item_path(root, id)?;
    let target = root.join(format!(
        ".removed-{}-{}",
        crate::store::new_turn_id(),
        item.file_name().unwrap().to_string_lossy()
    ));
    fs::rename(&item, &target).map_err(|e| e.to_string())?;
    if id.starts_with("draft-") && item.with_extension("assets").exists() {
        if let Err(e) = fs::rename(item.with_extension("assets"),target.with_extension("assets")) {
            let _ = fs::rename(target,item);
            return Err(e.to_string());
        }
    }
    Ok(())
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) fn workshop_discard(
    state: crate::bridge::State<'_, crate::AppState>,
    id: String,
) -> Result<(), String> {
    for rt in state.agent.lock().unwrap().values() {
        if rt.is_running()
            && rt
                .workspace
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|w| w.plugin == crate::plugin::WORKSHOP && w.id == id)
        {
            return Err("此工程正在使用，请等待任务结束".into());
        }
    }
    discard(&root()?, &id)
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) async fn workshop_list() -> Result<Vec<Entry>, String> {
    crate::bridge::async_runtime::spawn_blocking(|| list(&root()?))
        .await
        .map_err(|e| e.to_string())?
}

pub(crate) struct Base {
    pub compose: bool,
    pub package: String,
    pub label: String,
    pub files: Sources,
    pub assets: Assets,
    pub resume: Option<Resume>,
}

pub(crate) fn metadata(id: &str) -> Result<Base, String> {
    let root = root()?;
    read_base(&root, id)
        .or_else(|| read_draft(&root, id))
        .ok_or_else(|| "原工程缺失或源码格式已变化，请重新选择".into())
}

pub(crate) fn base(id: &str) -> Result<Base, String> {
    let mut base = metadata(id)?;
    assets::hydrate(&root()?, id, &mut base.assets)?;
    Ok(base)
}

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
#[serde(default)]
pub(crate) struct Progress {
    #[serde(default)]
    pub compose: bool,
    pub plan: Vec<String>,
    pub done: usize,
    pub request: String,
    pub parent: Option<String>,
    pub only: bool,
    pub files: Vec<String>,
}

pub(crate) struct Resume {
    pub name: String,
    pub digest: [u8; 32],
    pub errors: String,
    pub progress: Progress,
}

pub(crate) fn digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

fn read_draft(root: &Path, id: &str) -> Option<Base> {
    let (time, seq) = id.strip_prefix("draft-")?.split_once('-')?;
    if !valid(time)
        || seq.is_empty()
        || seq.len() > 16
        || !seq.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    let name = format!("apk-{id}.json");
    let raw = text(root, &name, 18 * 1024 * 1024)?;
    #[derive(serde::Deserialize)]
    struct Draft {
        progress: Progress,
        sources: Sources,
        #[serde(default)]
        assets: Assets,
        #[serde(default)]
        package: String,
        #[serde(default)]
        label: String,
        #[serde(default)]
        errors: String,
    }
    let Draft {
        mut progress,
        assets,
        sources,
        package,
        label,
        errors,
    } = serde_json::from_str(&raw).ok()?;
    if !package.is_empty() && !valid(package.strip_prefix("dev.qgenie.a")?) {
        return None;
    }
    assets::validate(&assets).ok()?;
    if progress.plan.len() > 12
        || progress
            .plan
            .iter()
            .any(|s| s.chars().count() > 96 || s.chars().any(char::is_control))
        || progress.request.len() > 128 * 1024
        || errors.len() > 8192
        || progress.parent.as_deref().is_some_and(|id|!valid(id))
        || sources.len() > 177
        || (sources.is_empty() && progress.plan.is_empty() && assets.is_empty() && progress.request.trim().is_empty())
    {
        return None;
    }
    for (name, code) in &sources {
        check_source(&sources, name, code).ok()?;
    }
    progress.files = sources.keys().cloned().collect();
    progress.done = progress.done.min(progress.plan.len());
    let label = if label.is_empty() {
        progress
            .request
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(28)
            .collect()
    } else {
        label
    };
    let label = if label.trim().is_empty() {
        "未命名应用".into()
    } else {
        label.chars().take(32).collect()
    };
    Some(Base {
        compose: progress.compose,
        label,
        package,
        files: sources,
        assets,
        resume: Some(Resume {
            name,
            digest: digest(raw.as_bytes()),
            errors,
            progress,
        }),
    })
}

fn read_base(root: &Path, id: &str) -> Option<Base> {
    let (e, dir) = entry(root, id)?;
    let mut files = Sources::new();
    let java = dir.join("src/main/java");
    if !java.canonicalize().ok()?.starts_with(&dir) {
        return None;
    }
    let mut folders=vec![String::new()];
    let mut visited=0;
    while let Some(prefix)=folders.pop() {
      for item in fs::read_dir(java.join(&prefix)).ok()? {
        visited+=1;
        if visited>1024{return None;}
        let item=item.ok()?;
        let name=format!("{prefix}{}",item.file_name().into_string().ok()?);
        let kind=item.file_type().ok()?;
        if kind.is_symlink() || !item.path().canonicalize().ok()?.starts_with(&dir){return None;}
        if kind.is_dir() {
            if !source_name(&format!("{name}/Probe.kt")) {return None;}
            folders.push(format!("{name}/"));
            continue;
        }
        if !name.ends_with(".kt") {continue;}
        if !kind.is_file() || !source_name(&name) {return None;}
        let source = text(&dir, &format!("src/main/java/{name}"), 257 * 1024)?;
        let (package, code) = source.split_once('\n')?;
        let code = code
            .strip_suffix('\n')
            .unwrap_or(code)
            .replace("\r\n", "\n");
        if package.trim() != format!("package {}", e.package) {
            return None;
        }
        check_source(&files, &name, &code).ok()?;
        files.insert(name, code);
      }
    }
    if dir.join("PROJECT.md").try_exists().ok()? {
        let note=text(&dir,"PROJECT.md",32768)?;
        check_source(&files,"PROJECT.md",&note).ok()?;
        files.insert("PROJECT.md".into(),note);
    }
    let index = dir.join("resources.json");
    if index.try_exists().ok()? {
        use crate::downloads::android::developer::resources;
        let paths:Vec<String> = serde_json::from_str(&text(&dir,"resources.json",16384)?).ok()?;
        if paths.len()>48 {return None;}
        for key in paths {
            if !resources::valid(&key) || files.contains_key(&key) {return None;}
            let body = text(&dir,&resources::path(&key).ok()?,96*1024)?;
            check_source(&files,&key,&body).ok()?;
            files.insert(key,body);
        }
    }
    if !files.contains_key(MAIN) {
        return None;
    }
    Some(Base {
        compose: e.compose,
        package: e.package,
        label: e.label,
        files,
        assets: e.assets,
        resume: None,
    })
}

fn stable_start(
    package: &str,
    mut sample: impl FnMut() -> Result<String, String>,
) -> Result<(), String> {
    let mut consecutive = 0;
    for _ in 0..7 {
        let activity = sample()?;
        if activity
            .split_once('/')
            .is_some_and(|(pkg, _)| pkg == package)
        {
            consecutive += 1;
            if consecutive == 3 {
                return Ok(());
            }
        } else if consecutive > 0 {
            return Err("应用启动后离开前台，可能已退出或被其他界面遮挡".into());
        }
    }
    Err("未确认应用进入前台，请检查设备是否解锁".into())
}

// Start only the host-defined launcher. Never replay a launch or interact with the app.
pub(crate) fn verify(
    state: &crate::AppState,
    avd: &str,
    serial: &str,
    package: &str,
    cancel: &std::sync::atomic::AtomicBool,
    preview: Option<&Path>,
) -> Result<(), String> {
    use crate::runner::Device;
    use std::time::{Duration, Instant};
    if !package.strip_prefix("dev.qgenie.a").is_some_and(valid) {
        return Err("无效的工坊包名".into());
    }

    let sdk = crate::checked_device(state, avd, serial)?;
    let budget = crate::ui::Budget {
        end: Instant::now() + Duration::from_secs(12),
        cancel,
    };
    let out = budget
        .cap(6500)
        .output_with_status(std::process::Command::new(&sdk.adb).args([
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-W",
            "-n",
            &format!("{package}/.MainActivity"),
        ]))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success()
        || text.contains("Error:")
        || text.contains("Exception")
        || text.contains("Status: timeout")
    {
        return Err("设备未能启动应用入口".into());
    }
    let dev = crate::RealDevice {
        adb: sdk.adb,
        sdk_root: sdk.root,
        serial: serial.to_owned(),
        streams: state.streams.clone(),
    };
    let mut first = true;
    stable_start(package, || {
        if !first {
            std::thread::sleep(Duration::from_millis(850).min(budget.remaining()?));
        }
        first = false;
        dev.activity_within(budget)
    })?;
    crate::checked_device(state, avd, serial)?;
    budget.remaining()?;
    if let Some(path) = preview.filter(|p| !p.exists()) {
        let png = dev.screenshot(budget)?;
        crate::checked_device(state, avd, serial)?;
        if !dev
            .activity_within(budget)?
            .split_once('/')
            .is_some_and(|(p, _)| p == package)
            || png.len() > 12 * 1024 * 1024
            || !png.starts_with(b"\x89PNG\r\n\x1a\n")
        {
            return Err("启动通过，画面已变化或无法保存首屏".into());
        }
        use std::io::Write;
        fs::File::create_new(path)
            .and_then(|mut f| f.write_all(&png))
            .map_err(|e| format!("启动通过，首屏未保存：{e}"))?;
    }
    Ok(())
}

fn artifact(dir: &str, name: &str, bytes: &[u8]) {
    use std::io::Write;
    if !dir.strip_prefix("apk-").is_some_and(valid) {
        return;
    }
    if let Ok(path) = crate::host::path_in_work(&format!("{dir}/{name}")) {
        if let Ok(mut f) = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
        {
            let _ = f.write_all(bytes);
        }
    }
}
pub(crate) fn build_version(id: &str) -> Option<serde_json::Value> {
    entry(&root().ok()?, id)?.0.version
}

pub(crate) fn memory(id: &str) -> Result<serde_json::Value, String> {
    let (_, dir) = entry(&root()?, id).ok_or("未找到此版本")?;
    let version = text(&dir, "project.json", 800 * 1024)
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let mut reports = fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|d| {
            let name = d.file_name().into_string().ok()?;
            (name.starts_with("device-") && name.ends_with(".txt")).then_some(name)
        })
        .collect::<Vec<_>>();
    reports.sort_unstable();
    let devices = reports
        .iter()
        .rev()
        .take(30)
        .filter_map(|name| text(&dir, name, 1024))
        .collect::<Vec<_>>();
    Ok(
        serde_json::json!({"version":version,"acceptance":text(&dir,"acceptance.txt",12000),"preview":dir.join("preview.png").is_file(),"devices":devices}),
    )
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) fn workshop_preview(id: String) -> Result<String, String> {
    use base64::Engine as _;
    let (_, dir) = entry(&root()?, &id).ok_or("未找到此版本")?;
    let path = dir.join("preview.png");
    let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file()
        || meta.len() > 12 * 1024 * 1024
        || !path.canonicalize().is_ok_and(|p| p.starts_with(dir))
    {
        return Err("首屏文件不可用".into());
    }
    let png = fs::read(path).map_err(|e| e.to_string())?;
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("首屏不是有效 PNG".into());
    }
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    ))
}
#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) fn workshop_memory(id: String) -> Result<serde_json::Value, String> {
    memory(&id)
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) async fn workshop_check(
    app: crate::bridge::AppHandle,
    preview: Option<bool>,
    profiles: Option<Vec<checks::Profile>>,
    upgrade: Option<bool>,
    restore: Option<bool>,
    avd: String,
    serial: String,
    id: String,
) -> Result<String, String> {
    use crate::bridge::Manager;
    crate::bridge::async_runtime::spawn_blocking(move || {
        let state = app.state::<crate::AppState>();
        let _guard = crate::avd::snapshots::Guard::take(&avd)?;
        if state.agent_rt(&avd).is_running() {
            return Err("设备正在执行任务".to_string());
        }
        let _lease = crate::plugin_agent::ARBITER.reserve_snapshot(&serial)?;
        let dev=checks::Device{state:&state,avd:&avd,serial:&serial};
        let profiles=profiles.unwrap_or_default();
        if profiles.len()>7 || profiles.iter().enumerate().any(|(i,p)|profiles[..i].contains(p)){return Err("验收选项无效".into())}
        let (sdk,local)=crate::checked_connection(&state,&avd,&serial)?;
        if !local && (!profiles.is_empty()||upgrade==Some(true)||restore==Some(true)){return Err("请选择本地模拟器".into())}
        if local {dev.restore()?;}
        if restore==Some(true){return Ok("无待恢复的环境设置".into())}
        let (item, dir) = entry(&root()?, &id).ok_or("版本不存在")?;
        let result = (|| -> Result<String, String> {
            let file = dir.join("app-debug.apk");
            check_file(&item,&file)?;
            let path = file.to_str().ok_or("路径无效")?;
            let install=||{
            crate::checked_device(&state,&avd,&serial)?;
            crate::install::install(
                &sdk.adb,
                &serial,
                path.strip_prefix(r"\\?\").unwrap_or(path),
                &mut Default::default(),
            )?;
            check_installed(&item,&sdk.adb,&serial)
            };
            let status=if upgrade==Some(true){dev.upgrade(&item,install)?}else{install()?;"安装通过".into()};
            verify(
                &state,
                &avd,
                &serial,
                &item.package,
                &std::sync::atomic::AtomicBool::new(false),
                preview
                    .unwrap_or(false)
                    .then(|| dir.join("preview.png"))
                    .as_deref(),
            )?;
            let env=dev.profiles(&profiles,&item.package)?;
            Ok(format!("{status} · {}启动通过，功能未测",if env.is_empty(){String::new()}else{format!("{env} · ")}))
        })();
        let note = match &result {
            Ok(s) => s.clone(),
            Err(e) => format!("未通过 · {}", e.chars().take(140).collect::<String>()),
        };
        artifact(
            &format!("apk-{id}"),
            &format!("device-{}.txt", crate::store::new_turn_id()),
            format!("{avd} · {note}").as_bytes(),
        );
        result
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) async fn workshop_open(
    state: crate::bridge::State<'_, crate::AppState>,
    avd: String,
    serial: String,
    id: String,
) -> Result<(), String> {
    let _guard = crate::avd::snapshots::Guard::take(&avd)?;
    if state.agent_rt(&avd).is_running() {
        return Err("请等待当前任务完成后再打开".into());
    }
    let (item, _) = entry(&root()?, &id).ok_or("应用文件已变化，请刷新工坊")?;
    let _lease = crate::plugin_agent::ARBITER.acquire_main_agent(&serial);
    verify(
        &state,
        &avd,
        &serial,
        &item.package,
        &std::sync::atomic::AtomicBool::new(false),
        None,
    )
}

#[cfg_attr(feature="desktop", tauri::command)]
pub(crate) async fn workshop_install(
    state: crate::bridge::State<'_, crate::AppState>,
    avd: String,
    serial: String,
    id: String,
) -> Result<(), String> {
    let _guard = crate::avd::snapshots::Guard::take(&avd)?;
    if state.agent_rt(&avd).is_running() {
        return Err("请等待当前任务完成后再安装".into());
    }
    let adb = crate::checked_device(&state, &avd, &serial)?.adb;
    crate::bridge::async_runtime::spawn_blocking(move || {
        let (item, dir) = entry(&root()?, &id).ok_or("应用文件已变化，请刷新工坊")?;
        let apk = dir.join("app-debug.apk");
        check_file(&item,&apk)?;
        let path = apk.to_str().ok_or("APK 路径无效")?;
        crate::install::install(
            &adb,
            &serial,
            path.strip_prefix(r"\\?\").unwrap_or(path),
            &mut Default::default(),
        )
        .and_then(|_|check_installed(&item,&adb,&serial))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_requires_stable_exact_package() {
        let mut frames = ["home/.A", "app/.A", "app/.B", "app/.B"].into_iter();
        assert!(stable_start("app", || Ok(frames.next().unwrap().into())).is_ok());
        assert!(stable_start("app", || Ok("app.extra/.A".into())).is_err());
        let mut frames = ["app/.A", "home/.A"].into_iter();
        assert!(stable_start("app", || Ok(frames.next().unwrap().into())).is_err());
        assert_eq!(
            stable_start("app", || Err("已取消".into())),
            Err("已取消".into())
        );
    }
    #[test]
    fn versions_are_independent_and_paths_are_confined() {
        let path =
            std::env::temp_dir().join(format!("qg-workshop-{}", crate::store::new_turn_id()));
        fs::create_dir(&path).unwrap();
        let root = path.canonicalize().unwrap();
        for id in ["aa11", "bb22", "cc33"] {
            let d = root.join(format!("apk-{id}"));
            fs::create_dir_all(d.join("src/main/java")).unwrap();
            fs::write(d.join("build.gradle"), "namespace 'dev.qgenie.aaa11'").unwrap();
            fs::write(
                d.join("src/main/AndroidManifest.xml"),
                r#"<application android:label="时钟"/>"#,
            )
            .unwrap();
            fs::write(
                d.join(SOURCE),
                format!("package dev.qgenie.aaa11\nclass MainActivity // {id}"),
            )
            .unwrap();
            if id != "cc33" {
                fs::write(d.join("app-debug.apk"), "fixture").unwrap();
            }
        }
        let res = root.join("apk-aa11/src/main/res");
        fs::create_dir_all(res.join("values")).unwrap();
        fs::create_dir_all(res.join("drawable")).unwrap();
        fs::write(
            res.join("values/icon.xml"),
            r##"<color name="icon_background">#aa7711</color>"##,
        )
        .unwrap();
        fs::write(
            res.join("drawable/mark.xml"),
            r##"<path android:fillColor="#FFFFFF" android:pathData="M1 2z"/>"##,
        )
        .unwrap();
        assert_eq!(icon(&root.join("apk-aa11")).unwrap()["path"], "M1 2z");
        fs::write(
            res.join("drawable/mark.xml"),
            r##"<path android:fillColor="#FFFFFF" android:pathData="<script>"/>"##,
        )
        .unwrap();
        assert!(icon(&root.join("apk-aa11")).is_none());
        let items = list(&root).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].package, items[1].package);
        assert_eq!(items[0].label, "时钟");
        fs::write(
            root.join("apk-bb22/src/main/java/Clock.kt"),
            "package dev.qgenie.aaa11\nclass Clock",
        )
        .unwrap();
        let base = read_base(&root, "bb22").unwrap();
        assert!(base.files[MAIN].ends_with("bb22"));
        assert_eq!(base.files["Clock.kt"], "class Clock");
        assert_eq!(read_base(&root, "aa11").unwrap().files.len(), 1);
        assert!(read_base(&root, "../apk-aa11").is_none());
        let output = root.join("out");
        fs::create_dir(&output).unwrap();
        assert!(export(&root, "../apk-aa11", &output).is_err());
        let file = export(&root, "bb22", &output).unwrap();
        assert_eq!(fs::read_to_string(file).unwrap(), "fixture");
        assert!(export(&root, "bb22", &output).is_err());
        assert!(discard(&root, "../apk-aa11").is_err());
        assert!(discard(&root, "cc33").is_err());
        discard(&root, "bb22").unwrap();
        assert_eq!(list(&root).unwrap().len(), 1);
        assert!(fs::read_dir(&root).unwrap().flatten().any(|p| p
            .file_name()
            .to_string_lossy()
            .starts_with(".removed-")
            && p.path().join("app-debug.apk").exists()));
        fs::write(
            root.join("apk-aa11/build.gradle"),
            "namespace 'bad.package'",
        )
        .unwrap();
        assert!(read_base(&root, "aa11").is_none());
        fs::remove_dir_all(path).unwrap();
    }
}
