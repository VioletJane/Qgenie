//! All persistent paths are scoped to this copy of Qgenie.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static ROOT: OnceLock<PathBuf> = OnceLock::new();

#[cfg(all(feature="server",not(feature="desktop")))]
pub(crate) fn init_with_home(home: PathBuf) -> Result<(), String> {
    if !home.is_absolute() { return Err("服务目录必须为绝对路径".into()); }
    ROOT.set(home).map_err(|_| "服务目录已初始化")?;
    init()
}

pub fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        if cfg!(test) {
            return std::env::temp_dir().join(format!("qgenie-tests-{}", std::process::id()));
        }
        if let Some(dir) = std::env::var_os("QGENIE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return dir;
        }
        let exe = std::env::current_exe().expect("无法确定程序路径");
        let home = exe.parent().unwrap();
        #[cfg(debug_assertions)]
        if home == Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug") {
            return Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .to_owned();
        }
        home.to_owned()
    })
}
pub fn data() -> PathBuf {
    root().join("data")
}
pub fn config() -> PathBuf {
    data().join("config")
}
pub fn agent() -> PathBuf {
    data().join("agent")
}
pub fn runtime() -> PathBuf {
    root().join("runtime")
}
pub fn plugins() -> PathBuf {
    root().join("plugins")
}
pub fn cache() -> PathBuf {
    root().join("cache")
}
pub fn logs() -> PathBuf {
    root().join("logs")
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Storage {
    instances: Option<PathBuf>,
    images: Option<PathBuf>,
    sdk: Option<PathBuf>,
}
fn file() -> PathBuf {
    config().join("storage.json")
}
fn read() -> Result<Storage, String> {
    match fs::read(file()) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("storage.json 格式错误：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Storage::default()),
        Err(e) => Err(e.to_string()),
    }
}
fn active() -> &'static Storage {
    static STORAGE: OnceLock<Storage> = OnceLock::new();
    STORAGE.get_or_init(|| read().expect("无法读取存储配置"))
}
fn resolve(p: &Option<PathBuf>, default: &str) -> PathBuf {
    root().join(p.as_deref().unwrap_or_else(|| Path::new(default)))
}
pub fn instances() -> PathBuf {
    resolve(&active().instances, "instances")
}
pub fn sdk() -> PathBuf {
    resolve(&active().sdk, "runtime/android")
}
pub fn images() -> PathBuf {
    resolve(&active().images, "images")
}
pub fn init() -> Result<(), String> {
    read()?;
    for d in [config(), instances(), images()] {
        fs::create_dir_all(&d).map_err(|e| format!("无法创建 {}：{e}", d.display()))?;
    }
    // WebView2 appends EBWebView under its user data folder.
    #[cfg(feature="desktop")]
    {
        let profile = data().join("webview");
        fs::create_dir_all(&profile).map_err(|e|format!("无法创建 {}：{e}",profile.display()))?;
        std::env::set_var("WEBVIEW2_USER_DATA_FOLDER",profile);
    }
    Ok(())
}

#[cfg_attr(feature="desktop", tauri::command)]
pub fn set_storage_dir(kind: String, path: Option<String>) -> Result<PathBuf, String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap();
    let mut next = read()?;
    let (slot, default) = match kind.as_str() {
        "instances" => (&mut next.instances, "instances"),
        "images" => (&mut next.images, "images"),
        "sdk" => (&mut next.sdk, "runtime/android"),
        _ => return Err("未知目录".into()),
    };
    *slot = match path {
        None => None,
        Some(s) => {
            let p = PathBuf::from(s);
            if !p.is_absolute()
                || !p.is_dir()
                || p.components()
                    .any(|v| matches!(v, std::path::Component::ParentDir))
            {
                return Err("请选择有效的本地目录".into());
            }
            if kind == "sdk"
                && (!p.join("platform-tools").join(crate::platform::executable("adb")).is_file()
                    || !p.join("emulator").join(crate::platform::executable("emulator")).is_file())
            {
                return Err(
                    "SDK 目录需包含 platform-tools 下的 adb 和 emulator 下的模拟器程序".into(),
                );
            }
            Some(p.strip_prefix(root()).unwrap_or(&p).to_owned())
        }
    };
    let dest = resolve(slot, default);
    let dirs = [
        resolve(&next.instances, "instances"),
        resolve(&next.images, "images"),
        resolve(&next.sdk, "runtime/android"),
    ];
    let canonical = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    for (i, d) in dirs.iter().enumerate() {
        let c = canonical(d);
        if c == canonical(root())
            || c.starts_with(canonical(&data()))
            || c.starts_with(canonical(&plugins()))
            || dirs[..i].iter().any(|other| canonical(other) == c)
        {
            return Err("请选择单独的目录，避免与程序数据或其他目录混用".into());
        }
    }
    let tmp = file().with_extension("tmp");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?,
    )
    .and_then(|_| fs::rename(tmp, file()))
    .map_err(|e| e.to_string())?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_paths_are_relative_and_changes_wait_for_restart() {
        fs::create_dir_all(config()).unwrap();
        let local = root().join("自选镜像");
        fs::create_dir_all(&local).unwrap();
        let current = images();
        let set = |s: &str, p: &Path| set_storage_dir(s.into(), Some(p.display().to_string()));
        assert!(set("sdk", &local).is_err());
        assert!(set("instances", &data()).is_err());
        assert!(set("invalid", &local).is_err());
        assert_eq!(set("images", &local).unwrap(), local);
        assert_eq!(read().unwrap().images.unwrap(), PathBuf::from("自选镜像"));
        assert!(set("instances", &local).is_err());
        assert_eq!(images(), current);
        assert_eq!(
            set_storage_dir("images".into(), None).unwrap(),
            root().join("images")
        );
        assert!(read().unwrap().images.is_none());
    }
}
