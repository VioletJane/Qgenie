//! Only a label and Kotlin source cross the model boundary.
use super::*;
use std::sync::atomic::AtomicBool;

pub(crate) fn ready() -> Result<(), String> {
    if developer_status()["ready"] != true {
        return Err("请先在「扩展 → 应用工坊 → APK 开发环境」准备环境并通过自检".into());
    }
    Ok(())
}

pub(crate) enum Outcome {
    Built(String),
    Fix(String),
}

pub(crate) type Sources = std::collections::BTreeMap<String, String>;
pub(crate) const MAIN: &str = "MainActivity.kt";

// Only equal prefixes must use the same case on case-insensitive filesystems.
fn alias(a:&str,b:&str)->bool{
    a.split('/').zip(b.split('/')).find(|(x,y)|x!=y)
        .is_some_and(|(x,y)|x.eq_ignore_ascii_case(y))
}
// Directory names organize Kotlin sources without changing the generated namespace.
pub(crate) fn source_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".kt") else {return false};
    name.len()<=160 && stem.split('/').count()<=7 && stem.split('/').all(identifier)
        && (!stem.rsplit('/').next().unwrap().eq_ignore_ascii_case("MainActivity") || name==MAIN)
}
fn identifier(stem:&str)->bool {
    let upper = stem.to_ascii_uppercase();
    (1..=64).contains(&stem.len())
        && stem.as_bytes()[0].is_ascii_alphabetic()
        && stem.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit())

}
pub(crate) fn check_source(files: &Sources, name: &str, code: &str) -> Result<(), String> {
    if name=="PROJECT.md" {
        return if code.len()>32768 || code.contains('\0') {Err("项目笔记限 32 KiB 文本".into())} else {Ok(())};
    }
    if resources::valid(name) {
        resources::check(name,code)?;
        if files.keys().filter(|k|resources::valid(k) && k.as_str()!=name).count()>=48 || files.iter().filter(|(k,_)|resources::valid(k) && k.as_str()!=name).map(|(_,v)|v.len()).sum::<usize>()+code.len()>512*1024 {return Err("最多 48 份资源文本，合计 512 KiB".into());}
        return Ok(());
    }
    if !source_name(name)
        || files
            .keys()
            .any(|k|source_name(k) && alias(k,name))
    {
        return Err("请使用唯一 Kotlin 路径，最多六层目录，英文标识符且大小写一致，如 ui/Timer.kt".into());
    }
    if code.trim().is_empty()
        || code.len() > 256 * 1024
        || code.lines().any(|l| l.trim_start().starts_with("package "))
    {
        return Err("源码不能为空，不写 package，每个文件最多 256 KiB".into());
    }
    if (!files.contains_key(name) && files.keys().filter(|n| source_name(n)).count() >= 128)
        || files.iter().filter(|(n,_)|source_name(n)).map(|(_,v)|v.len()).sum::<usize>() - files.get(name).map_or(0, String::len)
            + code.len()
            > 2 * 1024 * 1024
    {
        return Err("工程最多 128 个 Kotlin 文件，合计 2 MiB".into());
    }
    Ok(())
}

fn validate(label: &str, code: &str) -> Result<(), &'static str> {
    if label.is_empty()
        || label.chars().count() > 32
        || !label
            .chars()
            .all(|c| c.is_alphanumeric() || " ·_-".contains(c))
    {
        return Err("名称仅限中英文、数字、空格、·、下划线和短横线，最多 32 字");
    }
    if code.len() > 256 * 1024
        || !code.contains("class MainActivity")
        || code.lines().any(|l| l.trim_start().starts_with("package "))
    {
        return Err("请提交完整 MainActivity 类和 import，不写 package，不超过 256 KiB");
    }
    Ok(())
}

pub(crate) mod config;
use serde_json::json;

fn diagnostics(log: &str) -> String {
    log.lines()
        .filter_map(|l| {
            if let Some((path, detail))=l.split_once(".xml:") {
                let normal = path.replace('\\',"/");
                let file = normal.rsplit_once("/res/")?.1;
                return Some(format!("res/{file}.xml:{detail}"));
            }
            let (path, detail) = l.split_once(".kt:")?;
            let normalized=path.replace('\\',"/");
            let rel=normalized.rsplit_once("/src/main/java/").map(|(_,s)|s)
                .or_else(||normalized.rsplit(['/', ' ']).next())?;
            let file = format!("{rel}.kt");
            if !source_name(&file) {
                return None;
            }
            // The host prepends a package line which read_file does not expose.
            if let Some((line, rest)) = detail.split_once(':') {
                if let Ok(line) = line.trim().parse::<usize>() {
                    return Some(format!("{file}:{}:{rest}", line.saturating_sub(1).max(1)));
                }
            }
            Some(format!("{file}:{detail}"))
        })
        .take(8)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(1200)
        .collect()
}

// Android masks the outer 18dp. Keep the glyph inside the central safe zone.
const ICON_FILES: [&str; 4] = [
    "src/main/res/drawable/mark.xml",
    "src/main/res/mipmap-anydpi-v26/ic_launcher.xml",
    "src/main/res/mipmap-anydpi-v33/ic_launcher.xml",
    "src/main/res/values/icon.xml",
];

fn icon(work: &Path, args: &serde_json::Value) -> Result<(), String> {
    let path=match args["icon"].as_str().unwrap_or("") {
        "timer"=>"M10 1h4v2h-4zM17 5l2-2 2 2-2 2zM12 4a9 9 0 1 1 0 18a9 9 0 1 1 0-18M12 6a7 7 0 1 0 0 14a7 7 0 1 0 0-14M11 8h2v5l3 2-1 2-4-3z",
        "wallet"=>"M3 5L17 2v3H3zM2 6h20v4h-8v7h8v3H2zM16 12h6v3h-6z",
        "notes"=>"M4 2h16v20H4zM7 6v2h10V6zM7 11v2h10v-2zM7 16v2h6v-2z",
        "chart"=>"M3 13h4v8H3zM10 8h4v13h-4zM17 3h4v18h-4z",
        "play"=>"M6 2L22 12 6 22z",
        "heart"=>"M12 21L3 12C-3 5 6-2 12 5C18-2 27 5 21 12z",
        "leaf"=>"M3 18Q0 4 22 2Q22 23 7 20L18 7zM2 21L15 10 4 23z",
        "check"=>"M2 12L5 9 10 14 19 4 22 7 10 20z",
        "star"=>"M12 1L15 8 23 9 17 15 19 22 12 18 5 22 7 15 1 9 9 8z",
        _=>"M12 1L22 7 12 13 2 7zM2 11L12 17 22 11V16L12 22 2 16z"
    };
    let color = args["color"].as_str().unwrap_or("").trim_start_matches('#');
    let rgb = if color.len() == 6 && color.bytes().all(|c| c.is_ascii_hexdigit()) {
        u32::from_str_radix(color, 16).unwrap()
    } else {
        0x3367C8
    };
    let (r, g, b) = (rgb >> 16, (rgb >> 8) & 255, rgb & 255);
    let fg = if r * 299 + g * 587 + b * 114 > 155000 {
        "#132433"
    } else {
        "#FFFFFF"
    };
    let manifest = work.join("src/main/AndroidManifest.xml");
    let xml=fs::read_to_string(&manifest).map_err(io)?.replace("android:theme=",r#"android:icon="@mipmap/ic_launcher" android:roundIcon="@mipmap/ic_launcher" android:theme="#);
    fs::write(manifest, xml).map_err(io)?;
    for (i, file) in ICON_FILES.iter().enumerate() {
        let dest = work.join(file);
        fs::create_dir_all(dest.parent().unwrap()).map_err(io)?;
        let xml = if i == 0 {
            format!(
                r#"<vector xmlns:android="http://schemas.android.com/apk/res/android" android:width="108dp" android:height="108dp" android:viewportWidth="48" android:viewportHeight="48"><group android:translateX="12" android:translateY="12"><path android:fillType="evenOdd" android:fillColor="{fg}" android:pathData="{path}"/></group></vector>"#
            )
        } else if i == 3 {
            format!(r#"<resources><color name="icon_background">#{rgb:06X}</color></resources>"#)
        } else {
            let mono = if i == 2 {
                r#"<monochrome android:drawable="@drawable/mark"/>"#
            } else {
                ""
            };
            format!(
                r##"<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android"><background android:drawable="@color/icon_background"/><foreground android:drawable="@drawable/mark"/>{mono}</adaptive-icon>"##
            )
        };
        fs::write(dest, xml).map_err(io)?;
    }
    Ok(())
}

mod cache;

pub(crate) fn compile(
    label: &str,
    files: &Sources,
    assets: &crate::workshop::assets::Assets,
    original: Option<&str>,
    deadline: std::time::Instant,
    args: &serde_json::Value,
    approving: impl FnOnce(&[String])->Result<(),String>,
    verifying: impl FnOnce(),
    cancel: &AtomicBool,
    grant: &crate::providers::Grant,
) -> Result<Outcome, String> {
    let stop = || {
        if !grant.valid() { return Err("扩展已停用，已取消构建".into()); }
        if std::time::Instant::now() >= deadline {
            return Err("本次开发已达到 120 分钟上限。".into());
        }
        if cancel.load(Ordering::Relaxed) {
            Err("已打断".into())
        } else {
            Ok(())
        }
    };
    stop()?;
    let Some(code) = files.get(MAIN) else {
        return Ok(Outcome::Fix("请先创建 MainActivity.kt".into()));
    };
    for (name, body) in files {
        check_source(files, name, body)?;
    }
    if let Err(e) = validate(label, code) {
        return Ok(Outcome::Fix(e.into()));
    }
    let _lock = lock()?;
    ready()?;
    let id = crate::store::new_turn_id().replace('-', "");
    let package=original.map(str::to_owned).unwrap_or_else(||format!("dev.qgenie.a{id}"));
    let cache=cache::Workspace::open(&root().join("projects"),&package)?;
    let work=cache.path.clone();
    let cfg=config::parse(files.get("app.json").map(String::as_str).unwrap_or("{}"))?;
    let code_number=config::reserve(&package)?;
    let mut args=args.clone();
    let result = (|| {
        project(&work, &package, label, code)?;
        let compose = args["compose"] == true;
        if compose {
            let script = BUILD
                .replace("dev.qgenie.probe", &package)
                .replace(
                    "plugins {",
                    "plugins {\n    id 'org.jetbrains.kotlin.plugin.compose' version '2.0.21'",
                )
                .replace("android {", "android {\n    buildFeatures { compose true }");
            fs::write(
                work.join("build.gradle"),
                script
                    + r#"
dependencies {
    implementation platform('androidx.compose:compose-bom:2024.12.01')
    implementation 'androidx.activity:activity-compose:1.10.0'
    implementation 'androidx.compose.material3:material3'
}
"#,
            )
            .map_err(io)?;
        }
        for (name, body) in files {
            if name != MAIN && source_name(name) {
                let dest=work.join("src/main/java").join(name);
                fs::create_dir_all(dest.parent().unwrap()).map_err(io)?;
                fs::write(
                    dest,
                    format!("package {package}\n{body}\n"),
                )
                .map_err(io)?;
            }
        }
        crate::workshop::assets::materialize(&work.join("src/main"),assets)?;
        cfg.apply(&work,code_number,&mut args)?;
        icon(&work,&args)?;
        let extras = resources::stage(&work,files)?;
        let build = Build {
            work: &work,
            log: work.join("build.log"),
            stop: &stop,
        };
        let mut built = build.build(true)?;
        if !built && cache.reused && cache::damaged(&build.log) {
            stop()?;
            cache.clean()?;
            built=build.build(true)?;
        }
        if !built && (compose || extras) {
            let log = fs::read_to_string(&build.log).unwrap_or_default();
            if [
                "offline mode",
                "No cached",
                "was not found in any of the following sources",
            ]
            .iter()
            .any(|s| log.contains(s))
            {
                stop()?;
                built = build.build(false)?;
            }
        }
        if !built {
            stop()?;
            let log = fs::read_to_string(&build.log).unwrap_or_default();
            let errors = diagnostics(&log);
            return if errors.is_empty() {
                Err(if compose || extras {
                    "工程编译失败，请检查依赖下载和开发环境自检"
                } else {
                    "本地编译失败，请在 APK 开发环境中重新自检"
                }
                .into())
            } else {
                Ok(Outcome::Fix(errors))
            };
        }
        verifying();
        let apk = build.verify()?;
        crate::workshop::assets::verify(&apk,assets)?;
        let meta=&mut args["version"];
        let extra=config::inspect(&apk,&package,meta)?;
        stop()?;
        if !extra.is_empty(){
            if let Err(e)=approving(&extra){
                let _=fs::remove_file(&apk);
                return Err(e);
            }
        }
        stop()?;
        meta["package"]=json!(package);
        meta["build"]=json!(id);
        meta["sha256"]=json!(crate::workshop::apk_digest(&apk)?);
        // A missing entry class can pass both packaging and signing.
        if !work
            .join(format!(
                "build/tmp/kotlin-classes/debug/{}/MainActivity.class",
                package.replace('.', "/")
            ))
            .is_file()
        {
            return Ok(Outcome::Fix("缺少入口类 MainActivity".into()));
        }
        stop()?;
        let name = format!("apk-{id}");
        let dest = crate::host::path_in_work(&name)?;
        fs::create_dir(&dest).map_err(io)?;
        let publish = (|| {
            fs::create_dir_all(dest.join("src/main/java")).map_err(io)?;
            for file in FILES.into_iter().chain(ICON_FILES).chain(["build.log"]) {
                fs::create_dir_all(dest.join(file).parent().unwrap()).map_err(io)?;
                fs::copy(work.join(file), dest.join(file)).map_err(io)?;
            }
            stop()?;
            for name in files.keys().filter(|n| n.as_str() != MAIN) {
                let path = PathBuf::from(resources::path(name)?);
                fs::create_dir_all(dest.join(&path).parent().unwrap()).map_err(io)?;
                if name=="PROJECT.md" {
                    fs::write(dest.join(&path),&files[name]).map_err(io)?;
                } else {
                    fs::copy(work.join(&path), dest.join(&path)).map_err(io)?;
                }
            }
            if work.join("resources.json").exists() {
                fs::copy(work.join("resources.json"),dest.join("resources.json")).map_err(io)?;
            }
            if !assets.is_empty() {
                crate::workshop::assets::materialize(&dest.join("src/main"),assets)?;
                fs::write(dest.join("assets.json"),serde_json::to_vec(assets).map_err(|e|e.to_string())?).map_err(io)?;
            }
            fs::write(dest.join("project.json"),meta.to_string()).map_err(io)?;
            fs::copy(apk, dest.join("app-debug.apk")).map_err(io)?;
            config::receipt(&package,&id,meta)?;
            super::delivery::seal(&work,&package,&id,meta)?;
            stop()?;
            Ok(Outcome::Built(name))
        })();
        if publish.is_err() {
            let _ = fs::remove_dir_all(dest);
        }
        publish
    })();
    if result.is_ok() {cache.complete();}
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_tree_and_diagnostics(){
        let files=Sources::from([("ui/detail/Item.kt".to_string(),"class Item".to_string())]);
        for bad in ["a/../A.kt","NUL/A.kt","a//B.kt","a/b/c/d/e/f/g/Long.kt",
            "ui/MainActivity.kt","UI/Other.kt","ui/detail/item.kt","ui\\x.kt"]{
            assert!(check_source(&files,bad,"class Item").is_err(),"{bad}");
        }
        assert!(check_source(&files,"data/Detail/Other.kt","class Other").is_ok());
        assert_eq!(diagnostics("e: file:///old/src/main/java/ui/detail/Item.kt:9:4 error"),"ui/detail/Item.kt:8:4 error");
    }
    #[test]
    fn fixed_manifest_and_bounded_errors() {
        let code = "class MainActivity : android.app.Activity()";
        assert!(validate("计时器 2", code).is_ok());
        assert!(validate("x\"/>", code).is_err());
        assert!(validate("x", "package x\nclass MainActivity").is_err());
        assert_eq!(
            diagnostics("e: file:///private/path/MainActivity.kt:2:4 error\nsecret"),
            "MainActivity.kt:1:4 error"
        );
        assert!(compile(
            "x",
            &Sources::new(),
            &Default::default(),
            None,
            std::time::Instant::now() + Duration::from_secs(1),
            &serde_json::Value::Null,
            |_|Ok(()),
            || {},
            &AtomicBool::new(true),
            &Default::default()
        )
        .is_err());
    }
}
