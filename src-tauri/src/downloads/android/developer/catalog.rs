//! Executable tooling is pinned at host build time. Only data is loaded at runtime.
use serde::Deserialize;
use std::{collections::{BTreeMap, BTreeSet}, sync::LazyLock};

macro_rules! bundled {
    ($file:literal) => { include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../plugins/com.qgenie.workshop/", $file)) };
}

#[derive(Deserialize)]
pub(super) struct Archive {
    #[serde(default)]
    pub os: Option<String>,
    pub name: String, pub url: String, pub size: u64, pub sha256: String, pub mirror: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Kit {
    pub marker: String, pub api: u32, pub tools: String, pub java: u32, pub gradle: String,
    agp: String, kotlin: String, ksp: String, room: String,
    #[serde(default)]
    pub(super) system_jdk: BTreeMap<String, String>,
    pub(super) archives: BTreeMap<String, Archive>,
}
impl Kit {
    pub(super) fn archive_for(&self, id: &str, os: &str) -> Option<&Archive> {
        self.archives
            .get(id)
            .filter(|a| a.os.as_deref().is_none_or(|target| target == os))
    }
    pub(super) fn system_jdk_for(&self, os: &str) -> Option<&str> {
        self.system_jdk.get(os).map(String::as_str)
    }
}
pub(crate) static KIT: LazyLock<Kit> = LazyLock::new(||
    serde_json::from_str(bundled!("toolchain.json")).expect("bundled Android toolchain"));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    libraries: BTreeMap<String, Library>,
    template: Template,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Template {
    min_sdk: u32, target_sdk: u32, theme: String, compose_bom: String, compose: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Library {
    implementation: Vec<String>,
    compiler: Option<Compiler>,
    #[serde(default)]
    compose_only: bool,
}
#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
#[serde(rename_all="lowercase")]
enum Compiler { Room, Serialization }

fn token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 100 && s.split('.').all(|part| !part.is_empty()
        && part.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c,b'_'|b'-')))
}
fn coordinate(s: &str) -> bool {
    let parts: Vec<_> = s.split(':').collect();
    parts.len()==3 && parts.iter().all(|x| token(x)) && parts[2].starts_with(|c: char| c.is_ascii_digit())
        && !parts[2].to_ascii_lowercase().ends_with("snapshot")
}
fn parse(body: &str) -> Result<Catalog,String> {
    let c: Catalog = serde_json::from_str(body).map_err(|e|format!("应用工坊 catalog.json 无效：{e}"))?;
    let t = &c.template;
    if !(26..=KIT.api).contains(&t.min_sdk) || !(t.min_sdk..=KIT.api).contains(&t.target_sdk)
        || !t.theme.starts_with("Theme.") || !token(&t.theme)
        || !t.compose_bom.starts_with("androidx.compose:compose-bom:") || !coordinate(&t.compose_bom)
        || !t.compose.iter().all(|s|coordinate(s) || (s.starts_with("androidx.compose.")
            && s.split(':').count()==2 && s.split(':').all(token))) {
        return Err("应用工坊模板的 SDK、主题或 Compose 声明无效".into());
    }
    for (name,lib) in &c.libraries {
        if !token(name) || lib.implementation.is_empty() || !lib.implementation.iter().all(|s| coordinate(s)) {
            return Err("应用工坊只接受固定版本的 Maven 坐标".into());
        }
    }
    Ok(c)
}
static DATA: LazyLock<Result<Catalog,String>> = LazyLock::new(|| {
    let file = crate::paths::plugins().join(crate::plugin::WORKSHOP).join("catalog.json");
    match std::fs::symlink_metadata(&file) {
        Ok(m) if m.is_file() && m.len() <= 65536 =>
            parse(&std::fs::read_to_string(file).map_err(super::io)?),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => parse(bundled!("catalog.json")),
        _ => Err("无法读取应用工坊 catalog.json，需为 64 KiB 以内的普通文件".into()),
    }
});
fn data() -> Result<&'static Catalog,String> { DATA.as_ref().map_err(Clone::clone) }
pub(crate) fn aliases() -> Result<Vec<&'static str>,String> {
    Ok(data()?.libraries.keys().map(String::as_str).collect())
}
pub(super) fn theme() -> Result<&'static str,String> { Ok(&data()?.template.theme) }

pub(super) struct Dependencies {
    pub lines: String, compilers: BTreeSet<Compiler>, compose: bool,
}
pub(super) fn libraries(body: &str) -> Result<Dependencies,String> {
    let names: BTreeSet<String> = serde_json::from_str(body)
        .map_err(|_|"dependencies.json 需要别名数组，例如 [\"core\",\"coroutines\"]")?;
    let mut lines = BTreeSet::new();
    let mut compilers = BTreeSet::new();
    let mut compose = false;
    for name in names {
        let lib = data()?.libraries.get(&name).ok_or("依赖别名不在受控目录中，不接受脚本或外部仓库")?;
        for item in &lib.implementation { lines.insert(format!("    implementation '{item}'\n")); }
        if let Some(c) = lib.compiler { compilers.insert(c); }
        compose |= lib.compose_only;
    }
    Ok(Dependencies { lines:lines.into_iter().collect(), compilers, compose })
}
impl Dependencies {
    pub fn apply(self, mut script:String) -> Result<String,String> {
        if self.compose && !script.contains("plugin.compose") {return Err("选择的依赖需要 Compose 工程".into());}
        let mut lines = self.lines;
        for compiler in self.compilers {
            let (id,v) = match compiler {
                Compiler::Room => {
                    lines.push_str(&format!("    ksp '{}'\n",KIT.room));
                    ("com.google.devtools.ksp", &KIT.ksp)
                }
                Compiler::Serialization => ("org.jetbrains.kotlin.plugin.serialization",&KIT.kotlin),
            };
            script=script.replacen("plugins {",&format!("plugins {{\n    id '{id}' version '{v}'"),1);
        }
        Ok(format!("{script}\ndependencies {{\n{lines}}}\n"))
    }
}
pub(super) fn gradle(package: &str, compose: bool) -> Result<String,String> {
    let t = &data()?.template;
    let k = &*KIT;
    let mut plugins = String::new();
    let mut deps = String::new();
    let mut features = "";
    if compose {
        plugins = format!("\n    id 'org.jetbrains.kotlin.plugin.compose' version '{}'",k.kotlin);
        features = "\n    buildFeatures { compose true }";
        deps = format!("dependencies {{\n    implementation platform('{}')\n",t.compose_bom);
        for item in &t.compose { deps.push_str(&format!("    implementation '{item}'\n")); }
        deps.push_str("}\n");
    }
    Ok(format!(r#"plugins {{{plugins}
    id 'com.android.application' version '{}'
    id 'org.jetbrains.kotlin.android' version '{}'
}}
android {{{features}
    namespace '{package}'
    compileSdk {}
    buildToolsVersion '{}'
    defaultConfig {{ minSdk {}; targetSdk {} }}
    compileOptions {{
        sourceCompatibility JavaVersion.VERSION_{java}
        targetCompatibility JavaVersion.VERSION_{java}
    }}
    kotlinOptions {{ jvmTarget = '{java}' }}
}}
{deps}"#,k.agp,k.kotlin,k.api,k.tools,t.min_sdk,t.target_sdk,java=k.java))
}

#[test]
fn declarations_are_data_only() {
    let src = bundled!("catalog.json");
    let mut demo: serde_json::Value = serde_json::from_str(src).unwrap();
    demo["libraries"]["extra"] = serde_json::json!({"implementation":["example.group:extra:1.0"]});
    assert!(parse(&demo.to_string()).unwrap().libraries.contains_key("extra"));
    for key in ["gradle","jdk"] {
        let file = &KIT.archives[key];
        assert!(file.url.starts_with("https://") && file.size > 0);
        assert!(file.sha256.len()==64 && file.sha256.bytes().all(|b|b.is_ascii_hexdigit()));
    }
    assert_eq!(KIT.system_jdk_for("linux"), Some("/usr/lib/jvm/java-17-openjdk-amd64"));
    assert_eq!(KIT.system_jdk_for("windows"), None);
    assert!(KIT.archive_for("jdk", "windows").is_some());
    assert!(KIT.archive_for("jdk", "linux").is_none());
    assert!(KIT.archive_for("gradle", "linux").is_some());
    for bad in ["g:a:1' bad","g:a:1.+","g:a:1-SNAPSHOT","file:///a"] {
        assert!(parse(&src.replace("androidx.core:core-ktx:1.13.1",bad)).is_err());
    }
    assert!(parse(&src.replace("\"compiler\": \"room\"","\"compiler\": \"script\"")).is_err());
    assert!(parse(&src.replace("\"target_sdk\": 35","\"target_sdk\": 99")).is_err());
    assert!(gradle("dev.test",true).unwrap().contains("plugin.compose"));
    assert!(!gradle("dev.test",false).unwrap().contains("plugin.compose"));
}
