//! Optional APK build kit. Only host-owned Gradle scripts are executed.
use super::*;
use std::process::{Command, Stdio};
pub(crate) mod catalog;
use catalog::KIT;
mod budget;
const TOOLS: [&str;4] = ["jdk","gradle","platform","build-tools"];
fn launcher() -> String { format!("gradle/lib/gradle-launcher-{}.jar", KIT.gradle) }
static PLAN: Mutex<Option<Vec<Item>>> = Mutex::new(None);
fn root() -> PathBuf {
    crate::paths::root().join("developer")
}
pub(super) fn is_tool(id: &str) -> bool {
    TOOLS.contains(&id)
}
pub(super) fn destination(id: &str) -> PathBuf {
    match id {
        "platform" => root().join(format!("sdk/platforms/android-{}", KIT.api)),
        "build-tools" => root().join(format!("sdk/build-tools/{}", KIT.tools)),
        "gradle" | "jdk" => root().join(id),
        _ => unreachable!("unknown SDK component"),
    }
}
fn release_matches_java(dir: &Path, expected_major: u32) -> bool {
    let Ok(text) = fs::read_to_string(dir.join("release")) else {
        return false;
    };
    text.lines().any(|line| {
        let Some((k, v)) = line.split_once('=') else {
            return false;
        };
        k.trim() == "JAVA_VERSION"
            && v.trim()
                .trim_matches('"')
                .split(['.', '-', '+', '_'])
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                == Some(expected_major)
    })
}
fn tool_exec_paths(id: &str) -> Vec<PathBuf> {
    match id {
        "jdk" => ["java", "javac", "keytool"]
            .into_iter()
            .map(|s| PathBuf::from("bin").join(crate::platform::executable(s)))
            .collect(),
        "build-tools" => [
            crate::platform::executable("aapt2"),
            crate::platform::executable("zipalign"),
            if cfg!(windows) { "d8.bat".into() } else { "d8".into() },
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect(),
        _ => Vec::new(),
    }
}
#[cfg(unix)]
fn optional_unix_execs(id: &str) -> &'static [&'static str] {
    match id {
        "jdk" => &["bin/jar", "bin/jarsigner", "bin/javadoc", "bin/javap", "lib/jspawnhelper"],
        "build-tools" => &["aapt", "aidl", "apksigner", "dexdump", "split-select"],
        "gradle" => &["bin/gradle"],
        _ => &[],
    }
}
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return fs::metadata(path)
            .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0);
    }
    #[cfg(not(unix))]
    {
        len(path) > 0
    }
}
fn layout_ok(dir: &Path, id: &str) -> bool {
    let has = |file: &Path| len(&dir.join(file)) > 0;
    match id {
        "jdk" => {
            release_matches_java(dir, KIT.java)
                && tool_exec_paths("jdk").iter().all(|p| has(p))
        }
        "gradle" => has(Path::new(&format!("lib/gradle-launcher-{}.jar", KIT.gradle))),
        "platform" => has(Path::new("android.jar")) && has(Path::new("source.properties")),
        "build-tools" => {
            has(Path::new("lib/apksigner.jar"))
                && tool_exec_paths("build-tools").iter().all(|p| has(p))
        }
        _ => false,
    }
}
fn valid(dir: &Path, id: &str) -> bool {
    layout_ok(dir, id)
        && tool_exec_paths(id).iter().all(|rel| is_executable(&dir.join(rel)))
        && (id != "jdk" || {
            let helper = dir.join("lib/jspawnhelper");
            !helper.exists() || is_executable(&helper)
        })
}
fn resolve_jdk_home(managed: &Path, system: Option<&str>) -> Option<PathBuf> {
    if valid(managed, "jdk") {
        return Some(managed.to_path_buf());
    }
    let sys = Path::new(system?);
    (sys.is_absolute() && valid(sys, "jdk")).then(|| sys.to_path_buf())
}
pub(crate) fn active_aapt() -> Option<PathBuf> {
    let dir = destination("build-tools");
    valid(&dir, "build-tools").then(|| dir.join(crate::platform::executable("aapt2")))
}

pub(crate) fn active_jdk() -> Option<PathBuf> {
    resolve_jdk_home(&destination("jdk"), KIT.system_jdk_for(crate::platform::OS))
}
fn selected_jdk() -> PathBuf {
    active_jdk().unwrap_or_else(|| destination("jdk"))
}
fn missing_jdk_message(os: &str) -> String {
    match KIT.system_jdk_for(os) {
        Some(sys) => format!(
            "未检测到受信任的 OpenJDK {java}（{sys}，且 release 需为 {java}；也可放入受管 developer/jdk 目录）。请先由管理员安装，例如：sudo apt install -y openjdk-{java}-jdk-headless",
            java = KIT.java
        ),
        None => format!("缺少 JDK {}，请先准备 APK 开发环境", KIT.java),
    }
}
fn missing() -> Vec<&'static str> {
    TOOLS
        .into_iter()
        .filter(|&id| {
            if id == "jdk" {
                active_jdk().is_none()
            } else {
                !valid(&destination(id), id)
            }
        })
        .collect()
}
#[cfg_attr(feature="desktop", tauri::command)]
pub fn developer_status() -> serde_json::Value {
    let missing = missing();
    let ready = missing.is_empty()
        && fs::read_to_string(root().join("verified")).as_deref().ok() == Some(KIT.marker.as_str());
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
fn plan_fixed_archives(need: &[&str], os: &str) -> Result<Vec<Item>, String> {
    let mut list = Vec::new();
    for id in ["jdk", "gradle"] {
        if need.contains(&id) {
            let a = KIT
                .archive_for(id, os)
                .ok_or_else(|| missing_jdk_message(os))?;
            list.push(pinned(id, &a.name, &a.url, a.size, &a.sha256));
        }
    }
    Ok(list)
}
fn prepare_plan() -> Result<serde_json::Value, String> {
    let need = missing();
    let mut list = plan_fixed_archives(&need, crate::platform::OS)?;
    if need.iter().any(|id| matches!(*id, "platform" | "build-tools")) {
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
            "gradle" => KIT.archives["gradle"].mirror.clone(),
            "platform" | "build-tools" => item.package.url.strip_prefix(BASE)
                .map(|name| format!("https://redirector.gvt1.com/edgedl/android/repository/{name}")),
            _ => None,
        };
    }
    let result = summary(&list);
    *PLAN.lock().unwrap() = Some(list);
    Ok(result)
}
#[cfg_attr(feature="desktop", tauri::command)]
pub async fn developer_plan() -> Result<serde_json::Value, String> {
    crate::bridge::async_runtime::spawn_blocking(prepare_plan)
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
fn ensure_tool_permissions(dir: &Path, id: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for rel in tool_exec_paths(id) {
            let p = dir.join(rel);
            let meta = fs::symlink_metadata(&p).map_err(io)?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err("开发组件可执行文件异常".into());
            }
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).map_err(io)?;
        }
        for rel in optional_unix_execs(id) {
            let p = dir.join(rel);
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).map_err(io)?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, id);
    Ok(())
}
pub(super) fn publish(stage: &Path, dest: &Path, id: &str) -> Result<(), String> {
    let source = fs::read_dir(stage)
        .map_err(io)?
        .flatten()
        .map(|e| e.path())
        .find(|p| layout_ok(p, id))
        .ok_or("压缩包不含所需开发组件")?;
    ensure_tool_permissions(&source, id)?;
    if !valid(&source, id) {
        return Err("开发组件校验未通过".into());
    }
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

static KIT_LOCK: Mutex<()> = Mutex::new(());
pub(crate) fn lock() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    KIT_LOCK.try_lock()
        .map_err(|_| "开发环境正在使用中，请稍后重试".into())
}

const SETTINGS: &str = r#"
pluginManagement { repositories { google(); mavenCentral(); gradlePluginPortal() } }
dependencyResolutionManagement { repositories { google(); mavenCentral() } }
rootProject.name = 'app'
"#;

fn java(work: &Path) -> Command {
    let jdk = selected_jdk();
    let mut cmd = crate::platform::background(jdk.join("bin").join(crate::platform::executable("java")));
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
    let mut paths = vec![jdk.join("bin")];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
    cmd.current_dir(work)
        .stdin(Stdio::null())
        .env("JAVA_HOME", &jdk)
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
    let _=java(kit).arg("-cp").arg(kit.join(launcher()))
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
                if !status.success() {
                    (self.stop)()?;
                }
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
        let (heap, workers, idle) = budget::limits()?;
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
                let u = url::Url::parse(&url).map_err(|_| "代理地址无效")?;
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
            .arg(root().join(launcher()))
            .args([
                "org.gradle.launcher.GradleMain",
                if self.work.starts_with(root().join("projects")) {"--daemon"} else {"--no-daemon"},
                &format!("-Dorg.gradle.daemon.idletimeout={idle}"),
                "-Pkotlin.incremental=true",
                &format!("--max-workers={workers}"),
                "--console=plain",
                "-Pkotlin.compiler.execution.strategy=in-process",
                "-Pandroid.builder.sdkDownload=false",
                "-Pandroid.useAndroidX=true",
            ]);
        cmd.arg(format!("-Dorg.gradle.java.home={}", selected_jdk().display()))
            .arg(format!("-Duser.home={}", root().display()))
            .arg(format!(
                "-Dorg.gradle.jvmargs=-Xmx{heap}m -Dfile.encoding=UTF-8 \"-Duser.home={}\"",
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
    let reason = if log.contains("AccessDenied")
        || log.contains("Permission denied")
        || log.contains("拒绝访问")
    {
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
fn project(work: &Path, package: &str, label: &str, code: &str, compose: bool) -> Result<(), String> {
    fs::create_dir_all(work.join("src/main/java")).map_err(io)?;
    fs::create_dir_all(work.join("tmp")).map_err(io)?;
    let gradle = catalog::gradle(package,compose)?;
    let theme = catalog::theme()?;
    let manifest = format!(
        r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android">
<application android:label="{label}" android:theme="@android:style/{theme}" android:allowBackup="false">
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
        "class MainActivity : android.app.Activity()", false,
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
            .arg(destination("build-tools").join("lib/apksigner.jar"))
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
    let need = missing();
    if !need.is_empty() {
        if need.contains(&"jdk") && KIT.archive_for("jdk", crate::platform::OS).is_none() {
            return Err(missing_jdk_message(crate::platform::OS));
        }
        return Err("开发组件不完整，请重新准备".into());
    }
    check(&STOP)?;
    fs::create_dir_all(root()).map_err(io)?;
    let verified = root().join("verified");
    if verified.exists() {
        fs::remove_file(&verified).map_err(io)?;
    }
    if let Some(job) = JOB.lock().unwrap().as_mut() {
        job.component = Some("APK 开发环境".into());
    }
    let dir = root().join(format!("probe-{}", crate::store::new_turn_id()));
    fs::create_dir_all(&dir).map_err(io)?;
    let result = probe(&dir, progress);
    let _ = fs::remove_dir_all(&dir);
    result?;
    check(&STOP)?;
    let tmp = root().join(format!(".verified-{}", crate::store::new_turn_id()));
    fs::write(&tmp, &KIT.marker)
        .and_then(|_| fs::rename(&tmp, &verified))
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            io(e)
        })?;
    if check(&STOP).is_err() {
        let _ = fs::remove_file(&verified);
        return Err("已停止".into());
    }
    Ok(root())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_jdk(dir: &Path, release_body: &str) {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(dir.join("release"), release_body).unwrap();
        for name in ["java", "javac", "keytool"] {
            let p = bin.join(crate::platform::executable(name));
            fs::write(&p, "fixture").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    #[test]
    fn incomplete_tool_is_preserved_and_existing_tool_is_not_overwritten() {
        let tmp = std::env::temp_dir().join(crate::store::new_turn_id());
        let dest = tmp.join("jdk");
        let stage = tmp.join("stage");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("keep"), "original").unwrap();
        let jdk_stage = stage.join("jdk17");
        let files = jdk_stage.join("bin");
        fs::create_dir_all(&files).unwrap();
        assert!(publish(&stage, &dest, "jdk").is_err());
        assert!(dest.join("keep").exists());
        for name in ["java", "javac", "keytool"] {
            fs::write(files.join(crate::platform::executable(name)), "fixture").unwrap();
        }
        // 缺少 release 或非 JDK 17 一律拒绝发布
        assert!(publish(&stage, &dest, "jdk").is_err());
        fs::write(jdk_stage.join("release"), "JAVA_VERSION=\"21.0.4\"\n").unwrap();
        assert!(publish(&stage, &dest, "jdk").is_err());

        fs::write(jdk_stage.join("release"), "JAVA_VERSION=\"17.0.21\"\n").unwrap();
        publish(&stage, &dest, "jdk").unwrap();
        assert!(valid(&dest, "jdk"));
        assert!(fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .any(|d| d.path().join("keep").is_file()));
        assert!(!valid(&dest, "gradle"));

        // build-tools 发布（Linux 下同时核验自动补齐固定工具可执行位）
        let bt_stage = tmp.join("bt-stage");
        let bt_src = bt_stage.join("android-14");
        fs::create_dir_all(bt_src.join("lib")).unwrap();
        fs::write(bt_src.join("lib/apksigner.jar"), "jar").unwrap();
        for p in tool_exec_paths("build-tools") {
            fs::write(bt_src.join(p), "bin").unwrap();
        }
        let bt_dest = tmp.join("build-tools");
        publish(&bt_stage, &bt_dest, "build-tools").unwrap();
        assert!(valid(&bt_dest, "build-tools"));
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn linux_system_jdk_release_verification_and_no_windows_jdk_download() {
        let tmp = std::env::temp_dir().join(crate::store::new_turn_id());
        let managed = tmp.join("managed-jdk");
        let sys_jdk = tmp.join("system-jdk");

        // 无 JDK 时：Linux 绝不下载 Windows JDK，且返回明确安装提示
        let err = plan_fixed_archives(&["jdk", "gradle"], "linux").err().unwrap();
        assert!(
            err.contains("/usr/lib/jvm/java-17-openjdk-amd64")
                && err.contains("openjdk-17-jdk-headless"),
            "{err}"
        );
        // Windows 仍沿用固定 JDK + Gradle 下载计划
        let win_items = plan_fixed_archives(&["jdk", "gradle"], "windows").unwrap();
        assert_eq!(win_items.len(), 2);
        assert_eq!(win_items[0].id, "jdk");
        assert_eq!(win_items[1].id, "gradle");

        // Linux 已具备 JDK 时仅规划缺失的 Gradle
        let linux_gradle = plan_fixed_archives(&["gradle"], "linux").unwrap();
        assert_eq!(linux_gradle.len(), 1);
        assert_eq!(linux_gradle[0].id, "gradle");

        // 验证系统预装路径 release=17 与受管 developer/jdk 优先级
        seed_jdk(&sys_jdk, "IMPLEMENTOR=\"Debian\"\nJAVA_VERSION=\"17.0.13\"\n");
        let sys_str = sys_jdk.to_str().unwrap();
        assert_eq!(resolve_jdk_home(&managed, Some(sys_str)), Some(sys_jdk.clone()));

        fs::write(sys_jdk.join("release"), "JAVA_VERSION=\"11.0.24\"\n").unwrap();
        assert_eq!(resolve_jdk_home(&managed, Some(sys_str)), None);

        seed_jdk(&managed, "JAVA_VERSION=\"17\"\n");
        assert_eq!(resolve_jdk_home(&managed, Some(sys_str)), Some(managed));
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn no_global_environment_changes() {
        let old = std::env::var_os("JAVA_HOME");
        let work = root().join("probe");
        let cmd = java(&work);
        assert_eq!(std::env::var_os("JAVA_HOME"), old);
        for key in ["ANDROID_HOME", "GRADLE_USER_HOME", "TEMP", "TMPDIR"] {
            assert!(cmd
                .get_envs()
                .any(|(k, v)| k == key && v.is_some_and(|v| Path::new(v).starts_with(root()))));
        }
        let expected_jdk = selected_jdk();
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "JAVA_HOME" && v == Some(expected_jdk.as_os_str())));
    }
}
