//! Official Android packages only. IPC accepts catalog IDs, never archive URLs or destination paths.
use super::*;
pub mod developer;
use crate::avd::{self, images, SdkPaths};
use std::collections::BTreeMap;
use crate::bridge::Manager;

pub(crate) static AVD: Mutex<()> = Mutex::new(());
static CATALOG: Mutex<Vec<Item>> = Mutex::new(Vec::new());
const BASE: &str = "https://dl.google.com/android/repository/";
const SOURCES: [(&str, &str); 3] = [
    ("", "repository2-3.xml"),
    ("sys-img/android/", "sys-img2-3.xml"),
    ("sys-img/google_apis/", "sys-img2-3.xml"),
];

#[derive(Deserialize)]
struct Index {
    #[serde(rename = "license")]
    licenses: Vec<License>,
    #[serde(rename = "remotePackage")]
    packages: Vec<Remote>,
}
#[derive(Deserialize)]
struct License {
    #[serde(rename = "@id")]
    id: String,
    #[serde(rename = "$text", default)]
    body: String,
}
#[derive(Deserialize)]
struct Remote {
    #[serde(rename = "@path")]
    path: String,
    #[serde(rename = "channelRef")]
    channel: Option<Ref>,
    #[serde(rename = "uses-license")]
    license: Option<Ref>,
    obsolete: Option<String>,
    archives: Option<Archives>,
    revision: Revision,
    dependencies: Option<Deps>,
}
#[derive(Deserialize)]
struct Ref {
    #[serde(rename = "@ref")]
    id: String,
}
#[derive(Deserialize)]
struct Deps {
    #[serde(rename = "dependency", default)]
    deps: Vec<Dependency>,
}
#[derive(Deserialize)]
struct Dependency {
    #[serde(rename = "@path")]
    id: String,
    #[serde(rename = "min-revision")]
    min: Option<Revision>,
}
#[derive(Deserialize, Default, Copy, Clone, Ord, PartialOrd, Eq, PartialEq)]
#[serde(default)]
struct Revision {
    major: u32,
    minor: u32,
    micro: u32,
}
impl Revision {
    fn label(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.micro)
    }
}
#[derive(Deserialize)]
struct Archives {
    #[serde(rename = "archive", default)]
    list: Vec<Archive>,
}
#[derive(Deserialize)]
struct Archive {
    #[serde(rename = "host-os")]
    os: Option<String>,
    #[serde(rename = "host-arch")]
    arch: Option<String>,
    complete: Option<Complete>,
}
#[derive(Deserialize)]
struct Complete {
    size: u64,
    url: String,
    checksum: Option<String>,
}

#[derive(Clone, Serialize)]
struct Item {
    id: String,
    name: String,
    size: u64,
    api: u32,
    tag: String,
    #[serde(skip)]
    package: Package,
    #[serde(skip)]
    license: String,
    #[serde(skip)]
    min: Revision,
    #[serde(skip)]
    version: Revision,
}
fn parse(xml: &str, folder: &str) -> Result<Vec<Item>, String> {
    parse_for(xml, folder, false)
}
fn parse_for(xml: &str, folder: &str, development: bool) -> Result<Vec<Item>, String> {
    let index: Index =
        quick_xml::de::from_str(xml).map_err(|e| format!("Android 仓库清单格式错误：{e}"))?;
    let mut out = Vec::new();
    for p in index.packages {
        if p.obsolete.is_some() || p.channel.as_ref().is_none_or(|c| c.id != "channel-0") {
            continue;
        }
        let rev = p.revision;
        let (id, name, api, tag) = match p.path.split(';').collect::<Vec<_>>().as_slice() {
            ["platforms", v] if development && *v == format!("android-{}",developer::catalog::KIT.api) => (
                "platform".into(),
                format!("Android SDK Platform {}",developer::catalog::KIT.api),
                developer::catalog::KIT.api,
                String::new(),
            ),
            ["build-tools", v] if development && *v == developer::catalog::KIT.tools => (
                "build-tools".into(),
                format!("Build Tools {v}"),
                0,
                String::new(),
            ),
            _ if development => continue,
            [id @ ("emulator" | "platform-tools")] if folder.is_empty() => (
                (*id).to_string(),
                format!(
                    "{} {}",
                    if *id == "emulator" {
                        "模拟器引擎"
                    } else {
                        "ADB 工具"
                    },
                    rev.label()
                ),
                0,
                "".to_string(),
            ),
            ["system-images", ver, kind, "x86_64"] => {
                let Some(api) = ver
                    .strip_prefix("android-")
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|v| *v >= 29)
                else {
                    continue;
                };
                let title = match (*kind, folder) {
                    ("default", "sys-img/android/") => "AOSP",
                    ("google_apis", "sys-img/google_apis/") => "Google APIs",
                    _ => continue,
                };
                (
                    format!("android-{api}/{kind}/x86_64"),
                    format!("{title} · API {api}"),
                    api,
                    kind.to_string(),
                )
            }
            _ => continue,
        };
        let Some(license) = p.license.and_then(|l| {
            index
                .licenses
                .iter()
                .find(|v| v.id == l.id && !v.body.is_empty())
        }) else {
            continue;
        };
        let Some(a) = p
            .archives
            .and_then(|a| {
                a.list.into_iter().find(|a| {
                    a.complete.is_some()
                        && (a.os.as_deref() == Some(crate::platform::OS) || api > 0 && a.os.is_none())
                        && matches!(a.arch.as_deref(), None | Some("x64" | "x86_64"))
                })
            })
            .and_then(|a| a.complete)
        else {
            continue;
        };
        let Some(sum) = a.checksum else { continue };
        if !matches!(sum.len(), 40 | 64)
            || !sum.bytes().all(|b| b.is_ascii_hexdigit())
            || !(1..=MAX).contains(&a.size)
            || !a.url.ends_with(".zip")
            || !a
                .url
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            continue;
        }
        let min = p
            .dependencies
            .and_then(|d| d.deps.into_iter().find(|v| v.id == "emulator"))
            .and_then(|v| v.min)
            .unwrap_or_default();
        let package = Package {
            fallback: None,
            url: format!("{BASE}{folder}{}", a.url),
            size: Some(a.size),
            sha256: sum.to_ascii_lowercase(),
            unzip: false,
        };
        out.push(Item {
            id,
            name,
            size: a.size,
            api,
            tag,
            license: license.body.clone(),
            package,
            version: rev,
            min,
        });
    }
    if out.is_empty() {
        return Err("未找到兼容当前系统的稳定版组件".into());
    }
    Ok(out)
}
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;

fn fetch_xml(url: &str, label: &str, timeout: Duration) -> Result<String, String> {
    let parsed = crate::http::address(url)?;
    let https_only = !cfg!(test);
    if https_only && parsed.scheme() != "https" {
        return Err("Android 仓库清单仅支持 HTTPS".into());
    }
    let route = crate::http::web_route();
    let label_owned = label.to_owned();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let _pending = crate::http::Pending(crate::http::spawn(async move {
        let res = async {
            let mut active_route = route;
            let mut resp = loop {
                let client = crate::http::component_client(active_route.clone(), https_only)?;
                match client
                    .get(parsed.clone())
                    .timeout(timeout)
                    .send()
                    .await
                {
                    Ok(r) => break r,
                    Err(e) => {
                        if e.is_connect() && active_route.take().is_some() {
                            continue;
                        }
                        return Err(format!("无法获取 {label_owned}，请检查网络和代理"));
                    }
                }
            };
            let status = resp.status();
            if !status.is_success() {
                return Err(format!(
                    "无法获取 {label_owned}，请检查网络和代理（HTTP {}）",
                    status.as_u16()
                ));
            }
            if resp.content_length().is_some_and(|n| n > MAX_CATALOG_BYTES as u64) {
                return Err(format!("{label_owned} 清单超过 4 MiB 上限"));
            }
            let mut buf = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|_| format!("读取 {label_owned} 中断，请检查网络和代理"))?
            {
                if buf.len() + chunk.len() > MAX_CATALOG_BYTES {
                    return Err(format!("{label_owned} 清单超过 4 MiB 上限"));
                }
                buf.extend_from_slice(&chunk);
            }
            if buf.is_empty() {
                return Err(format!("{label_owned} 返回空清单"));
            }
            String::from_utf8(buf).map_err(|_| "仓库编码错误".to_string())
        }
        .await;
        let _ = tx.send(res);
    }));
    crate::http::blocking_wait(|| rx.recv_timeout(timeout + Duration::from_secs(1)))
        .map_err(|_| format!("获取 {label} 超时，请检查网络和代理"))?
}

fn fetch(src: (&str, &str)) -> Result<Vec<Item>, String> {
    fetch_for(src, false)
}
fn fetch_for((folder, file): (&str, &str), development: bool) -> Result<Vec<Item>, String> {
    let label = format!("{folder}{file}");
    let xml = fetch_xml(&format!("{BASE}{label}"), &label, Duration::from_secs(25))?;
    if development {
        parse_for(&xml, folder, true)
    } else {
        parse(&xml, folder)
    }
}

#[cfg_attr(feature="desktop", tauri::command)]
pub async fn android_online() -> Result<serde_json::Value, String> {
    crate::bridge::async_runtime::spawn_blocking(|| {
        let jobs = SOURCES.map(|src| std::thread::spawn(move || fetch(src)));
        let mut items = Vec::new();
        let mut errors = Vec::new();
        for job in jobs {
            match job.join().map_err(|_| "获取清单失败")? {
                Ok(mut list) => items.append(&mut list),
                Err(e) => errors.push(e),
            }
        }
        if items.is_empty() {
            return Err(errors.join("；"));
        }
        items.sort_by(|a, b| {
            b.api
                .cmp(&a.api)
                .then(a.id.cmp(&b.id))
                .then(b.version.cmp(&a.version))
        });
        items.dedup_by(|a, b| a.id == b.id);
        let reply = serde_json::json!({"items":items,"errors":errors});
        *CATALOG.lock().unwrap() = items;
        Ok(reply)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn engine_version(sdk: &SdkPaths) -> Option<Revision> {
    let text = fs::read_to_string(Path::new(&sdk.root).join("emulator/source.properties")).ok()?;
    let mut v = text
        .lines()
        .find_map(|s| s.strip_prefix("Pkg.Revision="))?
        .trim()
        .split('.');
    Some(Revision {
        major: v.next()?.parse().ok()?,
        minor: v.next().and_then(|s| s.parse().ok()).unwrap_or(0),
        micro: v.next().and_then(|s| s.parse().ok()).unwrap_or(0),
    })
}
fn destination(sdk: &SdkPaths, id: &str) -> PathBuf {
    if matches!(id, "platform-tools" | "emulator") {
        Path::new(&sdk.root).join(id)
    } else {
        sdk.image_root.join(id)
    }
}
fn plan(sdk: &SdkPaths, id: &str) -> Result<Vec<Item>, String> {
    resolve(sdk, id, &CATALOG.lock().unwrap())
}
fn resolve(sdk: &SdkPaths, id: &str, catalog: &[Item]) -> Result<Vec<Item>, String> {
    let mut items = vec![];
    let mut min = Revision::default();
    for (tool, path) in [("platform-tools", &sdk.adb), ("emulator", &sdk.emulator)] {
        if Path::new(path).is_file() {
            continue;
        }
        if id == "platform-tools" && tool == "emulator" {
            continue;
        }
        items.push(
            catalog
                .iter()
                .find(|i| i.id == tool)
                .ok_or("缺少引擎清单，请刷新")?
                .clone(),
        );
    }
    if !matches!(id, "emulator" | "platform-tools") {
        let item = catalog
            .iter()
            .find(|i| i.id == id)
            .ok_or("请刷新镜像列表")?;
        min = item.min;
        items.push(item.clone());
    }
    if items.is_empty() {
        return Err("所需组件已安装".into());
    }
    let engine = items
        .iter()
        .find(|v| v.id == "emulator")
        .map(|v| v.version)
        .or_else(|| engine_version(sdk));
    if engine.is_some_and(|v| v < min) {
        return Err(format!(
            "此镜像需要引擎 {} 或更新版本，请先更换 SDK 或选择较低版本镜像",
            min.label()
        ));
    }
    for i in &items {
        if destination(sdk, &i.id).try_exists().map_err(io)? {
            return Err(format!("{} 目录已存在，请检查现有文件，不会覆盖", i.name));
        }
    }
    Ok(items)
}
fn ticket(items: &[Item]) -> String {
    let mut hash = Sha256::new();
    for i in items {
        hash.update(&i.id);
        hash.update(&i.package.sha256);
        hash.update(&i.license);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
#[cfg_attr(feature="desktop", tauri::command)]
pub fn android_plan(id: String) -> Result<serde_json::Value, String> {
    let items = plan(&avd::storage_paths(), &id)?;
    Ok(summary(&items))
}
fn summary(items: &[Item]) -> serde_json::Value {
    let mut licenses = vec![];
    for item in items {
        if !item.license.is_empty() && !licenses.contains(&&item.license) {
            licenses.push(&item.license)
        }
    }
    serde_json::json!({"items":items,"licenses":licenses,"ticket":ticket(items)})
}

fn install(
    file: &Path,
    dest: &Path,
    id: &str,
    stop: &AtomicU8,
    progress: &Progress,
) -> Result<(), String> {
    let parent = dest.parent().ok_or("目标路径无效")?;
    fs::create_dir_all(parent).map_err(io)?;
    let stage = parent.join(format!(".install-{}", crate::store::new_turn_id()));
    fs::create_dir(&stage).map_err(io)?;
    let result = (|| {
        unpack(file, &stage, stop, progress)?;
        check(stop)?;
        if developer::is_tool(id) {
            return developer::publish(&stage, dest, id);
        }
        let folder = stage.join(match id {
            "emulator" | "platform-tools" => id,
            _ => "x86_64",
        });
        match id {
            "emulator" if !folder.join(crate::platform::executable("emulator")).is_file() => {
                return Err("模拟器引擎不完整".into())
            }
            "platform-tools" if !folder.join(crate::platform::executable("adb")).is_file() => {
                return Err("ADB 工具不完整".into())
            }
            "emulator" | "platform-tools" => {}
            _ => {
                images::inspect(&folder, Some(id))?;
            }
        }
        check(stop)?;
        if dest.try_exists().map_err(io)? {
            return Err("目标已存在，未覆盖".into());
        }
        fs::rename(folder, dest).map_err(io)
    })();
    let _ = fs::remove_dir_all(&stage);
    result
}

#[cfg_attr(feature="desktop", tauri::command)]
pub fn android_install(app: crate::bridge::AppHandle, id: String, accepted: String) -> Result<(), String> {
    let sdk = avd::storage_paths();
    let dev = id == "developer";
    let items = if dev {
        developer::confirmed(&accepted)?
    } else {
        plan(&sdk, &id)?
    };
    if ticket(&items) != accepted {
        return Err("组件或许可已变更，请重新确认".into());
    }
    start(Some(id), move |progress| {
        let _kit = dev.then(developer::lock).transpose()?;
        if dev {
            developer::preflight(&items)?;
        }
        let mut output = PathBuf::new();
        for i in items {
            check(&STOP)?;
            if let Some(j) = JOB.lock().unwrap().as_mut() {
                j.component = Some(i.name);
            }
            let cache = crate::paths::cache()
                .join("downloads")
                .join(&i.package.sha256);
            let file = run(&i.package, &cache, &STOP, progress)?;
            output = if dev {
                developer::destination(&i.id)
            } else {
                destination(&sdk, &i.id)
            };
            install(&file, &output, &i.id, &STOP, progress)?;
            if i.id == "platform-tools" {
                *app.state::<crate::AppState>().sdk.lock().unwrap() = Some(sdk.clone());
            }
            // The official archive is disposable only after the component is in place.
            let _ = fs::remove_file(file);
        }
        if dev {
            return developer::verify(progress);
        }
        Ok(output)
    })
}

fn users(sdk: &SdkPaths, dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let expected = fs::canonicalize(dir).map_err(io)?;
    for ent in fs::read_dir(&sdk.avd_home).map_err(io)? {
        let path = ent.map_err(io)?.path();
        if path
            .extension()
            .is_none_or(|e| !e.eq_ignore_ascii_case("avd"))
        {
            continue;
        }
        let cfg = fs::read_to_string(path.join("config.ini"))
            .map_err(|_| "无法检查所有实例，已阻止删除")?;
        let mut seen = false;
        for (key, value) in cfg.lines().filter_map(|s| s.split_once('=')) {
            if !key.trim().starts_with("image.sysdir.") {
                continue;
            }
            seen = true;
            let p = Path::new(value.trim());
            let target = match p.strip_prefix("system-images") {
                Ok(rel) => sdk.image_root.join(rel),
                Err(_) => Path::new(&sdk.root).join(p),
            };
            let actual =
                fs::canonicalize(&target).map_err(|_| "有实例的镜像路径无法核实，已阻止删除")?;
            if actual == expected {
                names.push(path.file_stem().unwrap().to_string_lossy().into_owned());
                break;
            }
        }
        if !seen {
            return Err("实例缺少镜像路径，已阻止删除".into());
        }
    }
    Ok(names)
}

fn owned(sdk: &SdkPaths, image: &images::Image) -> bool {
    if image.external
        || image.issue.is_some()
        || image.id != format!("android-{}/{}/x86_64", image.api, image.tag)
    {
        return false;
    }
    let mut path = sdk.image_root.clone();
    for part in image.id.split('/') {
        path.push(part);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if !meta.is_dir() || meta.is_symlink() {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
    }
    true
}
fn local(sdk: &SdkPaths) -> serde_json::Value {
    let mut usage = BTreeMap::new();
    let items = images::catalog(sdk);
    for i in &items {
        if owned(sdk, i) {
            usage.insert(
                &i.id,
                users(sdk, Path::new(&i.path)).unwrap_or_else(|e| vec![e]),
            );
        }
    }
    serde_json::json!({"items":items,"usage":usage,"adb":Path::new(&sdk.adb).is_file(),"engine":Path::new(&sdk.emulator).is_file(),"version":engine_version(sdk).map(|r|r.label())})
}
#[cfg_attr(feature="desktop", tauri::command)]
pub async fn android_local() -> Result<serde_json::Value, String> {
    crate::bridge::async_runtime::spawn_blocking(|| local(&avd::storage_paths()))
        .await
        .map_err(|e| e.to_string())
}
fn remove(sdk: &SdkPaths, id: &str) -> Result<(), String> {
    let _avd = AVD.lock().unwrap();
    let image = images::catalog(sdk)
        .into_iter()
        .find(|i| i.id == id && owned(sdk, i))
        .ok_or("只能删除镜像目录中有效的本地镜像")?;
    let dir = Path::new(&image.path);
    let refs = users(sdk, dir)?;
    if !refs.is_empty() {
        return Err(format!("镜像正在被以下实例使用：{}", refs.join("、")));
    }
    let temp = dir.with_file_name(format!(".removing-{}", crate::store::new_turn_id()));
    fs::rename(dir, &temp).map_err(io)?;
    drop(_avd);
    if let Err(e) = fs::remove_dir_all(&temp) {
        let _ = fs::rename(&temp, dir);
        return Err(io(e));
    }
    Ok(())
}
#[cfg_attr(feature="desktop", tauri::command)]
pub async fn android_remove(id: String) -> Result<(), String> {
    crate::bridge::async_runtime::spawn_blocking(move || remove(&avd::storage_paths(), &id))
        .await
        .map_err(|e| e.to_string())?
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_and_remove_isolated() {
        use std::io::Write;
        let base = std::env::temp_dir().join(crate::store::new_turn_id());
        fs::create_dir(&base).unwrap();
        let home = base.join("instances");
        fs::create_dir(&home).unwrap();
        let sdk = SdkPaths {
            root: base.display().to_string(),
            avd_home: home.display().to_string(),
            image_root: base.join("images"),
            adb: String::new(),
            emulator: String::new(),
        };
        let file = base.join("test.zip");
        let mut w = zip::ZipWriter::new(File::create(&file).unwrap());
        for (name, data) in [
            (
                "source.properties",
                "AndroidVersion.ApiLevel=36\nSystemImage.Abi=x86_64\nSystemImage.TagId=default",
            ),
            ("kernel-ranchu", "k"),
            ("system.img", "s"),
            ("ramdisk.img", "r"),
        ] {
            w.start_file(
                format!("x86_64/{name}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            w.write_all(data.as_bytes()).unwrap()
        }
        w.finish().unwrap();
        let id = "android-36/default/x86_64";
        let dest = destination(&sdk, id);
        let stop = AtomicU8::new(0);
        let unpack_it = |key: &str| install(&file, &dest, key, &stop, &|_, _, _| {});
        assert!(unpack_it("android-35/default/x86_64").is_err());
        assert!(!dest.exists());
        unpack_it(id).unwrap();
        assert!(unpack_it(id).is_err());
        assert!(remove(&sdk, "../").is_err());
        let avd = home.join("test.avd");
        fs::create_dir(&avd).unwrap();
        let config = avd.join("config.ini");
        for dir in [format!("system-images/{id}/"), dest.display().to_string()] {
            fs::write(&config, format!("image.sysdir.1={dir}\n")).unwrap();
            assert!(remove(&sdk, id).is_err());
            assert_eq!(users(&sdk, &dest).unwrap(), vec!["test"]);
        }
        fs::remove_dir_all(&avd).unwrap();
        remove(&sdk, id).unwrap();
        assert!(!dest.exists());
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn stable_host_plan() {
        let xml = r#"<repository><license id="sdk">terms</license><remotePackage path="emulator"><revision><major>37</major></revision><channelRef ref="channel-0"/><uses-license ref="sdk"/><archives><archive><host-os>linux</host-os><complete><size>5</size><url>linux.zip</url><checksum>0000000000000000000000000000000000000000</checksum></complete></archive><archive><host-os>windows</host-os><complete><size>4</size><url>win.zip</url><checksum>0000000000000000000000000000000000000000</checksum></complete></archive></archives></remotePackage></repository>"#;
        let items = parse(xml, "").unwrap();
        let archive = if cfg!(windows) { "win.zip" } else { "linux.zip" };
        assert_eq!(items[0].package.url, format!("{BASE}{archive}"));
        assert_eq!(items[0].license, "terms");
        assert!(parse(&xml.replace("channel-0", "channel-2"), "").is_err());
        assert!(parse(&xml.replace(archive, "../bad.zip"), "").is_err());
        let temp = std::env::temp_dir().join(crate::store::new_turn_id());
        let sdk = SdkPaths {
            root: temp.display().to_string(),
            adb: temp.join("platform-tools/adb.exe").display().to_string(),
            emulator: temp.join("emulator/emulator.exe").display().to_string(),
            image_root: temp.join("images"),
            avd_home: String::new(),
        };
        let mut adb = items[0].clone();
        adb.id = "platform-tools".into();
        let mut image = items[0].clone();
        image.id = "android-36/default/x86_64".into();
        let catalog = [items[0].clone(), adb, image.clone()];
        let ids = |key: &str| {
            resolve(&sdk, key, &catalog)
                .unwrap()
                .into_iter()
                .map(|i| i.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&image.id),
            ["platform-tools", "emulator", image.id.as_str()]
        );
        assert_eq!(ids("platform-tools"), ["platform-tools"]);
        assert!(resolve(&sdk, "unknown", &catalog).is_err());
        let mut other = items.clone();
        other[0].license.push('!');
        assert_ne!(ticket(&items), ticket(&other));
    }
    #[test]
    fn official_catalog() {
        let Some(base) = std::env::var_os("QG_REPO_FIXTURE") else {
            return;
        };
        for (folder, name) in SOURCES {
            let file = Path::new(&base).join(format!("qg-{}{}", folder.replace('/', "-"), name));
            let items = parse(&fs::read_to_string(file).unwrap(), folder).unwrap();
            println!("{folder}: {} items", items.len());
            if folder.is_empty() {
                let dev = parse_for(
                    &fs::read_to_string(Path::new(&base).join("qg-repository2-3.xml")).unwrap(),
                    "",
                    true,
                )
                .unwrap();
                assert_eq!(dev.len(), 2);
                assert_eq!(items.len(), 2);
                assert!(items.iter().all(|i| i.package.url.contains(if cfg!(windows) { "win" } else { "linux" })))
            } else {
                assert!(items.iter().any(|i| i.api == 36));
            }
        }
    }
    #[test]
    fn loopback_catalog_fetch_and_error_bounds() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let xml = r#"<repository><license id="sdk">terms</license><remotePackage path="platform-tools"><revision><major>35</major></revision><channelRef ref="channel-0"/><uses-license ref="sdk"/><archives><archive><host-os>windows</host-os><complete><size>8</size><url>tools.zip</url><checksum>0123456789abcdef0123456789abcdef01234567</checksum></complete></archive><archive><host-os>linux</host-os><complete><size>8</size><url>tools-linux.zip</url><checksum>0123456789abcdef0123456789abcdef01234567</checksum></complete></archive></archives></remotePackage></repository>"#;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let body_xml = xml.to_string();
        let server = std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                match idx {
                    0 => write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_xml.len(),
                        body_xml
                    )
                    .unwrap(),
                    1 => s
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .unwrap(),
                    _ => s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5000000\r\nConnection: close\r\n\r\n")
                        .unwrap(),
                }
            }
        });

        let fetched = fetch_xml(&format!("{base}/repository2-3.xml"), "repository2-3.xml", Duration::from_secs(3)).unwrap();
        let items = parse(&fetched, "").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "platform-tools");

        let err_503 = fetch_xml(&format!("{base}/repository2-3.xml?key=SECRET"), "repository2-3.xml", Duration::from_secs(3)).unwrap_err();
        assert!(err_503.contains("HTTP 503") && !err_503.contains("SECRET"), "{err_503}");

        let err_big = fetch_xml(&format!("{base}/repository2-3.xml"), "repository2-3.xml", Duration::from_secs(3)).unwrap_err();
        assert!(err_big.contains("4 MiB"), "{err_big}");
        server.join().unwrap();
    }
}
