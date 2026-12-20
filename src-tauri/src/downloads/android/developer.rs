//! Optional APK build kit. Only host-owned Gradle scripts are executed.
use super::*;
const VERSION: &str = "jdk17-gradle8.9-agp8.7.3-kotlin2.0.21-api35-tools34-v1";
const TOOLS: [(&str, &str, &[&str]); 4] = [
    (
        "jdk",
        "jdk",
        &["bin/java.exe", "bin/javac.exe", "bin/keytool.exe"],
    ),
    ("gradle", "gradle", &["lib/gradle-launcher-8.9.jar"]),
    (
        "platform",
        "sdk/platforms/android-35",
        &["android.jar", "source.properties"],
    ),
    (
        "build-tools",
        "sdk/build-tools/34.0.0",
        &["aapt2.exe", "lib/apksigner.jar", "zipalign.exe", "d8.bat"],
    ),
];
static PLAN: Mutex<Option<Vec<Item>>> = Mutex::new(None);
fn root() -> PathBuf {
    crate::paths::root().join("developer")
}
pub(super) fn is_tool(id: &str) -> bool {
    TOOLS.iter().any(|t| t.0 == id)
}
pub(super) fn destination(id: &str) -> PathBuf {
    root().join(TOOLS.iter().find(|t| t.0 == id).unwrap().1)
}
fn valid(dir: &Path, id: &str) -> bool {
    TOOLS
        .iter()
        .find(|t| t.0 == id)
        .is_some_and(|t| t.2.iter().all(|p| len(&dir.join(p)) > 0))
}
fn missing() -> Vec<&'static str> {
    TOOLS
        .iter()
        .filter(|t| !valid(&root().join(t.1), t.0))
        .map(|t| t.0)
        .collect()
}
#[tauri::command]
pub fn developer_status() -> serde_json::Value {
    let missing = missing();
    let ready = missing.is_empty()
        && fs::read_to_string(root().join("verified")).as_deref().ok() == Some(VERSION);
    serde_json::json!({"ready":ready,"missing":missing,"path":root()})
}

fn pinned(id: &str, name: &str, url: &str, size: u64, sum: &str) -> Item {
    Item {
        id: id.into(),
        name: name.into(),
        api: 0,
        tag: String::new(),
        version: Revision::default(),
        min: Revision::default(),
        license: String::new(),
        size,
        package: Package {
            url: url.into(),
            fallback: None,
            sha256: sum.into(),
            size: Some(size),
            unzip: false,
        },
    }
}
fn prepare_plan() -> Result<serde_json::Value, String> {
    let need = missing();
    let mut list = Vec::new();
    if need.contains(&"jdk") {
        list.push(pinned("jdk","Amazon Corretto JDK 17","https://corretto.aws/downloads/resources/17.0.21.1.2/amazon-corretto-17.0.21.1.2-windows-x64-jdk.zip",188398640,"2c8f079d861a42574718085186dccd0a15376dd6922f6abd395b4be436d780c2"));
    }
    if need.contains(&"gradle") {
        list.push(pinned(
            "gradle",
            "Gradle 8.9",
            "https://downloads.gradle.org/distributions/gradle-8.9-bin.zip",
            136114148,
            "d725d707bfabd4dfdc958c624003b3c80accc03f7037b5122c4b1d0ef15cecab",
        ));
    }
    if need.len() > list.len() {
        let packages = fetch_for(SOURCES[0], true)?;
        for key in ["platform", "build-tools"] {
            if need.contains(&key) {
                list.push(
                    packages
                        .iter()
                        .find(|x| x.id == key)
                        .ok_or("官方仓库缺少指定版本的 Android 编译组件")?
                        .clone(),
                )
            }
        }
    }
    for item in &mut list {
        item.package.fallback = match item.id.as_str() {
            "gradle" => Some("https://repo.huaweicloud.com/gradle/gradle-8.9-bin.zip".into()),
            "platform" | "build-tools" => item.package.url.strip_prefix(BASE)
                .map(|name| format!("https://redirector.gvt1.com/edgedl/android/repository/{name}")),
            _ => None,
        };
    }
    let result = summary(&list);
    *PLAN.lock().unwrap() = Some(list);
    Ok(result)
}
#[tauri::command]
pub async fn developer_plan() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(prepare_plan)
        .await
        .map_err(|e| e.to_string())?
}
pub(super) fn confirmed(token: &str) -> Result<Vec<Item>, String> {
    let mut pending = PLAN.lock().unwrap();
    let list = pending.as_ref().ok_or("请先检查开发环境")?;
    if ticket(list) != token || list.iter().map(|i| i.id.as_str()).ne(missing()) {
        return Err("环境已变化，请重新检查".into());
    }
    Ok(pending.take().unwrap())
}
pub(super) fn preflight(items: &[Item]) -> Result<(), String> {
    fs::create_dir_all(root()).map_err(io)?;
    // Leave headroom for unpacking and the initial Maven dependency cache.
    space(
        &root(),
        items.iter().map(|i| i.size).sum::<u64>() * 3
            + (if items.is_empty() { 256 << 20 } else { 1 << 30 }),
    )?;
    let marker = root().join("verified");
    if marker.exists() {
        fs::remove_file(marker).map_err(io)?;
    }
    Ok(())
}
pub(super) fn publish(stage: &Path, dest: &Path, id: &str) -> Result<(), String> {
    let source = fs::read_dir(stage)
        .map_err(io)?
        .flatten()
        .map(|e| e.path())
        .find(|p| valid(p, id))
        .ok_or("压缩包不含所需开发组件")?;
    if !dest.exists() {
        return fs::rename(source, dest).map_err(io);
    }
    if valid(dest, id) {
        return Err("组件已存在，请重新检查".into());
    }
    let old = dest.with_file_name(format!(".incomplete-{id}-{}", crate::store::new_turn_id()));
    fs::rename(dest, &old).map_err(io)?;
    if let Err(e) = fs::rename(source, dest) {
        let _ = fs::rename(old, dest);
        return Err(io(e));
    }
    Ok(())
}

static KIT: Mutex<()> = Mutex::new(());
pub(crate) fn lock() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    KIT.try_lock()
        .map_err(|_| "开发环境正在使用中，请稍后重试".into())
}

const BUILD: &str = r#"
plugins {
    id 'com.android.application' version '8.7.3'
    id 'org.jetbrains.kotlin.android' version '2.0.21'
}
android {
    namespace 'dev.qgenie.probe'
    compileSdk 35
    buildToolsVersion '34.0.0'
    defaultConfig { minSdk 26; targetSdk 35 }
    compileOptions {
        sourceCompatibility JavaVersion.VERSION_17
        targetCompatibility JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = '17' }
}
"#;
const SETTINGS: &str = r#"
pluginManagement { repositories { google(); mavenCentral(); gradlePluginPortal() } }
dependencyResolutionManagement { repositories { google(); mavenCentral() } }
rootProject.name = 'app'
"#;

fn java(work: &Path) -> Command {
    let mut cmd = Command::new(root().join("jdk/bin/java.exe"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    for key in [
        "JAVA_TOOL_OPTIONS",
        "JDK_JAVA_OPTIONS",
        "_JAVA_OPTIONS",
        "GRADLE_OPTS",
        "JAVA_OPTS",
        "CLASSPATH",
        "ANDROID_SDK_HOME",
        "ANDROID_AVD_HOME",
        "GRADLE_RO_DEP_CACHE",
    ] {
        cmd.env_remove(key);
    }
    cmd.current_dir(work)
        .stdin(Stdio::null())
        .env("JAVA_HOME", root().join("jdk"))
        .env("USERPROFILE", root())
        .env("HOME", root())
        .env("TEMP", work.join("tmp"))
        .env("TMP", work.join("tmp"))
        .env("TMPDIR", work.join("tmp"))
        .env("ANDROID_SDK_ROOT", root().join("sdk"))
        .env("ANDROID_HOME", root().join("sdk"))
        .env("ANDROID_USER_HOME", root().join("android-home"))
        .env_remove("ANDROID_PREFS_ROOT")
        .env("GRADLE_USER_HOME", root().join("home"))
        .arg("-Dfile.encoding=UTF-8")
        .arg(format!("-Duser.home={}", root().display()));
    cmd
}
#[cfg(test)]
pub(crate) fn stop_fixture_daemon(kit:&Path){
    assert_eq!(kit,root());
    let _=java(kit).arg("-cp").arg(kit.join("gradle/lib/gradle-launcher-8.9.jar"))
        .args(["org.gradle.launcher.GradleMain","--stop"]).status();
    std::thread::sleep(Duration::from_secs(1));
}
struct Build<'a> {
    work: &'a Path,
    log: PathBuf,
    stop: &'a dyn Fn() -> Result<(), String>,
}
impl Build<'_> {
    fn execute(&self, mut cmd: Command, phase: &str) -> Result<bool, String> {
        (self.stop)()?;
        let output = File::options()
            .create(true)
            .write(true)
            .append(phase == "APK 验签")
            .truncate(phase != "APK 验签")
            .open(&self.log)
            .map_err(io)?;
        let mut child = cmd
            .stdout(output.try_clone().map_err(io)?)
            .stderr(output)
            .spawn()
            .map_err(|e| format!("{phase}启动失败：{e}"))?;
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait().map_err(io)? {
                return Ok(status.success());
            }
            if (self.stop)().is_err() || start.elapsed() > Duration::from_secs(600) {
                crate::host::kill_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{phase}已停止或超时"));
            }
            std::thread::sleep(Duration::from_millis(180));
        }
    }
    fn build(&self, offline: bool) -> Result<bool, String> {
        self.assemble(offline,"assembleDebug")
    }
    fn assemble(&self,offline:bool,target:&str)->Result<bool,String>{
        let mut cmd = java(self.work);
        if self.work.starts_with(root().join("projects")) {
            // The daemon retains its original temp path across builds and projects.
            // It must outlive cache eviction and mapped native SQLite libraries.
            let temp = root().join("home").join("gradle-tmp");
            fs::create_dir_all(&temp).map_err(io)?;
            cmd.env("TEMP", &temp).env("TMP", &temp).env("TMPDIR", &temp);
        }
        if !offline {
            if let Some((url, _)) = crate::host::active_proxy() {
                let u = tauri::Url::parse(&url).map_err(|_| "代理地址无效")?;
                if !u.username().is_empty() {
                    return Err("Gradle 暂不支持带认证的代理，请改用本地代理或直连".into());
                }
                if let (Some(host), Some(port)) = (u.host_str(), u.port_or_known_default()) {
                    if u.scheme().starts_with("socks") {
                        cmd.args([
                            format!("-DsocksProxyHost={host}"),
                            format!("-DsocksProxyPort={port}"),
                        ]);
                    } else {
                        for scheme in ["http", "https"] {
                            cmd.args([
                                format!("-D{scheme}.proxyHost={host}"),
                                format!("-D{scheme}.proxyPort={port}"),
                            ]);
                        }
                    }
                }
            }
        }
        cmd.arg("-cp")
            .arg(root().join("gradle/lib/gradle-launcher-8.9.jar"))
            .args([
                "org.gradle.launcher.GradleMain",
                if self.work.starts_with(root().join("projects")) {"--daemon"} else {"--no-daemon"},
                "-Dorg.gradle.daemon.idletimeout=120000",
                "-Pkotlin.incremental=true",
                "--max-workers=2",
                "--console=plain",
                "-Pkotlin.compiler.execution.strategy=in-process",
                "-Pandroid.builder.sdkDownload=false",
                "-Pandroid.useAndroidX=true",
            ]);
        cmd.arg(format!("-Duser.home={}", root().display()))
            .arg(format!(
                "-Dorg.gradle.jvmargs=-Xmx1536m -Dfile.encoding=UTF-8 \"-Duser.home={}\"",
                root().display()
            ));
        if offline {
            cmd.arg("--offline");
        }
        cmd.arg(target);
        self.execute(cmd, "Gradle 编译")
    }
}
fn failure() -> String {
    let log = fs::read_to_string(root().join("check.log")).unwrap_or_default();
    let reason = if log.contains("AccessDenied") || log.contains("拒绝访问") {
        "目录写入被拒绝"
    } else if log.contains("Could not resolve")
        || log.contains("Could not GET")
        || log.contains("was not found in any")
    {
        "无法获取 Gradle 依赖，请检查网络或代理"
    } else {
        "编译失败"
    };
    format!("{reason}，详见 developer/check.log")
}
const FILES: [&str; 4] = [
    "settings.gradle",
    "build.gradle",
    "src/main/AndroidManifest.xml",
    "src/main/java/MainActivity.kt",
];
fn project(work: &Path, package: &str, label: &str, code: &str) -> Result<(), String> {
    fs::create_dir_all(work.join("src/main/java")).map_err(io)?;
    fs::create_dir_all(work.join("tmp")).map_err(io)?;
    let gradle = BUILD.replace("dev.qgenie.probe", package);
    let manifest = format!(
        r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android">
<application android:label="{label}" android:theme="@android:style/Theme.Material.Light.NoActionBar" android:allowBackup="false">
<activity android:name=".MainActivity" android:exported="true">
<intent-filter><action android:name="android.intent.action.MAIN"/><category android:name="android.intent.category.LAUNCHER"/></intent-filter>
</activity></application></manifest>"#
    );
    let source = format!("package {package}\n{code}\n");
    for (name, content) in FILES
        .into_iter()
        .zip([SETTINGS, &gradle, &manifest, &source])
    {
        fs::write(work.join(name), content).map_err(io)?;
    }
    Ok(())
}

fn probe(work: &Path, progress: &Progress) -> Result<(), String> {
    project(
        work,
        "dev.qgenie.probe",
        "Qgenie",
        "class MainActivity : android.app.Activity()",
    )?;
    let build = Build {
        work,
        log: root().join("check.log"),
        stop: &|| check(&STOP),
    };
    progress("离线编译", 0, None);
    if !build.build(true)? {
        let log = fs::read_to_string(root().join("check.log")).unwrap_or_default();
        if ![
            "offline mode",
            "Could not resolve",
            "was not found in any",
            "No cached",
        ]
        .iter()
        .any(|s| log.contains(s))
        {
            return Err(failure());
        }
        progress("准备依赖并编译", 0, None);
        if !build.build(false)? {
            return Err(failure());
        }
    }
    progress("验证 APK 签名", 0, None);
    build.verify().map(|_| ())
}
impl Build<'_> {
    fn verify(&self) -> Result<PathBuf, String> {
        (self.stop)()?;
        let apk = self.work.join("build/outputs/apk/debug/app-debug.apk");
        let mut zip =
            zip::ZipArchive::new(File::open(&apk).map_err(io)?).map_err(|_| "APK 文件损坏")?;
        for name in ["AndroidManifest.xml", "classes.dex", "resources.arsc"] {
            if zip.by_name(name).is_err() {
                return Err(format!("APK 缺少 {name}"));
            }
        }
        let mut cmd = java(self.work);
        cmd.arg("-jar")
            .arg(root().join("sdk/build-tools/34.0.0/lib/apksigner.jar"))
            .arg("verify")
            .arg(&apk);
        if !self.execute(cmd, "APK 验签")? {
            return Err("APK 验签失败".into());
        }
        Ok(apk)
    }
}

pub(crate) mod delivery;
pub(crate) mod app;
pub(crate) mod resources;
pub(crate) fn verify(progress: &Progress) -> Result<PathBuf, String> {
    if !missing().is_empty() {
        return Err("开发组件不完整，请重新准备".into());
    }
    if let Some(job) = JOB.lock().unwrap().as_mut() {
        job.component = Some("APK 开发环境".into());
    }
    let dir = root().join(format!("probe-{}", crate::store::new_turn_id()));
    fs::create_dir(&dir).map_err(io)?;
    let result = probe(&dir, progress);
    let _ = fs::remove_dir_all(&dir);
    result?;
    check(&STOP)?;
    fs::write(root().join("verified"), VERSION).map_err(io)?;
    Ok(root())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_tool_is_preserved_and_existing_tool_is_not_overwritten() {
        let tmp = std::env::temp_dir().join(crate::store::new_turn_id());
        let dest = tmp.join("jdk");
        let stage = tmp.join("stage");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("keep"), "original").unwrap();
        let files = stage.join("jdk17/bin");
        fs::create_dir_all(&files).unwrap();
        assert!(publish(&stage, &dest, "jdk").is_err());
        assert!(dest.join("keep").exists());
        for file in ["java.exe", "javac.exe", "keytool.exe"] {
            fs::write(files.join(file), "fixture").unwrap();
        }
        publish(&stage, &dest, "jdk").unwrap();
        assert!(valid(&dest, "jdk"));
        assert!(fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .any(|d| d.path().join("keep").is_file()));
        assert!(!valid(&dest, "gradle"));
        fs::remove_dir_all(&tmp).unwrap();
    }
    #[test]
    fn no_global_environment_changes() {
        let old = std::env::var_os("JAVA_HOME");
        let work = root().join("probe");
        let cmd = java(&work);
        assert_eq!(std::env::var_os("JAVA_HOME"), old);
        for key in ["ANDROID_HOME", "JAVA_HOME", "GRADLE_USER_HOME", "TEMP"] {
            assert!(cmd
                .get_envs()
                .any(|(k, v)| k == key && v.is_some_and(|v| Path::new(v).starts_with(root()))));
        }
    }
}
