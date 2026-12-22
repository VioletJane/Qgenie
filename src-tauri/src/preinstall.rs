use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::time::{Duration, Instant};

pub const HELPER_APK_NAME: &str = "helper.apk";

fn is_helper(path: &Path) -> bool {
    path.file_name().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case(HELPER_APK_NAME))
}

pub fn set_helper_choice(dir: &Path, enabled: bool) -> Result<(), String> {
    fs::write(dir.join("qgenie.helper-choice"), if enabled { "yes" } else { "no" })
        .map_err(|e| format!("无法保存助手安装选择：{e}"))
}

fn helper_selected(dir: &Path) -> bool {
    fs::read_to_string(dir.join("qgenie.helper-choice")).ok().as_deref() == Some("yes")
}
pub const PENDING_MARKER: &str = "qgenie.preinstall.pending";
pub const DONE_MARKER: &str = "qgenie.preinstall.done";
pub const FIRST_BOOT_PENDING_MARKER: &str = "qgenie.first_boot.pending";
pub const FIRST_BOOT_DONE_MARKER: &str = "qgenie.first_boot.done";
pub const FIRST_BOOT_OVERRIDE_FILE: &str = "qgenie.first_boot.json";
pub const SLIM_GOOGLE_OVERRIDE_FILE: &str = "qgenie.slim_google";

/// 非核心 Google 预装应用/后台服务清单（仅对 Google APIs 镜像生效）。
/// 严格保留：桌面（NexusLauncher）、输入法（Gboard）、浏览器（Chrome）、WebView、
/// 设置、SystemUI、包安装器、文件管理、通讯录/电话/时钟，以及底层 ARM64 转译（libndk_translation）。
pub const SLIM_GOOGLE_PKGS: &[&str] = &[
    "com.google.android.gms",
    "com.google.android.gsf",
    "com.google.android.gms.supervision",
    "com.google.android.googlequicksearchbox",
    "com.google.android.youtube",
    "com.google.android.apps.youtube.music",
    "com.google.android.apps.maps",
    "com.google.android.apps.photos",
    "com.google.android.gm",
    "com.google.android.apps.docs",
    "com.google.android.apps.docs.editors.docs",
    "com.google.android.apps.docs.editors.sheets",
    "com.google.android.apps.docs.editors.slides",
    "com.google.android.apps.tachyon",
    "com.google.android.videos",
    "com.google.android.calendar",
    "com.google.android.keep",
    "com.google.android.apps.magazines",
    "com.google.android.apps.books",
    "com.google.android.play.games",
    "com.google.android.apps.wellbeing",
    "com.google.android.feedback",
    "com.google.android.partnersetup",
    "com.google.android.apps.restore",
    "com.google.android.projection.gearhead",
    "com.google.android.apps.safetyhub",
    "com.google.android.tts",
    "com.google.android.as",
    "com.google.android.as.oss",
    "com.google.android.aicore",
    "com.google.android.adservices.api",
    "com.google.android.marvin.talkback",
    "com.google.android.apps.turbo",
    "com.google.android.setupwizard",
    "com.google.android.onetimeinitializer",
];

fn def_keep() -> String {
    "keep".to_string()
}

/// 首次启动实例时自动应用的系统设置（落盘到 `data/config/first_boot.json`）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FirstBootOpts {
    /// 仅对 Google APIs 镜像生效：首次启动自动冻结非核心 Google 应用与后台服务
    #[serde(default)]
    pub slim_google: bool,
    /// 首次启动按选项开启或关闭飞行模式
    #[serde(default)]
    pub airplane_mode: bool,
    /// 系统语言："keep" | "zh-CN" | "en-US" | "ja-JP"
    #[serde(default = "def_keep")]
    pub language: String,
    /// 系统时区："keep" | "Asia/Shanghai" | "Asia/Tokyo" | "America/New_York" | "UTC"
    #[serde(default = "def_keep")]
    pub timezone: String,
    /// 延长息屏超时并禁用锁屏
    #[serde(default)]
    pub stay_awake: bool,
}

impl Default for FirstBootOpts {
    fn default() -> Self {
        Self {
            slim_google: true,
            airplane_mode: false,
            language: def_keep(),
            timezone: def_keep(),
            stay_awake: false,
        }
    }
}

impl FirstBootOpts {
    pub fn normalized(mut self) -> Self {
        self.language = normalize_language(&self.language);
        self.timezone = normalize_timezone(&self.timezone);
        self
    }
}

pub fn normalize_language(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "zh-cn" | "zh" | "zh-hans" | "zh-hans-cn" => "zh-CN".to_string(),
        "en-us" | "en" => "en-US".to_string(),
        "ja-jp" | "ja" => "ja-JP".to_string(),
        _ => "keep".to_string(),
    }
}

pub fn normalize_timezone(raw: &str) -> String {
    match raw.trim() {
        "Asia/Shanghai" => "Asia/Shanghai".to_string(),
        "Asia/Tokyo" => "Asia/Tokyo".to_string(),
        "America/New_York" => "America/New_York".to_string(),
        "UTC" => "UTC".to_string(),
        _ => "keep".to_string(),
    }
}

fn language_label(code: &str) -> &'static str {
    match code {
        "zh-CN" => "中文",
        "en-US" => "英语",
        "ja-JP" => "日语",
        _ => "默认",
    }
}

fn first_boot_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("QGENIE_FIRST_BOOT_FILE") {
        let pb = PathBuf::from(p);
        if !pb.as_os_str().is_empty() {
            return pb;
        }
    }
    crate::paths::config().join("first_boot.json")
}

fn load_first_boot_from(path: &Path) -> FirstBootOpts {
    let bak = path.with_extension("json.bak");
    for cand in [path, &bak] {
        if let Ok(txt) = fs::read_to_string(cand) {
            if let Ok(opts) = serde_json::from_str::<FirstBootOpts>(&txt) {
                return opts.normalized();
            }
        }
    }
    FirstBootOpts::default()
}

fn save_first_boot_to(path: &Path, opts: &FirstBootOpts) -> Result<FirstBootOpts, String> {
    let clean = opts.clone().normalized();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let body = serde_json::to_string_pretty(&clean).map_err(|e| format!("序列化失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    let bak = path.with_extension("json.bak");
    fs::write(&tmp, &body).map_err(|e| format!("写临时配置失败: {e}"))?;
    if path.is_file() {
        let _ = fs::copy(path, &bak);
    }
    if fs::rename(&tmp, path).is_err() {
        fs::write(path, &body).map_err(|e| format!("保存配置失败: {e}"))?;
        let _ = fs::remove_file(&tmp);
    }
    let _ = fs::write(&bak, &body);
    Ok(clean)
}

pub fn load_first_boot_opts() -> FirstBootOpts {
    load_first_boot_from(&first_boot_config_path())
}

pub fn save_first_boot_opts(opts: &FirstBootOpts) -> Result<FirstBootOpts, String> {
    save_first_boot_to(&first_boot_config_path(), opts)
}

/// 写入单实例的完整首次启动系统设置覆写（新建实例页可按实例定制，不污染全局默认）。
pub fn write_first_boot_override(avd_dir: &Path, opts: &FirstBootOpts) {
    let clean = opts.clone().normalized();
    if let Ok(body) = serde_json::to_string_pretty(&clean) {
        let _ = fs::write(avd_dir.join(FIRST_BOOT_OVERRIDE_FILE), body);
    }
}

pub fn read_first_boot_override(avd_dir: &Path) -> Option<FirstBootOpts> {
    let txt = fs::read_to_string(avd_dir.join(FIRST_BOOT_OVERRIDE_FILE)).ok()?;
    serde_json::from_str::<FirstBootOpts>(&txt)
        .ok()
        .map(|o| o.normalized())
}

/// 读取某个实例实际生效的首次启动设置：单实例覆写优先，其次回落全局 `first_boot.json`，
/// 同时兼容旧版单文件 `qgenie.slim_google`。
pub fn effective_first_boot_opts(avd_dir: &Path) -> FirstBootOpts {
    let mut opts = read_first_boot_override(avd_dir).unwrap_or_else(load_first_boot_opts);
    if !avd_dir.join(FIRST_BOOT_OVERRIDE_FILE).is_file() {
        if let Some(slim) = read_slim_google_override(avd_dir) {
            opts.slim_google = slim;
        }
    }
    opts.normalized()
}

/// 写入单实例的精简 Google 覆写标记（新建实例选择 Google APIs 时记录）。
pub fn write_slim_google_override(avd_dir: &Path, enabled: bool) {
    let _ = fs::write(
        avd_dir.join(SLIM_GOOGLE_OVERRIDE_FILE),
        if enabled { "1" } else { "0" },
    );
}

pub fn read_slim_google_override(avd_dir: &Path) -> Option<bool> {
    let txt = fs::read_to_string(avd_dir.join(SLIM_GOOGLE_OVERRIDE_FILE)).ok()?;
    match txt.trim() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

pub fn mark_first_boot_pending(avd_dir: &Path) {
    let _ = fs::remove_file(avd_dir.join(FIRST_BOOT_DONE_MARKER));
    let _ = fs::write(avd_dir.join(FIRST_BOOT_PENDING_MARKER), "1");
}

pub fn is_first_boot_pending(avd_dir: &Path) -> bool {
    avd_dir.join(FIRST_BOOT_PENDING_MARKER).is_file()
}

pub fn mark_first_boot_done(avd_dir: &Path, summary: &str) {
    let _ = fs::write(avd_dir.join(FIRST_BOOT_DONE_MARKER), summary);
    let _ = fs::remove_file(avd_dir.join(FIRST_BOOT_PENDING_MARKER));
}

/// 判断 `dumpsys activity` 的 `mGlobalConfiguration` 行当前是否已经处于目标语言。
pub(crate) fn config_matches_locale(cfg_line: &str, target: &str) -> bool {
    let lang = match target {
        "zh-CN" => "zh",
        "en-US" => "en",
        "ja-JP" => "ja",
        _ => return true,
    };
    let low = cfg_line.to_ascii_lowercase();
    // Android mGlobalConfiguration 形如：
    //   `{1.0 310mcc260mnc [en_US] ldltr ...}` 或 `[zh_CN_#Hans]` / `[ja_JP]`
    if let Some(start) = low.find('[') {
        if let Some(end) = low[start + 1..].find(']') {
            let inside = &low[start + 1..start + 1 + end];
            let first = inside.split(',').next().unwrap_or("").trim();
            return first == lang
                || first.starts_with(&format!("{lang}_"))
                || first.starts_with(&format!("{lang}-"));
        }
    }
    false
}

/// 解析 `pm list packages -e` 中命中精简清单的包名。
pub(crate) fn filter_slim_google_packages(pm_list_output: &str) -> Vec<String> {
    let installed: BTreeSet<String> = pm_list_output
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    SLIM_GOOGLE_PKGS
        .iter()
        .filter(|pkg| installed.contains(**pkg))
        .map(|pkg| (*pkg).to_string())
        .collect()
}

fn airplane_command(enabled: bool) -> String {
    let mode = if enabled { "enable" } else { "disable" };
    let value = u8::from(enabled);
    format!(
        "cmd connectivity airplane-mode {mode} >/dev/null 2>&1 || {{ \
         settings put global airplane_mode_on {value} && \
         am broadcast -a android.intent.action.AIRPLANE_MODE --ez state {enabled} >/dev/null 2>&1; }}; \
         settings get global airplane_mode_on"
    )
}

#[test]
fn 首次启动飞行模式双向应用并回读() {
    for (enabled, mode, value) in [(true, "enable", 1), (false, "disable", 0)] {
        let cmd = airplane_command(enabled);
        assert!(cmd.contains(&format!("airplane-mode {mode} ")));
        assert!(cmd.contains(&format!("airplane_mode_on {value} ")));
        assert!(cmd.contains(&format!("--ez state {enabled} ")));
        assert!(cmd.ends_with("settings get global airplane_mode_on"));
    }
}

/// 实例首次启动就绪后，应用系统设置（语言、时区、飞行模式、常亮/关锁屏）与 Google APIs 预装应用精简。
/// 返回 `true` 表示本次过程执行过 `stop; start` 重载系统框架（调用方需同步断开旧的 scrcpy 会话触发重连）。
pub fn run_first_boot_setup(
    adb: &str,
    serial: &str,
    avd_name: &str,
    avd_dir: &Path,
    is_google_apis: bool,
    emit: impl Fn(&str, bool),
) -> bool {
    if !is_first_boot_pending(avd_dir) {
        return false;
    }

    let opts = effective_first_boot_opts(avd_dir);
    let effective_slim = is_google_apis && opts.slim_google;

    // 等 PackageManager / Settings 服务就绪
    let pm_deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < pm_deadline {
        if sh_out(adb, serial, "pm path android").contains("package:") {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    let mut applied: Vec<String> = Vec::new();
    let mut framework_restarted = false;

    // 1) 系统语言
    if opts.language != "keep" {
        let loc = &opts.language;
        let cur_cfg = sh_out(
            adb,
            serial,
            "dumpsys activity | grep -m1 -E 'mGlobalConfiguration|mConfiguration'",
        );
        let _ = sh_out(
            adb,
            serial,
            &format!(
                "setprop persist.sys.locale {loc}; settings put system system_locales {loc}"
            ),
        );
        if !config_matches_locale(&cur_cfg, loc) {
            emit(
                &format!(
                    "正在为「{avd_name}」切换系统语言（{}）…",
                    language_label(loc)
                ),
                false,
            );
            // 若启动期 `-prop persist.sys.locale` 未赶在 zygote 前生效，以 root 重载一次框架立即生效
            if sh_out(adb, serial, "id -u") == "0" {
                let _ = sh_out(adb, serial, "stop; start");
                framework_restarted = true;
                std::thread::sleep(Duration::from_secs(3));
                let reload_deadline = Instant::now() + Duration::from_secs(60);
                while Instant::now() < reload_deadline {
                    if sh_out(adb, serial, "getprop sys.boot_completed") == "1"
                        && sh_out(adb, serial, "pm path android").contains("package:")
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                let _ = sh_out(
                    adb,
                    serial,
                    &format!("settings put system system_locales {loc}"),
                );
                // 由宿主依据连接编号释放旧流，避免影响其他客户端。
            }
        }
        applied.push(format!("语言:{}", language_label(loc)));
    }

    // 2) 系统时区
    if opts.timezone != "keep" {
        let tz = &opts.timezone;
        let _ = sh_out(
            adb,
            serial,
            &format!(
                "settings put global auto_time_zone 0; \
                 setprop persist.sys.timezone {tz}; \
                 cmd time_zone_detector set_time_zone {tz} >/dev/null 2>&1 || true"
            ),
        );
        applied.push(format!("时区:{tz}"));
    }

    // 3) 关闭也是明确的首次启动设置。先让系统切换，再回读确认。
    let enabled = opts.airplane_mode;
    let action = if enabled { "开启" } else { "关闭" };
    emit(&format!("正在为「{avd_name}」{action}飞行模式…"), false);
    let actual = sh_out(adb, serial, &airplane_command(enabled));
    let expected = if enabled { "1" } else { "0" };
    if actual == expected {
        applied.push(format!("飞行模式已{action}"));
    } else {
        applied.push(format!("未能确认飞行模式已{action}"));
    }

    // 4) 保持常亮并关闭锁屏
    if opts.stay_awake {
        let _ = sh_out(
            adb,
            serial,
            "settings put global stay_on_while_plugged_in 7; \
             settings put system screen_off_timeout 1800000; \
             locksettings set-disabled true >/dev/null 2>&1 || true",
        );
        applied.push("常亮无锁屏".to_string());
    }

    // 5) 精简 Google 预装应用（仅 Google APIs 实例）
    if effective_slim {
        emit(&format!("正在为「{avd_name}」精简 Google 预装应用…"), false);
        let enabled_list = sh_out(adb, serial, "pm list packages -e");
        let targets = filter_slim_google_packages(&enabled_list);
        if !targets.is_empty() {
            let joined = targets.join(" ");
            let cmd = format!(
                "for p in {joined}; do pm disable-user --user 0 \"$p\" >/dev/null 2>&1; done"
            );
            let _ = sh_out(adb, serial, &cmd);
            applied.push(format!("精简 {} 个 Google 应用", targets.len()));
        } else {
            applied.push("精简 Google 应用（已精简）".to_string());
        }
    }

    let summary = format!("「{avd_name}」首次系统设置已完成（{}）", applied.join("、"));
    mark_first_boot_done(avd_dir, &summary);
    emit(&summary, true);
    framework_restarted
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PreinstallItem {
    pub name: String,
    pub size: u64,
    pub builtin: bool,
    pub missing: bool,
    pub abis: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PreinstallList {
    pub dir: String,
    pub items: Vec<PreinstallItem>,
}

/// 预装 APK 目录：`data/preinstall`。
/// `QGENIE_PREINSTALL_DIR` 仅用于单元测试隔离，避免污染本机真实数据目录。
pub fn dir() -> PathBuf {
    if let Some(p) = std::env::var_os("QGENIE_PREINSTALL_DIR") {
        let pb = PathBuf::from(p);
        if !pb.as_os_str().is_empty() {
            return pb;
        }
    }
    crate::paths::data().join("preinstall")
}

pub fn is_builtin(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(HELPER_APK_NAME)
}

/// 寻找随程序分发或本仓库构建产出的源 `helper.apk`（不含 preinstall 目录自身）。
pub fn find_source_helper_apk() -> Option<PathBuf> {
    let apk = crate::paths::runtime().join(HELPER_APK_NAME);
    apk.is_file().then_some(apk)
}

/// 供 `ui_enable` 等调用：优先取源 `helper.apk`，否则退回预装目录里的副本。
pub fn find_any_helper_apk() -> Option<String> {
    if let Some(p) = find_source_helper_apk() {
        return Some(p.to_string_lossy().to_string());
    }
    let dst = dir().join(HELPER_APK_NAME);
    if dst.is_file() {
        return Some(dst.to_string_lossy().to_string());
    }
    None
}

fn should_sync_helper(src: &Path, dst: &Path) -> bool {
    if !dst.is_file() {
        return true;
    }
    let Ok(sm) = fs::metadata(src) else {
        return false;
    };
    let Ok(dm) = fs::metadata(dst) else {
        return true;
    };
    if sm.len() != dm.len() {
        return true;
    }
    match (sm.modified(), dm.modified()) {
        (Ok(st), Ok(dt)) => st > dt,
        _ => false,
    }
}

fn ensure_ready_in(root: &Path, source_helper: Option<&Path>) -> Result<PathBuf, String> {
    fs::create_dir_all(root).map_err(|e| format!("创建预装目录失败: {e}"))?;
    if let Some(src) = source_helper {
        if src.is_file() {
            let dst = root.join(HELPER_APK_NAME);
            if src != dst && should_sync_helper(src, &dst) {
                let tmp = root.join(".helper.apk.tmp");
                if fs::copy(src, &tmp).is_ok() {
                    if fs::rename(&tmp, &dst).is_err() {
                        let _ = fs::remove_file(&tmp);
                        let _ = fs::copy(src, &dst);
                    }
                } else {
                    let _ = fs::copy(src, &dst);
                }
            }
        }
    }
    Ok(root.to_path_buf())
}

/// 确保预装目录存在，且默认把 `helper.apk` 同步在目录内。
pub fn ensure_ready() -> Result<PathBuf, String> {
    let root = dir();
    let src = find_source_helper_apk();
    ensure_ready_in(&root, src.as_deref())
}

fn is_apk_filename(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('.')
        && trimmed.to_ascii_lowercase().ends_with(".apk")
}

fn list_in(root: &Path, source_helper: Option<&Path>) -> Result<PreinstallList, String> {
    ensure_ready_in(root, source_helper)?;

    let mut helper_item: Option<PreinstallItem> = None;
    let mut others: Vec<PreinstallItem> = Vec::new();

    if let Ok(entries) = fs::read_dir(root) {
        for ent in entries.flatten() {
            let path = ent.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = ent.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if !is_apk_filename(&name) {
                continue;
            }
            let size = ent.metadata().map(|m| m.len()).unwrap_or(0);
            let abis: Vec<String> = crate::apk_abi_counts(&path).into_keys().collect();
            let builtin = is_builtin(&name);
            let item = PreinstallItem {
                name,
                size,
                builtin,
                missing: false,
                abis,
            };
            if builtin {
                helper_item = Some(item);
            } else {
                others.push(item);
            }
        }
    }

    others.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));

    let mut items = Vec::with_capacity(others.len() + 1);
    items.push(helper_item.unwrap_or_else(|| PreinstallItem {
        name: HELPER_APK_NAME.to_string(),
        size: 0,
        builtin: true,
        missing: true,
        abis: Vec::new(),
    }));
    items.extend(others);

    Ok(PreinstallList {
        dir: root.to_string_lossy().to_string(),
        items,
    })
}

pub fn list() -> Result<PreinstallList, String> {
    let root = dir();
    let src = find_source_helper_apk();
    list_in(&root, src.as_deref())
}

fn delete_in(root: &Path, name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
        || !is_apk_filename(trimmed)
    {
        return Err("无效的 APK 文件名".into());
    }
    if is_builtin(trimmed) {
        return Err("helper.apk 是内置可选组件，不能从预装目录删除".into());
    }
    let target = root.join(trimmed);
    if !target.is_file() {
        return Err(format!("未找到预装文件：{trimmed}"));
    }
    fs::remove_file(&target).map_err(|e| format!("删除失败: {e}"))?;
    Ok(())
}

pub fn delete_apk(name: &str) -> Result<(), String> {
    let root = dir();
    delete_in(&root, name)
}

pub fn open_dir() -> Result<String, String> {
    let d = ensure_ready()?;
    #[cfg(windows)]
    {
        Command::new("explorer")
            .arg(&d)
            .spawn()
            .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    }
    Ok(d.to_string_lossy().to_string())
}

/// 标记某个实例在下次（首次）开机后需要执行预装 APK 安装。
pub fn mark_pending(avd_dir: &Path) {
    let _ = fs::remove_file(avd_dir.join(DONE_MARKER));
    let _ = fs::write(avd_dir.join(PENDING_MARKER), "1");
}

pub fn is_pending(avd_dir: &Path) -> bool {
    avd_dir.join(PENDING_MARKER).is_file()
}

pub fn mark_done(avd_dir: &Path, summary: &str) {
    let _ = fs::write(avd_dir.join(DONE_MARKER), summary);
    let _ = fs::remove_file(avd_dir.join(PENDING_MARKER));
}

fn apk_files_in(root: &Path, source_helper: Option<&Path>) -> Vec<PathBuf> {
    let _ = ensure_ready_in(root, source_helper);
    let mut helper: Option<PathBuf> = None;
    let mut others: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for ent in entries.flatten() {
            let path = ent.path();
            if !path.is_file() {
                continue;
            }
            let fname = ent.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            if !is_apk_filename(name) {
                continue;
            }
            if is_builtin(name) {
                helper = Some(path);
            } else {
                others.push(path);
            }
        }
    }
    others.sort_by(|a, b| {
        a.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
            .cmp(
                &b.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_ascii_lowercase(),
            )
    });
    let mut out = Vec::with_capacity(others.len() + 1);
    if let Some(h) = helper {
        out.push(h);
    }
    out.extend(others);
    out
}

fn sh_out(adb: &str, serial: &str, cmd: &str) -> String {
    crate::host::background(adb)
        .args(["-s", serial, "shell", cmd])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn list_imes(adb: &str, serial: &str) -> BTreeSet<String> {
    sh_out(adb, serial, "ime list -s")
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && l.contains('/'))
        .collect()
}

fn install_one_apk(adb: &str, serial: &str, dev_abis: &[String], apk: &Path) -> Result<(), String> {
    let apk_str = apk.to_string_lossy().to_string();
    let apk_abis = crate::apk_abi_counts(apk);
    let forced_abi = crate::pick_install_abi(dev_abis, &apk_abis);

    let run_install = |abi: Option<&str>, grant: bool| -> Result<String, String> {
        let mut args: Vec<String> = vec!["-s".into(), serial.into(), "install".into(), "-r".into()];
        if grant {
            args.push("-g".into());
        }
        if let Some(a) = abi {
            args.push("--abi".into());
            args.push(a.into());
        }
        args.push(apk_str.clone());
        let out = crate::host::background(adb)
            .args(&args)
            .output()
            .map_err(|e| format!("调用 adb 失败: {e}"))?;
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    };

    let try_with_grant_fallback = |abi: Option<&str>| -> Result<String, String> {
        let r = run_install(abi, true)?;
        if r.contains("Success") {
            return Ok(r);
        }
        if r.contains("Unknown option -g") || r.contains("unknown option") {
            return run_install(abi, false);
        }
        Ok(r)
    };

    let txt = if let Some((abi, _)) = forced_abi {
        let first = try_with_grant_fallback(Some(&abi))?;
        if first.contains("Success") {
            first
        } else {
            try_with_grant_fallback(None)?
        }
    } else {
        try_with_grant_fallback(None)?
    };

    if txt.contains("Success") {
        Ok(())
    } else if txt.contains("NO_MATCHING_ABIS") {
        let apk_desc: Vec<String> = apk_abis.keys().cloned().collect();
        let apk_str = if apk_desc.is_empty() {
            "未知".to_string()
        } else {
            apk_desc.join("/")
        };
        let dev_str = if dev_abis.is_empty() {
            "未知".to_string()
        } else {
            dev_abis.join("/")
        };
        Err(format!(
            "架构不兼容（安装包仅含 {apk_str}，设备仅支持 {dev_str}）"
        ))
    } else {
        Err(crate::explain_install_error(txt.trim()))
    }
}

/// 实例首次启动就绪后，自动安装预装目录下的全部 APK。
/// 若安装了新的输入法（如 AOSP 补装输入法），自动启用并设为默认输入法。
pub fn run_first_boot_install(
    adb: &str,
    serial: &str,
    avd_name: &str,
    avd_dir: &Path,
    emit: impl Fn(&str, bool),
) {
    if !is_pending(avd_dir) {
        return;
    }

    // 等 PackageManager 服务就绪，避免冷启动刚过 boot_completed 时 adb install 偶发超时/拒绝
    let pm_deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < pm_deadline {
        if sh_out(adb, serial, "pm path android").contains("package:") {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    let root = dir();
    let src = find_source_helper_apk();
    let mut apks = apk_files_in(&root, src.as_deref());
    // 内置助手不走普通 APK 安装，拒绝和旧实例没有明确选择时均跳过。
    apks.retain(|p| !is_helper(p));
    if helper_selected(avd_dir) {
        apks.insert(0, root.join(HELPER_APK_NAME));
    }
    if apks.is_empty() {
        mark_done(avd_dir, "empty");
        return;
    }

    let dev_abilist = sh_out(adb, serial, "getprop ro.product.cpu.abilist");
    let dev_abis: Vec<String> = dev_abilist
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let imes_before = list_imes(adb, serial);

    let total = apks.len();
    let mut ok_count: usize = 0;
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut disconnected = false;

    for (idx, apk) in apks.iter().enumerate() {
        let fname = apk
            .file_name()
            .map(|v| v.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown.apk".into());
        emit(
            &format!("正在为「{avd_name}」预装软件 ({}/{total})：{fname}…", idx + 1),
            false,
        );
        let result = if is_helper(apk) {
            crate::access::configure(adb, serial, crate::access::Action::InstallAndEnable)
        } else {
            install_one_apk(adb, serial, &dev_abis, apk)
        };
        match result {
            Ok(()) => {
                ok_count += 1;
            }
            Err(err) => {
                let low = err.to_ascii_lowercase();
                if low.contains("offline") || low.contains("not found") || low.contains("closed") {
                    disconnected = true;
                }
                eprintln!("[preinstall] {avd_name} 安装 {fname} 失败: {err}");
                failed.push((fname, err));
            }
        }
    }

    // 设备中途离线且一个都没装上：保留 pending 标记，下次启动继续补装
    if ok_count == 0 && disconnected {
        emit(&format!("「{avd_name}」预装中断（设备离线），下次启动将重试"), true);
        return;
    }

    // 检测预装中是否带来了新输入法（如给纯净 AOSP 补装输入法），自动启用并切换过去
    let imes_after = list_imes(adb, serial);
    let new_imes: Vec<String> = imes_after.difference(&imes_before).cloned().collect();
    for ime in &new_imes {
        let _ = sh_out(adb, serial, &format!("ime enable {ime}"));
    }
    if let Some(first_ime) = new_imes.first() {
        let _ = sh_out(adb, serial, &format!("ime set {first_ime}"));
    }

    let ime_note = if new_imes.is_empty() {
        ""
    } else {
        "，已自动启用新输入法"
    };
    let summary = if failed.is_empty() {
        format!("「{avd_name}」已自动预装 {ok_count} 个软件{ime_note}")
    } else {
        let details: Vec<String> = failed
            .iter()
            .map(|(n, err)| {
                let short = err.lines().next().unwrap_or(err).trim();
                format!("{n}：{short}")
            })
            .collect();
        format!(
            "「{avd_name}」预装完成：{ok_count} 成功，{} 失败（{}）{ime_note}",
            failed.len(),
            details.join("；")
        )
    };
    mark_done(avd_dir, &summary);
    emit(&summary, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("qgenie-preinstall-{tag}-{}-{n}", std::process::id()))
    }

    #[test]
    fn 预装目录默认同步helper且禁止删除() {
        let root = tmp_dir("list");
        let src_dir = tmp_dir("src");
        fs::create_dir_all(&src_dir).unwrap();
        let src_helper = src_dir.join("helper.apk");
        fs::write(&src_helper, b"fake-helper-apk-bytes").unwrap();

        let pre_dir = root.join("preinstall");
        ensure_ready_in(&pre_dir, Some(&src_helper)).unwrap();
        assert!(pre_dir.join(HELPER_APK_NAME).is_file(), "默认应复制 helper.apk 到预装目录");

        // 放入两个用户 APK 和一个非 APK 文件
        fs::write(pre_dir.join("z_tool.apk"), b"apk-z").unwrap();
        fs::write(pre_dir.join("a_ime.APK"), b"apk-a").unwrap();
        fs::write(pre_dir.join("readme.txt"), b"ignore").unwrap();

        let listed = list_in(&pre_dir, Some(&src_helper)).unwrap();
        assert_eq!(listed.items.len(), 3, "只列出 .apk 文件且包含 helper.apk");
        assert_eq!(listed.items[0].name, "helper.apk");
        assert!(listed.items[0].builtin);
        assert!(!listed.items[0].missing);
        assert_eq!(listed.items[0].size, 21);
        assert_eq!(listed.items[1].name, "a_ime.APK");
        assert!(!listed.items[1].builtin);
        assert_eq!(listed.items[2].name, "z_tool.apk");

        // 不可删除 helper.apk（大小写均拦截）
        assert!(delete_in(&pre_dir, "helper.apk").is_err());
        assert!(delete_in(&pre_dir, "HELPER.APK").is_err());
        assert!(pre_dir.join("helper.apk").is_file());

        // 防路径穿越
        assert!(delete_in(&pre_dir, "../helper.apk").is_err());
        assert!(delete_in(&pre_dir, "sub\\a.apk").is_err());

        // 正常删除用户 APK
        delete_in(&pre_dir, "z_tool.apk").unwrap();
        assert!(!pre_dir.join("z_tool.apk").exists());
        let listed2 = list_in(&pre_dir, Some(&src_helper)).unwrap();
        assert_eq!(listed2.items.len(), 2);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn 首次启动预装标记流转正确() {
        let avd = tmp_dir("avd");
        fs::create_dir_all(&avd).unwrap();
        assert!(!is_pending(&avd));
        assert!(!helper_selected(&avd));
        set_helper_choice(&avd, true).unwrap();
        assert!(helper_selected(&avd));
        set_helper_choice(&avd, false).unwrap();
        assert!(!helper_selected(&avd));
        assert!(is_helper(Path::new("HELPER.apk")));
        mark_pending(&avd);
        assert!(is_pending(&avd));

        mark_done(&avd, "ok 2");
        assert!(!is_pending(&avd));
        assert!(avd.join(DONE_MARKER).is_file());

        let _ = fs::remove_dir_all(&avd);
    }

    #[test]
    fn 首次启动系统设置持久化归一化与单实例精简覆写() {
        let root = tmp_dir("fbopts");
        let cfg = root.join("first_boot.json");
        assert!(load_first_boot_from(&cfg).slim_google);
        let disabled = FirstBootOpts { slim_google: false, ..Default::default() };
        save_first_boot_to(&cfg, &disabled).unwrap();
        assert!(!load_first_boot_from(&cfg).slim_google);
        let raw = FirstBootOpts {
            slim_google: true,
            airplane_mode: true,
            language: "zh_cn".into(),
            timezone: "Asia/Tokyo".into(),
            stay_awake: true,
        };
        let saved = save_first_boot_to(&cfg, &raw).unwrap();
        assert_eq!(saved.language, "zh-CN");
        assert_eq!(saved.timezone, "Asia/Tokyo");
        assert!(saved.slim_google && saved.airplane_mode && saved.stay_awake);
        assert_eq!(load_first_boot_from(&cfg), saved);

        // 非法语言/时区安全归一化为 keep
        let bad = FirstBootOpts {
            language: "fr-FR; rm -rf /".into(),
            timezone: "Mars/Olympus".into(),
            ..Default::default()
        };
        let saved_bad = save_first_boot_to(&cfg, &bad).unwrap();
        assert_eq!(saved_bad.language, "keep");
        assert_eq!(saved_bad.timezone, "keep");

        // 主文件损坏时从 .bak 自愈
        fs::write(&cfg, "{broken").unwrap();
        assert_eq!(load_first_boot_from(&cfg), saved_bad);

        // 单实例精简 Google 覆写标记
        let avd = tmp_dir("fbavd");
        fs::create_dir_all(&avd).unwrap();
        assert_eq!(read_slim_google_override(&avd), None);
        write_slim_google_override(&avd, true);
        assert_eq!(read_slim_google_override(&avd), Some(true));
        write_slim_google_override(&avd, false);
        assert_eq!(read_slim_google_override(&avd), Some(false));

        // 单实例完整首次启动覆写优先于全局设置
        let per_inst = FirstBootOpts {
            slim_google: true,
            airplane_mode: true,
            language: "ja-JP".into(),
            timezone: "Asia/Tokyo".into(),
            stay_awake: true,
        };
        write_first_boot_override(&avd, &per_inst);
        assert_eq!(effective_first_boot_opts(&avd), per_inst);

        mark_first_boot_pending(&avd);
        assert!(is_first_boot_pending(&avd));
        mark_first_boot_done(&avd, "done");
        assert!(!is_first_boot_pending(&avd));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&avd);
    }

    #[test]
    fn 语言配置检测与精简google包过滤不误伤核心组件() {
        assert!(config_matches_locale(
            "mGlobalConfiguration={1.0 310mcc260mnc [zh_CN_#Hans] ldltr}",
            "zh-CN"
        ));
        assert!(!config_matches_locale(
            "mGlobalConfiguration={1.0 310mcc260mnc [en_US] ldltr}",
            "zh-CN"
        ));
        assert!(config_matches_locale(
            "mGlobalConfiguration={1.0 310mcc260mnc [ja_JP,en_US] ldltr}",
            "ja-JP"
        ));

        let sample_pm = "\
package:com.google.android.gms
package:com.google.android.youtube
package:com.google.android.apps.maps
package:com.google.android.apps.nexuslauncher
package:com.google.android.inputmethod.latin
package:com.google.android.webview
package:com.android.chrome
package:com.android.settings
";
        let picked = filter_slim_google_packages(sample_pm);
        assert!(picked.contains(&"com.google.android.gms".to_string()));
        assert!(picked.contains(&"com.google.android.youtube".to_string()));
        assert!(picked.contains(&"com.google.android.apps.maps".to_string()));
        // 核心系统组件绝不能被误禁
        for keep in [
            "com.google.android.apps.nexuslauncher",
            "com.google.android.inputmethod.latin",
            "com.google.android.webview",
            "com.android.chrome",
            "com.android.settings",
        ] {
            assert!(!picked.contains(&keep.to_string()), "不应精简核心组件：{keep}");
        }
    }
}
