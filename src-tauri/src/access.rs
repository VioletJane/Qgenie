//! 设备能力仅在当前 ADB 连接内有效。检测不调用 su、不变更设备。
use crate::ui::{Budget, HELPER_PKG, HELPER_SVC};
use std::{
    collections::HashMap,
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Root {
    Available,
    Unavailable,
    #[default]
    Unknown,
}

#[derive(Default, Clone, Debug, serde::Serialize)]
pub struct Capabilities {
    pub root: Root,
    pub shell: bool,
    pub installed: Option<bool>,
    pub enabled: Option<bool>,
    pub version_code: Option<u32>,
    pub version_name: Option<String>,
    pub booted: bool,
}

type Entry = Arc<Mutex<Option<(Instant, Capabilities)>>>;
fn entries() -> &'static Mutex<HashMap<(String, String), Entry>> {
    static MAP: OnceLock<Mutex<HashMap<(String, String), Entry>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}
fn entry(adb: &str, serial: &str) -> Entry {
    entries()
        .lock()
        .unwrap()
        .entry((adb.into(), serial.into()))
        .or_default()
        .clone()
}
pub fn retain_online(online: impl Fn(&str) -> bool) {
    entries().lock().unwrap().retain(|(_, s), _| online(s));
}
pub fn forget(adb: &str, serial: &str) {
    entries()
        .lock()
        .unwrap()
        .remove(&(adb.into(), serial.into()));
}
pub fn no_root(adb: &str, serial: &str) {
    if let Some((_, caps)) = entry(adb, serial).lock().unwrap().as_mut() {
        caps.root = Root::Unavailable;
    }
}

fn adb_cmd(adb: &str, serial: &str, args: &[&str], ms: u64) -> Result<String, String> {
    let mut cmd = Command::new(adb);
    cmd.args(["-s", serial]).args(args);
    let budget = Budget {
        end: Instant::now() + Duration::from_millis(ms),
        ..Default::default()
    };
    let out = budget.output_with_status(&mut cmd)?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success()
        || (!out.stderr.is_empty() && args[0] == "shell" && args[1].starts_with("settings "))
    {
        return Err(format!("{} {}", text, String::from_utf8_lossy(&out.stderr)));
    }
    Ok(text)
}
fn ours(s: &str) -> bool {
    s == HELPER_SVC || s == "com.qgenie.helper/com.qgenie.helper.TreeService"
}
fn parse(text: &str) -> Capabilities {
    let mut caps = Capabilities::default();
    for line in text.lines() {
        match line {
            "root" => {
                caps.shell = true;
                caps.root = Root::Available;
            }
            "shell" => {
                caps.shell = true;
                caps.root = Root::Unavailable;
            }
            "su" => {
                caps.shell = true;
            }
            "installed" => caps.installed = Some(true),
            "missing" => caps.installed = Some(false),
            _ => {
                if line == "booted" {
                    caps.booted = true;
                } else if let Some(s) = line.trim().strip_prefix("versionCode=") {
                    caps.version_code = s.split_whitespace().next().and_then(|v| v.parse().ok());
                } else if let Some(s) = line.trim().strip_prefix("versionName=") {
                    caps.version_name = Some(s.chars().take(32).collect());
                } else if let Some(s) = line.strip_prefix("services=") {
                    caps.enabled = Some(s.split(':').any(ours));
                }
            }
        }
    }
    caps
}
pub fn probe(adb: &str, serial: &str) -> Capabilities {
    let slot = entry(adb, serial);
    let mut stored = slot.lock().unwrap();
    if let Some((at, caps)) = stored.as_ref() {
        if at.elapsed()
            < Duration::from_secs(if caps.shell && caps.booted && caps.installed.is_some() {
                120
            } else {
                10
            })
        {
            return caps.clone();
        }
    }
    let script = format!(
        r#"uid=$(id -u) || exit 1
if [ "$uid" = 0 ]; then echo root; elif command -v su >/dev/null 2>&1; then echo su; else echo shell; fi
if [ "$(getprop sys.boot_completed)" = 1 ]; then echo booted; fi
if pkgs=$(pm list packages {HELPER_PKG}); then
if [ "$pkgs" = "package:{HELPER_PKG}" ]; then
echo installed
dumpsys package {HELPER_PKG} | grep -E '^[[:space:]]*version(Code|Name)=' | head -n 2
elif [ -z "$pkgs" ]; then echo missing; fi
fi
if services=$(settings get secure enabled_accessibility_services); then echo "services=$services"; fi
exit 0"#
    );
    let caps = adb_cmd(adb, serial, &["shell", &script], 2000)
        .map(|s| parse(&s))
        .unwrap_or_default();
    *stored = Some((Instant::now(), caps.clone()));
    caps
}

pub const ROOT_LIMIT: &str = r#"{"ok":false,"error":"root_unavailable","message":"当前连接无 Root 权限。改用普通权限、系统界面或公开接口，必要时说明限制，不要重复提权。"}"#;
impl Capabilities {
    pub fn note(&self, helper: Option<bool>) -> String {
        let mut s=match self.root {
            Root::Unavailable=>"当前连接无 Root 权限。使用普通权限、系统界面或公开接口，受限时说明原因，不要尝试提权。",
            Root::Unknown=>"Root 能力未确认，优先使用普通权限，不要反复尝试提权。",
            Root::Available=>"",
        }.to_string();
        if helper == Some(false) {
            s.push_str("当前使用基础感知，可读系统控件树和截图，不能直接向节点输入文字。助手安装和授权由用户在感知面板管理。");
        }
        if helper == Some(true) && self.version_code.is_some_and(|v| v < 3) {
            s.push_str("助手不支持双指缩放，仅水平滑块可用位置调整。");
        }
        s
    }
}

// 只删除自己的短名或全名。读取异常时绝不能按空列表覆盖。
fn merged(raw: &str, enable: bool) -> Result<String, String> {
    let raw = raw.trim();
    let mut services = Vec::new();
    if raw != "null" && !raw.is_empty() {
        for s in raw.split(':').filter(|s| !s.is_empty()) {
            if !s.contains('/') || s.chars().any(char::is_whitespace) {
                return Err("无法确认已有无障碍服务，未更改设置".into());
            }
            if !ours(s) {
                services.push(s);
            }
        }
    }
    if enable {
        services.push(HELPER_SVC);
    }
    Ok(services.join(":"))
}

fn set_service(adb: &str, serial: &str, enable: bool) -> Result<(), String> {
    let sh = |cmd: &str| adb_cmd(adb, serial, &["shell", cmd], 5000);
    let get = "settings get secure enabled_accessibility_services";
    let old = sh(get)?;
    let next = merged(&old, enable)?;
    if old.split(':').any(ours) != enable {
        if sh(get)? != old {
            return Err("无障碍设置刚刚发生变化，请重试".into());
        }
        sh(&format!(
            "settings put secure enabled_accessibility_services {}",
            crate::debug::shell_quote(&next)
        ))?;
        let after = sh(get)?;
        if after.split(':').any(ours) != enable || merged(&after, enable)? != next {
            return Err("系统未接受无障碍设置".into());
        }
    }
    if enable {
        sh("settings put secure accessibility_enabled 1")?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub enum Action {
    InstallAndEnable,
    Enable,
    Disable,
    Update { automatic: bool },
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct Release {
    pub code: u32,
    pub name: String,
    #[serde(skip_serializing)]
    sha256: String,
}
pub fn release() -> &'static Release {
    static RELEASE: OnceLock<Release> = OnceLock::new();
    RELEASE.get_or_init(|| {
        #[cfg(release_bundle)]
        let meta=include_str!(concat!(env!("OUT_DIR"),"/helper-release.json"));
        #[cfg(not(release_bundle))]
        let meta=include_str!(concat!(env!("OUT_DIR"),"/helper-debug.json"));
        serde_json::from_str(meta).expect("helper metadata")
    })
}
impl Capabilities {
    pub fn outdated(&self) -> bool {
        self.installed == Some(true) && self.version_code.is_some_and(|v| v < release().code)
    }
    pub fn eligible(&self, automatic: bool) -> bool {
        self.outdated() && self.booted && (!automatic || self.enabled == Some(true))
    }
}
pub fn check_emulator(adb: &str, serial: &str, avd: &str) -> Result<(), String> {
    let name = adb_cmd(adb, serial, &["emu", "avd", "name"], 3000)?;
    if name.lines().next().map(str::trim) != Some(avd) {
        return Err("模拟器身份已变化，请重新连接".into());
    }
    Ok(())
}

fn helper_matches(bytes:&[u8])->bool {
    use sha2::{Digest,Sha256};
    Sha256::digest(bytes).iter().map(|b|format!("{b:02X}")).collect::<String>() == release().sha256
}

// A binary-only update can also carry a new Helper. Never overwrite an existing user APK.
fn verified_helper() -> Result<std::path::PathBuf,String> {
    if let Some(path)=crate::preinstall::find_any_helper_apk() {
        if std::fs::read(&path).is_ok_and(|bytes|helper_matches(&bytes)) { return Ok(path.into()); }
    }
    #[cfg(release_bundle)]
    {
        use std::io::Write;
        let bytes=include_bytes!(concat!(env!("OUT_DIR"),"/helper.apk"));
        let dir=crate::paths::cache().join("helper");
        std::fs::create_dir_all(&dir).map_err(|e|e.to_string())?;
        let path=dir.join(format!("{}.apk",release().sha256));
        match std::fs::File::create_new(&path) {
            Ok(mut file)=>file.write_all(bytes).map_err(|e|e.to_string())?,
            Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>(),
            Err(e)=>return Err(e.to_string()),
        }
        if std::fs::read(&path).is_ok_and(|b|helper_matches(&b)) {return Ok(path);}
    }
    Err("感知助手缺失或摘要不符，请检查 runtime/helper.apk".into())
}

fn upgrade(adb: &str, serial: &str, automatic: bool) -> Result<(), String> {
    let path=verified_helper()?;
    forget(adb, serial);
    let before = probe(adb, serial);
    if !before.eligible(automatic) {
        return Err("设备或版本已变化，请重新检查助手状态".into());
    }
    let output = adb_cmd(
        adb,
        serial,
        &["install", "-r", &path.to_string_lossy()],
        60000,
    )
    .unwrap_or_else(|e| e);
    if !output.lines().any(|line| line.trim() == "Success") {
        if output.contains("UPDATE_INCOMPATIBLE") || output.contains("signatures do not match") {
            return Err("助手签名不一致，已保留旧版。如需从调试版迁移，请手动卸载旧助手，再安装并重新授权。".into());
        }
        return Err(format!(
            "助手更新未确认，请刷新检查。{}",
            output.chars().take(180).collect::<String>()
        ));
    }
    forget(adb, serial);
    let after = probe(adb, serial);
    if after.version_code != Some(release().code) {
        return Err("安装后版本未确认，请重新检查".into());
    }
    if before.enabled == Some(true) && after.enabled != Some(true) {
        return Err("助手已更新，请在设备上确认无障碍服务状态".into());
    }
    Ok(())
}

pub fn configure(adb: &str, serial: &str, action: Action) -> Result<(), String> {
    // 防止首次预装和手动操作同时读改同一设备的服务列表。
    static BUSY: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let busy = BUSY.get_or_init(Default::default);
    if !busy.lock().unwrap().insert(serial.into()) {
        return Err("设备正在配置感知，请稍后重试".into());
    }
    let result = configure_inner(adb, serial, action);
    forget(adb, serial);
    busy.lock().unwrap().remove(serial);
    result
}
fn configure_inner(adb: &str, serial: &str, action: Action) -> Result<(), String> {
    if let Action::Update { automatic } = action {
        return upgrade(adb, serial, automatic);
    }
    let enable = action != Action::Disable;
    if enable {
        let packages = adb_cmd(
            adb,
            serial,
            &["shell", &format!("pm list packages {HELPER_PKG}")],
            5000,
        )?;
        if packages.lines().any(|s| !s.starts_with("package:")) {
            return Err("无法确认设备上的助手安装状态，未安装".into());
        }
        if !packages
            .lines()
            .any(|s| s == format!("package:{HELPER_PKG}"))
        {
            if action != Action::InstallAndEnable {
                return Err("助手已卸载，请重新打开感知面板确认安装".into());
            }
            let path = verified_helper()?;
            let result = adb_cmd(adb, serial, &["install", &path.to_string_lossy()], 60000)?;
            if !result.lines().any(|s| s.trim() == "Success") {
                return Err(format!("助手安装失败：{result}"));
            }
        }
    }
    if enable {
        // 新装应用可能尚处于 stopped 状态。助手的空 Activity 会立即退出。
        let _ = adb_cmd(
            adb,
            serial,
            &["shell", &format!("am start -n {HELPER_PKG}/.MainActivity")],
            4000,
        );
    }
    set_service(adb, serial, enable).map_err(|e| {
        format!(
            "请在设备的「设置 → 无障碍」中手动{} Qgenie Helper。{e}",
            if enable { "开启" } else { "关闭" }
        )
    })?;
    if enable {
        for _ in 0..8 {
            if crate::ui::ping(adb, serial) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(180));
        }
        return Err(
            "助手尚未连接，请在设备的无障碍设置中确认 Qgenie Helper 已开启。仍可使用基础感知。"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn helper_integrity() {
        assert!(!helper_matches(b"not an APK"));
        #[cfg(release_bundle)]
        assert!(helper_matches(include_bytes!(concat!(env!("OUT_DIR"),"/helper.apk"))));
    }
    #[test]
    fn versions_and_update_policy() {
        let mut c=parse(&format!("shell\nbooted\ninstalled\n    versionCode=2 minSdk=29\n    versionName=1.1\nservices={HELPER_SVC}"));
        assert_eq!(c.version_name.as_deref(), Some("1.1"));
        assert!(c.eligible(true));
        assert!(c.note(Some(true)).contains("缩放"));
        c.enabled = Some(false);
        assert!(!c.eligible(true));
        assert!(c.eligible(false));
        for v in [None, Some(release().code), Some(release().code + 1)] {
            c.version_code = v;
            assert!(!c.eligible(false));
        }
        assert!(!parse("shell\nbooted\nmissing").eligible(true));
    }
    #[test]
    fn enabled_services_preserved() {
        let other = "reader/.Reader:other/other.Svc";
        let both = merged(other, true).unwrap();
        assert_eq!(both, format!("{other}:{HELPER_SVC}"));
        assert_eq!(merged(&both, true).unwrap(), both);
        assert_eq!(merged(&both, false).unwrap(), other);
        assert_eq!(
            merged("com.qgenie.helper/com.qgenie.helper.TreeService", false).unwrap(),
            ""
        );
        assert_eq!(merged("null", true).unwrap(), HELPER_SVC);
        assert!(merged("Permission denial", true).is_err());
    }
    #[test]
    fn capability_probe_distinguishes_absence_from_unknown() {
        let c = parse("shell\nmissing\nservices=null");
        assert_eq!(c.root, Root::Unavailable);
        assert_eq!(c.installed, Some(false));
        assert!(c.note(Some(false)).contains("基础感知"));
        assert_eq!(parse("su").root, Root::Unknown);
        assert_eq!(parse("").installed, None);
        let c = parse(&format!(
            "root\ninstalled\nservices=other/.Svc:{HELPER_SVC}"
        ));
        assert_eq!(c.enabled, Some(true));
        assert_eq!(c.root, Root::Available);
        assert!(c.note(Some(true)).is_empty());
    }
    #[test]
    fn disconnect_forgets_denial() {
        let a = entry("mock", "access-test-a");
        let b = entry("mock", "access-test-b");
        *a.lock().unwrap() = Some((Instant::now(), parse("su")));
        no_root("mock", "access-test-a");
        assert_eq!(probe("mock", "access-test-a").root, Root::Unavailable);
        retain_online(|s| s != "access-test-a");
        assert!(!Arc::ptr_eq(&a, &entry("mock", "access-test-a")));
        assert!(Arc::ptr_eq(&b, &entry("mock", "access-test-b")));
    }
}
