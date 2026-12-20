//! 仅读取本地手动快照元数据。所有变更经模拟器控制台完成，不直接操作磁盘镜像。
use super::{valid_name, SdkPaths};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, UNIX_EPOCH},
};

#[derive(serde::Serialize, Debug)]
pub struct Entry {
    id: String,
    label: String,
    modified: u64,
    ready: bool,
}

static BUSY: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
pub struct Guard(String);
impl Guard {
    pub fn take(name: &str) -> Result<Self, String> {
        let key = name.to_ascii_lowercase();
        if !BUSY.lock().unwrap().insert(key.clone()) {
            return Err("该实例正在处理其他操作，请稍后重试".into());
        }
        Ok(Self(key))
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        BUSY.lock().unwrap().remove(&self.0);
    }
}

fn manual(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        );
    !reserved
        && valid_name(id)
        && !id.starts_with(['.', '-'])
        && !id.ends_with('.')
        && !id.eq_ignore_ascii_case("default_boot")
        && !id.eq_ignore_ascii_case("quickboot")
}

// 非 ASCII 名字用可逆的目录名，避免不同 adb / 控制台版本对空格和中文的处理差异。
fn encode(label: &str) -> Result<String, String> {
    if label.is_empty()
        || label.trim() != label
        || label
            .chars()
            .any(|c| !c.is_alphanumeric() && !" _-.".contains(c))
    {
        return Err("名称可使用中文、字母、数字、空格、点、横线和下划线".into());
    }
    let id = if label.is_ascii() && !label.contains(' ') {
        if label.to_ascii_lowercase().starts_with("qg64_") {
            return Err("qg64_ 为保留前缀".into());
        }
        label.to_owned()
    } else {
        format!("qg64_{}", URL_SAFE_NO_PAD.encode(label))
    };
    if !manual(&id) {
        return Err("快照名过长或为保留名称，请换一个短名称".into());
    }
    Ok(id)
}
fn label_of(id: &str) -> String {
    id.strip_prefix("qg64_")
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|s| encode(s).as_deref() == Ok(id))
        .unwrap_or_else(|| id.to_owned())
}

fn directory(sdk: &SdkPaths, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) || name == "." || name == ".." || sdk.avd_home.is_empty() {
        return Err("无效的本地模拟器名称或目录".into());
    }
    let home = Path::new(&sdk.avd_home);
    let dir = fs::read_to_string(home.join(format!("{name}.ini")))
        .ok()
        .and_then(|ini| {
            ini.lines()
                .find_map(|s| s.strip_prefix("path=").map(|p| PathBuf::from(p.trim())))
        })
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(format!("{name}.avd")));
    if !dir.join("config.ini").is_file() {
        return Err("未找到该本地模拟器的配置".into());
    }
    Ok(dir.join("snapshots"))
}

fn list(dir: &Path) -> Result<Vec<Entry>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("无法读取快照目录：{e}")),
    };
    let mut rows = Vec::new();
    for item in entries {
        let item = item.map_err(|e| e.to_string())?;
        let id = item.file_name().to_string_lossy().into_owned();
        if !manual(&id) || !item.file_type().map_err(|e| e.to_string())?.is_dir() {
            continue;
        }
        let path = item.path();
        let meta = fs::metadata(path.join("snapshot.pb")).ok();
        let ready = meta.as_ref().is_some_and(|m| m.is_file() && m.len() > 0)
            && !path.join("ram.img.dirty").exists();
        let modified = meta
            .or_else(|| item.metadata().ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        rows.push(Entry {
            label: label_of(&id),
            id,
            modified,
            ready,
        });
    }
    rows.sort_by_key(|e| std::cmp::Reverse(e.modified));
    Ok(rows)
}

fn console(adb: &str, serial: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(adb);
    cmd.args(["-s", serial, "emu", "avd"]).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut budget = crate::ui::Budget::default();
    budget.end = Instant::now() + Duration::from_secs(if args == ["name"] { 5 } else { 120 });
    let output = budget
        .output(&mut cmd)
        .map_err(|e| format!("控制台未确认结果，请刷新列表核对。{e}"))?;
    reply(&String::from_utf8_lossy(&output))
}

fn reply(text: &str) -> Result<String, String> {
    if let Some(err) = text.lines().map(str::trim).find(|s| {
        *s == "KO" || s.starts_with("KO:") || s.starts_with("ERROR:") || s.starts_with("Error:")
    }) {
        return Err(format!("模拟器拒绝操作：{err}"));
    }
    if text.trim().lines().last().map(str::trim) != Some("OK") {
        return Err(format!("模拟器未返回确认，请刷新核对。{}", text.trim()));
    }
    Ok(text.trim().strip_suffix("OK").unwrap().trim().to_string())
}

pub fn manage(
    sdk: &SdkPaths,
    name: &str,
    serial: &str,
    action: &str,
    target: &str,
) -> Result<Vec<Entry>, String> {
    let dir = directory(sdk, name)?;
    if action == "list" {
        return list(&dir);
    }
    let _busy = Guard::take(name)?;
    if !serial
        .strip_prefix("emulator-")
        .and_then(|s| s.parse::<u16>().ok())
        .is_some_and(|n| serial == format!("emulator-{n}") && n > 0)
    {
        return Err("请先启动本地模拟器".into());
    }
    let _lease = crate::plugin_agent::ARBITER.reserve_snapshot(serial)?;
    change(&dir, name, action, target, |args| {
        console(&sdk.adb, serial, args)
    })?;
    if action == "load" {
        crate::ui::close_forwards(Some(serial));
    }
    let rows = list(&dir)?;
    if action == "save" && !rows.iter().any(|e| e.label == target && e.ready) {
        return Err("尚未检测到完整的快照，请稍后刷新确认".into());
    }
    Ok(rows)
}

fn change(
    dir: &Path,
    name: &str,
    action: &str,
    target: &str,
    mut send: impl FnMut(&[&str]) -> Result<String, String>,
) -> Result<(), String> {
    let id = match action {
        "save" => encode(target)?,
        "load" | "delete" if manual(target) => target.to_string(),
        _ => return Err("不支持的操作或快照名称".into()),
    };
    if send(&["name"])? != name {
        return Err("模拟器连接已变化，请重新打开快照管理".into());
    }
    let entries = list(dir)?;
    if action == "save" {
        if dir.join(&id).try_exists().map_err(|e| e.to_string())?
            || entries.iter().any(|e| e.label.eq_ignore_ascii_case(target))
        {
            return Err("同名快照已存在，请换个名称".into());
        }
    } else {
        let row = entries
            .iter()
            .find(|e| e.id == id)
            .ok_or("快照已不存在，请刷新列表")?;
        if action == "load" && !row.ready {
            return Err("该快照未写完，不能恢复".into());
        }
    }
    send(&["snapshot", action, &id])?;
    if action == "delete" && dir.join(id).try_exists().map_err(|e| e.to_string())? {
        return Err("快照仍在目录中，请稍后刷新确认".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 控制台仅接受明确确认且保留实例名() {
        assert_eq!(reply("KOKO\r\nOK\r\n").unwrap(), "KOKO");
        assert_eq!(reply("OK\n").unwrap(), "");
        for s in ["", "KO: cannot save\nOK", "ERROR: missing", "timeout"] {
            assert!(reply(s).is_err());
        }
    }

    #[test]
    fn 快照名称隔离系统保留项和路径() {
        for bad in [
            "",
            "DEFAULT_BOOT",
            "CON",
            "Lpt1.foo",
            "quickboot",
            "../foo",
            "a/b",
            "hi\nkill",
            "-test",
            "..",
            "qg64_test",
        ] {
            assert!(encode(bad).is_err(), "{bad}");
        }
        for good in ["系统初始状态", "测试 01", "snap-20261214"] {
            assert_eq!(label_of(&encode(good).unwrap()), good);
        }
    }

    #[test]
    fn 快照操作互斥且不影响其他实例() {
        let g = Guard::take("GuardA").unwrap();
        assert!(Guard::take("guarda").is_err());
        assert!(Guard::take("GuardB").is_ok());
        drop(g);
        assert!(Guard::take("GuardA").is_ok());
    }

    #[test]
    fn 离线可查看且不向真机或远程设备发指令() {
        let home = std::env::temp_dir().join(crate::store::new_turn_id());
        let dir = home.join("Pixel.avd");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.ini"), "").unwrap();
        let sdk = SdkPaths {
            image_root: std::path::PathBuf::new(),
            root: String::new(),
            emulator: String::new(),
            adb: String::new(),
            avd_home: home.to_string_lossy().into_owned(),
        };
        assert!(manage(&sdk, "Pixel", "", "list", "").unwrap().is_empty());
        for serial in ["", "usb123", "127.0.0.1:5555", "emulator-123 x"] {
            assert!(manage(&sdk, "Pixel", serial, "save", "snap")
                .unwrap_err()
                .contains("本地模拟器"));
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn 模拟控制台保存恢复删除与防覆盖() {
        let dir = std::env::temp_dir().join(crate::store::new_turn_id());
        fs::create_dir_all(dir.join("default_boot")).unwrap();
        let id = encode("安装前").unwrap();
        let file = dir.join(&id);
        let fake = |args: &[&str]| -> Result<String, String> {
            match args {
                ["name"] => return Ok("Pixel".into()),
                ["snapshot", "save", key] if *key == id => {
                    fs::create_dir(&file).unwrap();
                    fs::write(file.join("snapshot.pb"), [1; 128]).unwrap();
                }
                ["snapshot", "load", key] if *key == id => {}
                ["snapshot", "delete", key] if *key == id => fs::remove_dir_all(&file).unwrap(),
                _ => panic!("unexpected {args:?}"),
            }
            Ok(String::new())
        };
        change(&dir, "Pixel", "save", "安装前", fake).unwrap();
        let rows = list(&dir).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ready && rows[0].label == "安装前");
        assert!(change(&dir, "Pixel", "save", "安装前", fake).is_err());
        assert!(change(&dir, "Other", "delete", &id, fake).is_err());
        assert!(change(&dir, "Pixel", "delete", "default_boot", fake).is_err());
        change(&dir, "Pixel", "load", &id, fake).unwrap();
        fs::write(file.join("ram.img.dirty"), "").unwrap();
        assert!(change(&dir, "Pixel", "load", &id, fake).is_err());
        change(&dir, "Pixel", "delete", &id, fake).unwrap();
        assert!(list(&dir).unwrap().is_empty() && dir.join("default_boot").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
