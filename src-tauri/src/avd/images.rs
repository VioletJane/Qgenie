//! SDK 镜像按精确包名选择。本地目录只记录引用，不向 SDK 或用户的镜像写入文件。
use super::{cfg_value, scan_images, NewAvdSpec, SdkPaths};
use serde::Serialize;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize)]
pub struct Image {
    pub id: String,
    pub api: String,
    pub tag: String,
    pub abi: String,
    pub release: String,
    pub path: String,
    pub external: bool,
    pub issue: Option<String>,
}

fn props(dir: &Path, name: &str) -> Result<String, String> {
    let path = dir.join(name);
    match fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Ok(m) if m.is_file() && m.len() <= 1024 * 1024 => {
            fs::read_to_string(path).map_err(|e| format!("读取 {name} 失败：{e}"))
        }
        _ => Err(format!("无法读取 {name}，请检查镜像目录")),
    }
}
fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}
pub(crate) fn inspect(dir: &Path, sdk_id: Option<&str>) -> Result<Image, String> {
    if !dir.is_dir() {
        return Err("镜像目录不存在或已移动".into());
    }
    let src = props(dir, "source.properties")?;
    let build = props(dir, "build.prop")?;
    let parts: Vec<_> = sdk_id.unwrap_or("").split('/').collect();
    if sdk_id.is_some() && !parts[0].starts_with("android-") {
        return Err("SDK 镜像目录名应为 android-<API>".into());
    }
    let field = |keys: [Option<&str>; 3], label: &str| -> Result<String, String> {
        let mut values = keys.into_iter().flatten();
        let first = values.next().ok_or_else(|| {
            format!("缺少{label}，请选择包含 source.properties 或 build.prop 的完整镜像目录")
        })?;
        if values.any(|v| v != first) {
            return Err(format!("镜像的{label}与目录或元数据不一致"));
        }
        Ok(first.into())
    };
    let api = field(
        [
            parts[0].strip_prefix("android-"),
            value(&src, "AndroidVersion.ApiLevel"),
            value(&build, "ro.build.version.sdk"),
        ],
        "API 级别",
    )?;
    let abi = field(
        [
            parts.get(2).copied(),
            value(&src, "SystemImage.Abi"),
            value(&build, "ro.product.cpu.abi"),
        ],
        "架构",
    )?;
    let tag_id = value(&src, "SystemImage.TagId");
    let tag = match (parts.get(1), tag_id) {
        (None, None) => "custom".into(),
        (sdk_tag, tag) => field([sdk_tag.copied(), tag, None], "镜像类型")?,
    };
    if !api.bytes().all(|b| b.is_ascii_digit())
        || api.parse::<u16>().unwrap_or(0) == 0
        || !super::valid_name(&tag)
        || tag.starts_with('.')
    {
        return Err("镜像 API 或类型无效".into());
    }
    if abi != "x86_64" {
        return Err(format!("当前仅支持 x86_64，所选镜像为 {abi}"));
    }
    let present =
        |file: &str| fs::metadata(dir.join(file)).is_ok_and(|m| m.is_file() && m.len() > 0);
    for group in [
        &["kernel-ranchu", "kernel-ranchu-64", "kernel-qemu"][..],
        &["ramdisk.img"],
        &["system.img", "system.img.qcow2", "super.img"],
    ] {
        if !group.iter().any(|f| present(f)) {
            return Err(format!("镜像目录缺少有效的 {}", group.join(" / ")));
        }
    }
    let release = value(&build, "ro.build.version.release")
        .unwrap_or_default()
        .to_string();
    let path = dir
        .to_str()
        .filter(|s| !s.contains(['\r', '\n']))
        .ok_or("镜像路径不受支持")?
        .to_owned();
    Ok(Image {
        id: sdk_id.unwrap_or_default().into(),
        api,
        abi,
        tag,
        release,
        path,
        external: sdk_id.is_none(),
        issue: None,
    })
}

fn refs(sdk: &SdkPaths) -> PathBuf {
    Path::new(&sdk.avd_home).join("qgenie-images")
}

pub fn catalog(sdk: &SdkPaths) -> Vec<Image> {
    let mut result = Vec::new();
    let mut push = |id: String, dir: PathBuf, external: bool| {
        let mut item =
            inspect(&dir, (!external).then_some(id.as_str())).unwrap_or_else(|issue| Image {
                id: String::new(),
                api: String::new(),
                tag: String::new(),
                abi: String::new(),
                release: String::new(),
                path: dir.display().to_string(),
                external,
                issue: Some(issue),
            });
        item.id = id;
        result.push(item);
    };
    let base = &sdk.image_root;
    for id in scan_images(base) {
        let dir = base.join(&id);
        push(id, dir, false);
    }
    if !sdk.avd_home.is_empty() {
        if let Ok(files) = fs::read_dir(refs(sdk)) {
            for f in files.flatten() {
                let key = f.file_name().to_string_lossy().to_string();
                if !key.ends_with(".txt")
                    || !f.metadata().is_ok_and(|m| m.is_file() && m.len() < 32768)
                {
                    continue;
                }
                if let Ok(s) = fs::read_to_string(f.path()) {
                    let dir = PathBuf::from(s.trim());
                    if dir.is_absolute() {
                        push(format!("local:{key}"), dir, true);
                    }
                }
            }
        }
    }
    result.sort_by(|a, b| {
        b.api
            .parse::<u16>()
            .unwrap_or(0)
            .cmp(&a.api.parse::<u16>().unwrap_or(0))
            .then(a.id.cmp(&b.id))
    });
    result
}

/// 仅桌面原生选择器可新增引用，WebUI 只可选择已有 ID。
pub fn register(sdk: &SdkPaths, dir: &Path) -> Result<String, String> {
    if sdk.avd_home.is_empty() || !dir.is_absolute() {
        return Err("请先配置 AVD 目录并选择本地镜像目录".into());
    }
    let canonical = fs::canonicalize(dir).map_err(|e| format!("无法打开镜像目录：{e}"))?;
    if let Some(i) = catalog(sdk)
        .into_iter()
        .find(|i| fs::canonicalize(&i.path).is_ok_and(|p| p == canonical))
    {
        return match i.issue {
            Some(e) => Err(e),
            None => Ok(i.id),
        };
    }
    let image = inspect(dir, None)?;
    let parent = refs(sdk);
    fs::create_dir_all(&parent).map_err(|e| format!("无法创建镜像引用目录：{e}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let key = format!("{now}.txt");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(parent.join(&key))
        .map_err(|e| format!("无法添加镜像引用：{e}"))?;
    file.write_all(image.path.as_bytes())
        .map_err(|e| format!("保存镜像引用失败：{e}"))?;
    Ok(format!("local:{key}"))
}

pub(super) fn selected(sdk: &SdkPaths, spec: &NewAvdSpec) -> Result<Image, String> {
    let tag = if spec.tag == "aosp" && spec.image_id.is_none() {
        "default"
    } else {
        &spec.tag
    };
    let id = spec
        .image_id
        .clone()
        .unwrap_or_else(|| format!("android-{}/{tag}/{}", spec.api, spec.abi));
    let img = catalog(sdk)
        .into_iter()
        .find(|i| i.id == id)
        .ok_or("所选镜像已不存在，请重新探测后选择")?;
    if let Some(e) = img.issue {
        return Err(e);
    }
    if img.api != spec.api || img.tag != tag || img.abi != spec.abi {
        return Err("镜像信息已变化，请重新选择".into());
    }
    Ok(img)
}

// 实例自带完整路径，启动不依赖目录索引，目录失效时在处理快照之前停止。
pub fn external_dir(sdk: &SdkPaths, name: &str) -> Result<Option<PathBuf>, String> {
    let Some(path) = cfg_value(sdk, name, "image.sysdir.1") else {
        return Ok(None);
    };
    // Older AVDs store a Windows-style SDK-relative path even on Unix.
    let dir = if path.starts_with("system-images\\") || path.starts_with("system-images/") {
        PathBuf::from(path.replace('\\', "/"))
    } else {
        PathBuf::from(path)
    };
    if let Ok(rel) = dir.strip_prefix("system-images") {
        if rel.components().count()!=3 || !rel.components().all(|c|matches!(c,std::path::Component::Normal(_))){
            return Err("实例的镜像路径无效".into());
        }
        let managed = sdk.image_root.join(rel);
        inspect(&managed, Some(&rel.to_string_lossy().replace('\\', "/")))
            .map_err(|e|format!("{e}（{}）",managed.display()))?;
        return Ok(Some(managed));
    }
    if !dir.is_absolute() || cfg_value(sdk, name, "qgenie.external").as_deref() != Some("yes") {
        return Ok(None);
    }
    let image = inspect(&dir, None).map_err(|e| format!("{e}（{}）", dir.display()))?;
    for (key, want) in [
        ("target", format!("android-{}", image.api)),
        ("tag.id", image.tag),
        ("abi.type", image.abi),
    ] {
        if cfg_value(sdk, name, key).as_ref() != Some(&want) {
            return Err("引用的镜像版本或架构已变化，请恢复原镜像目录".into());
        }
    }
    Ok(Some(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avd::{create_avd, read_avd};
    fn fixture(label: &str) -> (SdkPaths, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "qg-img-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = base.join("avd");
        fs::create_dir_all(&home).unwrap();
        (
            SdkPaths {
                image_root: base.join("system-images"),
                avd_home: home.display().to_string(),
                root: base.display().to_string(),
                emulator: String::new(),
                adb: String::new(),
            },
            base,
        )
    }
    fn seed(dir: &Path, api: u32) {
        fs::create_dir_all(dir).unwrap();
        for f in ["kernel-ranchu", "system.img", "ramdisk.img"] {
            fs::write(dir.join(f), b"fixture").unwrap();
        }
        fs::write(
            dir.join("source.properties"),
            format!(
                "AndroidVersion.ApiLevel={api}\nSystemImage.TagId=default\nSystemImage.Abi=x86_64"
            ),
        )
        .unwrap();
        fs::write(dir.join("build.prop"),format!("ro.build.version.sdk={api}\nro.build.version.release=15\nro.product.cpu.abi=x86_64")).unwrap();
    }
    fn spec() -> NewAvdSpec {
        serde_json::from_value(serde_json::json!({"name":"img_test_35","tag":"default","api":"35","width":720,"height":1280,"dpi":320,"ram_mb":2048,"disk_gb":8,"cores":2})).unwrap()
    }
    #[test]
    fn moved_avd_rebases_only_its_own_index_and_resolves_image() {
        let (sdk, base) = fixture("moved");
        let dir = base.join("system-images/android-35/default/x86_64");
        seed(&dir, 35);
        let name = create_avd(&sdk, &spec()).unwrap();
        let file = Path::new(&sdk.avd_home).join(format!("{name}.ini"));
        fs::write(&file, format!("path=old/{name}.avd\ntarget=android-35\n")).unwrap();
        super::super::refresh_index(&sdk, &name).unwrap();
        assert!(fs::read_to_string(&file).unwrap().contains(&sdk.avd_home));
        assert_eq!(external_dir(&sdk, &name).unwrap().unwrap(), dir);
        let config = Path::new(&sdk.avd_home).join(format!("{name}.avd/config.ini"));
        let original = fs::read_to_string(&config).unwrap();
        let image = cfg_value(&sdk, &name, "image.sysdir.1").unwrap();
        for alt in [r"system-images\android-35\default\x86_64\", "system-images/android-35/default/x86_64/"] {
            fs::write(&config, original.replace(&image, alt)).unwrap();
            assert_eq!(external_dir(&sdk, &name).unwrap(), Some(dir.clone()));
        }
        fs::write(&config, original.replace(&image, r"system-images\..\default\x86_64")).unwrap();
        assert!(external_dir(&sdk, &name).is_err());
        fs::write(&file, "path=old/other.avd\n").unwrap();
        assert!(super::super::refresh_index(&sdk, &name).is_err());
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn exact_sdk_and_alias_never_substitute_another_version() {
        let (sdk, base) = fixture("sdk");
        let root = base.join("system-images");
        seed(&root.join("android-36/default/x86_64"), 36);
        let mut s = spec();
        assert!(create_avd(&sdk, &s).is_err());
        assert!(!Path::new(&sdk.avd_home).join("img_test_35.avd").exists());
        let dir = root.join("android-35/default/x86_64");
        seed(&dir, 35);
        s.tag = "aosp".into();
        assert_eq!(selected(&sdk, &s).unwrap().api, "35");
        assert_eq!(register(&sdk, &dir).unwrap(), "android-35/default/x86_64");
        s.image_id = Some("android-36/default/x86_64".into());
        assert!(selected(&sdk, &s).is_err());
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn local_reference_survives_create_and_refuses_disappeared_image() {
        let (sdk, base) = fixture("local");
        let dir = base.join("测试 镜像");
        seed(&dir, 35);
        seed(&base.join("system-images/android-35/default/x86_64"), 35);
        let id = register(&sdk, &dir).unwrap();
        assert_eq!(register(&sdk, &dir).unwrap(), id);
        assert_eq!(catalog(&sdk).len(), 2);
        let mut s = spec();
        s.image_id = Some(id);
        let name = create_avd(&sdk, &s).unwrap();
        assert_eq!(read_avd(&sdk, &name).api, "35");
        assert_eq!(external_dir(&sdk, &name).unwrap().unwrap(), dir);
        assert!(create_avd(&sdk, &s).is_err());
        seed(&dir, 34);
        assert!(external_dir(&sdk, &name).is_err());
        fs::remove_file(dir.join("system.img")).unwrap();
        assert!(external_dir(&sdk, &name)
            .unwrap_err()
            .contains("system.img"));
        assert!(selected(&sdk, &s).is_err());
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn reject_wrong_abi_conflicting_metadata_or_incomplete_images() {
        let (sdk, base) = fixture("invalid");
        let dir = base.join("bad");
        seed(&dir, 35);
        fs::write(dir.join("build.prop"), "ro.build.version.sdk=34").unwrap();
        assert!(register(&sdk, &dir).unwrap_err().contains("不一致"));
        fs::write(
            dir.join("source.properties"),
            "AndroidVersion.ApiLevel=34\nSystemImage.Abi=arm64-v8a",
        )
        .unwrap();
        assert!(register(&sdk, &dir).unwrap_err().contains("x86_64"));
        seed(&dir, 35);
        fs::write(dir.join("ramdisk.img"), "").unwrap();
        assert!(register(&sdk, &dir).unwrap_err().contains("ramdisk"));
        assert!(catalog(&sdk).is_empty());
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn installed_sdk_read_only_smoke() {
        let Ok(path) = std::env::var("QGENIE_IMAGE_TEST_SDK") else {
            return;
        };
        let (sdk, base) = fixture("probe");
        let image_root = std::env::var_os("QGENIE_IMAGE_TEST_DIR").map(PathBuf::from)
            .unwrap_or_else(||Path::new(&path).join("system-images"));
        let sdk = SdkPaths { root: path, image_root, ..sdk };
        let images = catalog(&sdk);
        assert!(!images.is_empty());
        for image in &images {
            println!("{image:?}");
            assert!(image.issue.is_none());
        }
        // 用临时 AVD_HOME 和只读的真实镜像验证目录引用。只列出实例，不启动。
        let image = &images[0];
        let mut temp = SdkPaths {
            emulator: Path::new(&sdk.root)
                .join("emulator/emulator.exe")
                .display()
                .to_string(),
            root: base.display().to_string(),
            image_root: base.join("system-images"),
            ..sdk.clone()
        };
        let mut s = spec();
        s.image_id = Some(register(&temp, Path::new(&image.path)).unwrap());
        s.api = image.api.clone();
        s.tag = image.tag.clone();
        let name = create_avd(&temp, &s).unwrap();
        temp.root = sdk.root;
        let listed = crate::host::background(&temp.emulator)
            .arg("-list-avds")
            .env("ANDROID_AVD_HOME", &temp.avd_home)
            .env("ANDROID_SDK_ROOT", &temp.root)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&listed.stdout)
            .lines()
            .any(|s| s.trim() == name));
        assert_eq!(
            external_dir(&temp, &name).unwrap(),
            Some(PathBuf::from(&image.path))
        );
        fs::remove_dir_all(base).unwrap();
    }
}
