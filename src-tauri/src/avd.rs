pub mod snapshots;
pub mod images;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Clone, Debug)]
pub struct SdkPaths {
    pub root: String,
    pub emulator: String,
    pub adb: String,
    pub avd_home: String,
    pub image_root: PathBuf,
}

/// quick boot 快照的可用性。
///
/// 判据来自实测：保存途中被强杀会留下 `ram.img.dirty`；`snapshot.pb` 是元数据，
/// 正常有几百字节，写坏时只剩十几字节。这两种情况恢复出来的镜像会让 vCPU 从
/// 错误地址继续执行——表现为单核空转、内存不涨、adbd 起不来、设备一直 offline。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapshotHealth {
    /// 没有快照，走冷启动，正常
    Missing,
    /// 有快照但写坏了，必须丢掉
    Corrupt,
    Ok,
}

pub fn snapshot_dir(sdk: &SdkPaths, name: &str) -> std::path::PathBuf {
    std::path::Path::new(&sdk.avd_home)
        .join(format!("{name}.avd"))
        .join("snapshots")
        .join("default_boot")
}

pub fn snapshot_health(sdk: &SdkPaths, name: &str) -> SnapshotHealth {
    let dir = snapshot_dir(sdk, name);
    if !dir.exists() {
        return SnapshotHealth::Missing;
    }
    if dir.join("ram.img.dirty").exists() {
        return SnapshotHealth::Corrupt;
    }
    match std::fs::metadata(dir.join("snapshot.pb")) {
        Ok(m) if m.len() >= 64 => SnapshotHealth::Ok,
        _ => SnapshotHealth::Corrupt,
    }
}

/// 删掉坏快照。只删 snapshots 目录，不碰 userdata——
/// 冷启动会从 userdata 起来，装过的应用还在。
pub fn drop_snapshot(sdk: &SdkPaths, name: &str) {
    let dir = snapshot_dir(sdk, name);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct AvdInfo {
    pub name: String,
    pub api: String,
    pub tag: String,
    pub abi: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub ram: String,
    pub root: bool,
    pub ramdisk: String,
    /// "local"（本地 AVD）或 "remote"（远程 ADB 绑定实例）
    pub kind: String,
    /// 远程 ADB 地址 `host:port`（本地实例为空串）
    pub addr: String,
}

/// 绑定的远程 ADB 实例（落盘到 `data/config/remotes.json`）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteSpec {
    pub name: String,
    pub addr: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub dpi: u32,
    #[serde(default)]
    pub api: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub root: bool,
}

impl RemoteSpec {
    pub fn to_avd_info(&self) -> AvdInfo {
        AvdInfo {
            name: self.name.clone(),
            api: if self.api.is_empty() { "?".into() } else { self.api.clone() },
            tag: "remote".into(),
            abi: if self.model.is_empty() { "ADB".into() } else { self.model.clone() },
            width: if self.width > 0 { self.width } else { 1080 },
            height: if self.height > 0 { self.height } else { 2400 },
            dpi: if self.dpi > 0 { self.dpi } else { 420 },
            ram: String::new(),
            root: self.root,
            ramdisk: String::new(),
            kind: "remote".into(),
            addr: self.addr.clone(),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RemoteProbe {
    pub addr: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub api: String,
    pub model: String,
    pub root: bool,
    pub ms: u64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct DeviceInfo {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session_key: String,
    pub serial: String,
    pub state: String,
    pub avd: String,
    /// 设备来源分类："emulator" | "remote" | "usb" | "wifi"
    #[serde(default)]
    pub kind: String,
    /// 真机型号（如 Pixel 8 / Xiaomi 14），仅物理真机探测后填充
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub manufacturer: String,
    #[serde(default)]
    pub api: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub dpi: u32,
}

pub fn find_sdk() -> Result<SdkPaths, String> {
    let sdk=storage_paths();
    let adb=Path::new(&sdk.adb);
    if !adb.is_file() {
        return Err(format!("缺少 ADB：{}，请在设置中选择 SDK 目录", adb.display()));
    }
    Ok(sdk)
}
pub fn storage_paths()->SdkPaths{
    let root=crate::paths::sdk();
    let adb=root.join("platform-tools/adb.exe");
    SdkPaths {
        image_root: crate::paths::images(),
        avd_home: crate::paths::instances().display().to_string(),
        root: root.display().to_string(),
        emulator: root.join("emulator/emulator.exe").display().to_string(),
        adb: adb.display().to_string(),
    }
}

// Only rebase a matching local AVD. Never redirect an index pointing to a differently named AVD.
pub fn refresh_index(sdk: &SdkPaths, name: &str) -> Result<(), String> {
    if !valid_name(name) || !avd_exists(sdk, name) { return Err("实例名称或目录无效".into()); }
    let home = Path::new(&sdk.avd_home);
    let index = home.join(format!("{name}.ini"));
    let path = home.join(format!("{name}.avd"));
    let text = fs::read_to_string(&index).map_err(|e| format!("读取实例索引失败：{e}"))?;
    let old = text.lines().find_map(|l|l.strip_prefix("path=")).ok_or("实例索引缺少 path")?;
    if Path::new(old) == path { return Ok(()); }
    if Path::new(old).file_name() != path.file_name() { return Err("实例索引与本地目录不匹配".into()); }
    let tmp = index.with_extension("ini.new");
    let body = text.replacen(&format!("path={old}"), &format!("path={}",path.display()), 1);
    fs::write(&tmp, body).and_then(|_|fs::rename(tmp, index)).map_err(|e|format!("更新实例路径失败：{e}"))
}

pub fn list_avds(sdk: &SdkPaths) -> Result<Vec<AvdInfo>, String> {
    let mut list = vec![];
    if !Path::new(&sdk.emulator).is_file() {
        return Ok(list_remotes().into_iter().map(|r|r.to_avd_info()).collect());
    }
    match crate::host::background(&sdk.emulator)
        .arg("-list-avds")
        .env("ANDROID_AVD_HOME", &sdk.avd_home)
        .env("ANDROID_SDK_ROOT", &sdk.root)
        .output()
    {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let name = line.trim();
                if name.is_empty() {
                    continue;
                }
                list.push(read_avd(sdk, name));
            }
        }
        Err(e) => {
            // 即便本机没装 emulator，只要有绑定的远程实例也照常展示
            if list_remotes().is_empty() {
                return Err(format!("无法调用 emulator: {e}"));
            }
        }
    }
    for r in list_remotes() {
        list.push(r.to_avd_info());
    }
    Ok(list)
}

fn read_avd(sdk: &SdkPaths, name: &str) -> AvdInfo {
    let cfg = PathBuf::from(&sdk.avd_home)
        .join(format!("{}.avd", name))
        .join("config.ini");

    let mut map: HashMap<String, String> = HashMap::new();
    if let Ok(txt) = fs::read_to_string(&cfg) {
        for line in txt.lines() {
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }

    let num = |k: &str, d: u32| -> u32 {
        map.get(k)
            .and_then(|v| v.replace(|c: char| !c.is_ascii_digit(), "").parse().ok())
            .unwrap_or(d)
    };

    let sysdir = map.get("image.sysdir.1").cloned().unwrap_or_default();
    let parts: Vec<&str> = sysdir
        .split(|c| c == '\\' || c == '/')
        .filter(|s| !s.is_empty())
        .collect();

    let api = map.get("target")
        .and_then(|t| t.strip_prefix("android-"))
        .or_else(|| parts.iter().find_map(|s| s.strip_prefix("android-")))
        .map(str::to_owned)
        .unwrap_or_else(|| "?".into());

    let tag = map
        .get("tag.id")
        .cloned()
        .or_else(|| parts.get(2).map(|s| s.to_string()))
        .unwrap_or_else(|| "?".into());

    let abi = map
        .get("abi.type")
        .cloned()
        .or_else(|| parts.get(3).map(|s| s.to_string()))
        .unwrap_or_else(|| "x86_64".into());

    let width = num("hw.lcd.width", 1080);
    let height = num("hw.lcd.height", 2400);
    let dpi = num("hw.lcd.density", 420);

    let ram = map
        .get("hw.ramSize")
        .cloned()
        .unwrap_or_else(|| "2048".into());

    let ramdisk = map
        .get("disk.dataPartition.size")
        .cloned()
        .unwrap_or_else(|| "6G".into());

    AvdInfo {
        name: name.to_string(),
        api,
        root: matches!(tag.as_str(), "google_apis" | "default") && !map.contains_key("qgenie.external"),
        tag,
        abi,
        width,
        height,
        dpi,
        ram,
        ramdisk,
        kind: "local".into(),
        addr: String::new(),
    }
}

/// 读一个 AVD 的 config.ini 里某个键的值。
fn cfg_value(sdk: &SdkPaths, name: &str, key: &str) -> Option<String> {
    let p = PathBuf::from(&sdk.avd_home)
        .join(format!("{name}.avd"))
        .join("config.ini");
    let txt = fs::read_to_string(p).ok()?;
    for line in txt.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// 启动实例时该传给 emulator 的 `-gpu` 参数。
///
/// 为什么不能写死 `host`：命令行参数**优先于** config.ini，写死会把
/// 「兼容性测试」预设选的 swiftshader 覆盖掉。症状很隐蔽——UI 上选了
/// swiftshader，界面看着生效了，实际仍走硬件渲染，出问题（花屏/黑屏）
/// 时根本查不到原因。
///
/// `hw.gpu.enabled=no` 要映射成 `off`（不是 `guest`）：`guest` 是设备内
/// 软件渲染（慢但兼容），`off` 是彻底不启用 GPU 后端。
pub fn gpu_arg(sdk: &SdkPaths, name: &str) -> String {
    let enabled = cfg_value(sdk, name, "hw.gpu.enabled").unwrap_or_else(|| "yes".into());
    if enabled.eq_ignore_ascii_case("no") {
        return "off".into();
    }
    match cfg_value(sdk, name, "hw.gpu.mode").unwrap_or_else(|| "host".into()).as_str() {
        "swiftshader" | "swiftshader_indirect" => "swiftshader_indirect".into(),
        "guest" => "guest".into(),
        "angle" | "angle_indirect" => "angle_indirect".into(),
        _ => "host".into(),
    }
}

/// config.ini 是否显式要求冷启动（例如修改分辨率/硬件参数后由 `edit_avd` 写入）。
pub fn force_cold_boot(sdk: &SdkPaths, name: &str) -> bool {
    cfg_value(sdk, name, "fastboot.forceColdBoot")
        .map(|v| {
            let s = v.trim();
            s.eq_ignore_ascii_case("yes") || s == "1" || s.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// 这个 AVD 是否使用 `google_apis` 镜像（仅此类实例执行精简 Google 预装应用）。
pub fn is_google_apis_avd(sdk: &SdkPaths, name: &str) -> bool {
    let tag = cfg_value(sdk, name, "tag.id")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if tag == "google_apis" {
        return true;
    }
    let sysdir = cfg_value(sdk, name, "image.sysdir.1")
        .unwrap_or_default()
        .to_ascii_lowercase();
    sysdir.contains("\\google_apis\\") || sysdir.contains("/google_apis/")
}

/// 这个 AVD 是否要求 SELinux permissive。
///
/// `create_avd` 会把选择写进 `<name>.avd/qgenie.selinux`（emulator 不认识
/// 这个文件），必须在启动时读出来转成 `-selinux permissive`，否则 UI 上
/// 那个选项等于没有。
pub fn selinux_permissive(sdk: &SdkPaths, name: &str) -> bool {
    let p = PathBuf::from(&sdk.avd_home)
        .join(format!("{name}.avd"))
        .join("qgenie.selinux");
    fs::read_to_string(p)
        .map(|s| s.trim().eq_ignore_ascii_case("permissive"))
        .unwrap_or(false)
}

/// 环境探测结果，供「新建实例」面板顶部的探测条显示。
/// 原则：能探测到的不问用户，直接显示；探测不到的就留空让它退化成问句。
#[derive(Serialize, Clone, Debug)]
pub struct Probe {
    pub sdk_root: String,
    pub avd_home: String,
    /// 已创建的实例数量（用户最关心的那个数）
    pub avd_count: u32,
    /// 已安装的系统镜像数量
    pub image_count: u32,
    /// 具体装了哪些（"android-36/google_apis/x86_64" 形式）
    pub images: Vec<String>,
    pub image_options: Vec<images::Image>,
    pub cpu_cores: u32,
    /// 物理内存，GB（一位小数）
    pub mem_gb: f64,
    /// 加速器状态：running / installed / missing
    pub accel: String,
    /// 加速器版本描述，例如 "AEHD 2.2"
    pub accel_ver: String,
    /// GPU 是否可用（有可用图形驱动即视为可用）
    pub gpu_ok: bool,
    /// GPU 描述（尽量给个名字）
    pub gpu_name: String,
}

/// 扫 system-images 目录，列出已安装镜像。
fn scan_images(base: &Path) -> Vec<String> {
    let mut out = vec![];
    let api_dirs = match fs::read_dir(&base) {
        Ok(d) => d,
        Err(_) => return out,
    };
    for api in api_dirs.flatten() {
        if !api.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let api_name = api.file_name().to_string_lossy().to_string();
        if let Ok(tags) = fs::read_dir(api.path()) {
            for tag in tags.flatten() {
                if !tag.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let tag_name = tag.file_name().to_string_lossy().to_string();
                if let Ok(abis) = fs::read_dir(tag.path()) {
                    for abi in abis.flatten() {
                        if !abi.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            continue;
                        }
                        let abi_name = abi.file_name().to_string_lossy().to_string();
                        // 判定"已安装"：新版镜像是 super 分区布局，不一定有 system.img。
                        // 只要目录里有 package.xml（sdkmanager 的元数据）或任一 system 相关
                        // 镜像文件，就算装了。
                        let p = abi.path();
                        let has = p.join("package.xml").exists()
                            || p.join("system.img").exists()
                            || p.join("system.img.qcow2").exists()
                            || p.join("ramdisk.img").exists()
                            || p.join("build.prop").exists();
                        if has {
                            out.push(format!("{}/{}/{}", api_name, tag_name, abi_name));
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out
}

fn total_mem_gb() -> f64 {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::SystemInformation::{
            GlobalMemoryStatusEx, MEMORYSTATUSEX,
        };
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut m) != 0 {
            return m.ullTotalPhys as f64 / 1024.0 / 1024.0 / 1024.0;
        }
    }
    0.0
}

/// 加速器状态：(状态, 版本描述)。
/// 跑一次 `emulator -accel-check` 读结论，输出形如
/// `AEHD (version 2.2) is installed and usable.` 或 `… is not installed`。
fn accel_status(sdk: &SdkPaths) -> (String, String) {
    let out = crate::host::background(&sdk.emulator)
        .arg("-accel-check")
        .env("ANDROID_SDK_ROOT", &sdk.root)
        .output();
    let txt = match out {
        Ok(o) => format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(_) => return ("missing".into(), String::new()),
    };
    let low = txt.to_lowercase();
    // 抽出 "AEHD (version 2.2)" / "WHPX (version 10.0)" 这类名字
    let mut ver = String::new();
    for line in txt.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if let Some(idx) = l.find("(version") {
            let name = l[..idx].trim();
            let rest = &l[idx + 8..];
            let v = rest.split(')').next().unwrap_or("").trim();
            if !name.is_empty() && !v.is_empty() {
                ver = format!("{} {}", name, v);
                break;
            }
        }
    }
    let state = if low.contains("is installed and usable") || low.contains("is working") {
        "running"
    } else if low.contains("not installed") || low.contains("not usable") || low.contains("failed") {
        "missing"
    } else {
        "unknown"
    };
    (state.into(), ver)
}

/// AVD 实例数：数 `*.avd` 目录（比跑 emulator -list-avds 快，不 fork 进程）。
fn count_avds(sdk: &SdkPaths) -> u32 {
    match fs::read_dir(&sdk.avd_home) {
        Ok(d) => d
            .flatten()
            .filter(|e| {
                e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                    && e.file_name().to_string_lossy().ends_with(".avd")
            })
            .count() as u32,
        Err(_) => 0,
    }
}

pub fn probe(sdk: &SdkPaths) -> Probe {
    let image_options = images::catalog(sdk);
    let images: Vec<_> = image_options.iter().filter(|i| i.issue.is_none())
        .map(|i| if i.external { i.path.clone() } else { i.id.clone() }).collect();
    let avd_count = count_avds(sdk);
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(0);
    let mem_gb = (total_mem_gb() * 10.0).round() / 10.0;
    let (accel, accel_ver) = accel_status(sdk);
    let gpu_name = gpu_hint();
    Probe {
        sdk_root: sdk.root.clone(),
        avd_home: sdk.avd_home.clone(),
        avd_count,
        image_count: images.len() as u32,
        image_options,
        images,
        cpu_cores,
        mem_gb,
        accel,
        accel_ver,
        gpu_ok: !gpu_name.is_empty(),
        gpu_name,
    }
}

/// 尽量给一个 GPU 名字。用注册表读显示适配器比 WMI 快得多（WMI 要起来几百毫秒）。
fn gpu_hint() -> String {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
            KEY_READ, REG_SZ,
        };
        let sub = to_wide("SYSTEM\\CurrentControlSet\\Control\\Video");
        let mut hkey: HKEY = std::mem::zeroed();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return String::new();
        }
        let mut best = String::new();
        let mut idx = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let rc = RegEnumKeyExW(
                hkey, idx, name.as_mut_ptr(), &mut len, std::ptr::null_mut(),
                std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(),
            );
            if rc != 0 {
                break;
            }
            idx += 1;
            let sub2 = to_wide(&format!(
                "SYSTEM\\CurrentControlSet\\Control\\Video\\{}",
                String::from_utf16_lossy(&name[..len as usize])
            ));
            let mut h2: HKEY = std::mem::zeroed();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub2.as_ptr(), 0, KEY_READ, &mut h2) != 0 {
                continue;
            }
            // 枚举 0000 这样的子键，找 DriverDesc
            let mut i2 = 0u32;
            loop {
                let mut n2 = [0u16; 256];
                let mut l2 = n2.len() as u32;
                if RegEnumKeyExW(
                    h2, i2, n2.as_mut_ptr(), &mut l2, std::ptr::null_mut(),
                    std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(),
                ) != 0
                {
                    break;
                }
                i2 += 1;
                let sub3 = to_wide(&format!(
                    "SYSTEM\\CurrentControlSet\\Control\\Video\\{}\\{}",
                    String::from_utf16_lossy(&name[..len as usize]),
                    String::from_utf16_lossy(&n2[..l2 as usize])
                ));
                let mut h3: HKEY = std::mem::zeroed();
                if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub3.as_ptr(), 0, KEY_READ, &mut h3) != 0 {
                    continue;
                }
                let key = to_wide("DriverDesc");
                let mut buf = [0u8; 512];
                let mut sz = buf.len() as u32;
                let mut ty = 0u32;
                if RegQueryValueExW(
                    h3, key.as_ptr(), std::ptr::null_mut(), &mut ty,
                    buf.as_mut_ptr(), &mut sz,
                ) == 0
                    && ty == REG_SZ
                {
                    let wide: Vec<u16> = buf[..sz as usize]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .take_while(|c| *c != 0)
                        .collect();
                    let s = String::from_utf16_lossy(&wide);
                    if !s.is_empty() && !s.to_lowercase().contains("basic") {
                        best = s;
                    }
                }
                RegCloseKey(h3);
                if !best.is_empty() {
                    break;
                }
            }
            RegCloseKey(h2);
            if !best.is_empty() {
                break;
            }
        }
        RegCloseKey(hkey);
        best
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// serial -> AVD 名的缓存。`adb emu avd name` 每次要 fork 一个 adb 进程（约 40ms），
/// 而设备的 AVD 名在它的生命周期内不会变，所以只查一次就够了。
/// 这是"每 2 秒刷新一次却会卡顿"的主要元凶之一：轮询路径上每轮都额外 fork 一次 adb，
/// 累计把渲染线程挤掉 89–190ms。
static AVD_NAME_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
    std::sync::OnceLock::new();

/* ================= 新建 / 修改 AVD =================
   本机只有 Java 11，而 `avdmanager` 要求 Java 17+，所以不能靠它创建实例。
   改成直接按 AVD 的文件规范手写 `<name>.ini` + `<name>.avd/config.ini`——
   实测这样创建出来的实例能被 `emulator -list-avds` 识别，也能正常启动
   （720×1280/320dpi 的探测实例 20 秒 boot 成功，分辨率严格按 config 生效）。

   模板取自一份真实可用的 AVD 配置，只覆盖用户真正会改的字段：
   分辨率 / DPI / 内存 / CPU 核数 / 数据分区 / GPU / 系统镜像 / SELinux。
*/

/// 创建实例所需参数（都由前端「新建实例」窗口提供）。
#[derive(serde::Deserialize, Clone, Debug)]
pub struct NewAvdSpec {
    pub name: String,
    /// 仅允许引用已探测的镜像，不能从前端指定任意文件路径。
    #[serde(default)]
    pub image_id: Option<String>,
    /// 系统镜像类型
    #[serde(default = "def_tag")]
    pub tag: String,
    /// API 级别，例如 36
    #[serde(default = "def_api")]
    pub api: String,
    #[serde(default = "def_abi")]
    pub abi: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    /// 内存，单位 MB
    pub ram_mb: u32,
    /// 数据分区，单位 GB
    pub disk_gb: u32,
    /// CPU 核数
    pub cores: u32,
    /// GPU 模式：host / swiftshader / off
    #[serde(default = "def_gpu")]
    pub gpu: String,
    #[serde(default)]
    pub selinux_permissive: bool,
    /// 仅对 Google APIs 生效：新建实例时显式覆写「首次启动精简 Google 预装应用」
    #[serde(default)]
    pub slim_google: Option<bool>,
    #[serde(default)]
    pub install_helper: bool,
    /// 新建实例时显式指定的单实例「首次启动系统设置」（为空时沿用全局设置）
    #[serde(default)]
    pub first_boot: Option<crate::preinstall::FirstBootOpts>,
}

fn def_tag() -> String {
    "google_apis".into()
}
fn def_api() -> String {
    "36".into()
}
fn def_abi() -> String {
    "x86_64".into()
}
fn def_gpu() -> String {
    "host".into()
}

fn sysdir_for_parts(api: &str, tag: &str, abi: &str) -> String {
    format!("system-images\\android-{api}\\{tag}\\{abi}\\")
}

/// 实例名合法性：只用字母数字和 . _ -，避免路径注入。
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub fn avd_exists(sdk: &SdkPaths, name: &str) -> bool {
    PathBuf::from(&sdk.avd_home)
        .join(format!("{}.avd", name))
        .join("config.ini")
        .exists()
}

/// 创建一个 AVD。返回创建出来的名字。
pub fn create_avd(sdk: &SdkPaths, spec: &NewAvdSpec) -> Result<String, String> {
    let name = spec.name.trim();
    if !valid_name(name) {
        return Err("实例名只能包含字母、数字、点、下划线和短横线（最长 64）".into());
    }
    if avd_exists(sdk, name) || find_remote(name).is_some() {
        return Err(format!("实例 {name} 已存在"));
    }

    let image = images::selected(sdk, spec)?;
    let (resolved_api, resolved_tag) = (image.api, image.tag);
    if sdk.avd_home.is_empty() { return Err("未找到 AVD 目录".into()); }
    let avd_dir = PathBuf::from(&sdk.avd_home).join(format!("{name}.avd"));
    if Path::new(&sdk.avd_home).join(format!("{name}.ini")).exists() {
        return Err(format!("实例 {name} 的配置已存在，未覆盖"));
    }
    fs::create_dir(&avd_dir).map_err(|e| format!("无法新建实例目录，未覆盖已有文件：{e}"))?;

    // 分辨率必须是偶数，编码器（H.264）要求宏块对齐，奇数会直接花屏
    let w = spec.width.max(320) & !1;
    let h = spec.height.max(480) & !1;
    let ram = format!("{}M", spec.ram_mb.max(1024));
    let data = format!("{}G", spec.disk_gb.max(2));
    let (gpu_enabled, gpu_mode) = match spec.gpu.as_str() {
        "off" => ("no", "guest"),
        "swiftshader" => ("yes", "swiftshader_indirect"),
        _ => ("yes", "host"),
    };
    let selinux = if spec.selinux_permissive {
        "permissive"
    } else {
        "enforcing"
    };

    let cfg = format!(
        r#"PlayStore.enabled={playstore}
abi.type={abi}
avd.id={name}
avd.ini.encoding=UTF-8
avd.name={name}
disk.cachePartition=yes
disk.cachePartition.size=66MB
disk.dataPartition.size={data}
disk.systemPartition.size=0
disk.vendorPartition.size=0
fastboot.forceChosenSnapshotBoot=no
fastboot.forceColdBoot=no
fastboot.forceFastBoot=yes
hw.accelerometer=yes
hw.audioInput=yes
hw.audioOutput=yes
hw.battery=yes
hw.camera.back=emulated
hw.camera.front=none
hw.cpu.arch={arch}
hw.cpu.ncore={cores}
hw.dPad=no
hw.device.manufacturer=Google
hw.device.name=Custom
hw.display1.density=0
hw.display1.flag=0
hw.display1.height=0
hw.display1.width=0
hw.display2.density=0
hw.display2.flag=0
hw.display2.height=0
hw.display2.width=0
hw.display3.density=0
hw.display3.flag=0
hw.display3.height=0
hw.display3.width=0
hw.gltransport=pipe
hw.gps=yes
hw.gpu.enabled={gpu_enabled}
hw.gpu.mode={gpu_mode}
hw.gsmModem=yes
hw.gyroscope=yes
hw.initialOrientation=portrait
hw.keyboard=yes
hw.lcd.backlight=yes
hw.lcd.circular=false
hw.lcd.density={dpi}
hw.lcd.depth=32
hw.lcd.height={h}
hw.lcd.transparent=false
hw.lcd.vsync=60
hw.lcd.width={w}
hw.mainKeys=no
hw.ramSize={ram}
hw.screen=multi-touch
hw.sdCard=yes
hw.sensors.light=yes
hw.sensors.magnetic_field=yes
hw.sensors.orientation=yes
hw.sensors.pressure=yes
hw.sensors.proximity=yes
hw.trackBall=no
hw.useext4=yes
image.sysdir.1={sysdir}
{external}kernel.newDeviceNaming=autodetect
kernel.supportsYaffs2=autodetect
runtime.network.latency=none
runtime.network.speed=full
sdcard.size=512 MB
showDeviceFrame=no
tag.display={tag_display}
tag.displaynames={tag_display}
tag.id={tag}
tag.ids={tag}
target=android-{api}
vm.heapSize={heap}
"#,
        playstore = if resolved_tag.contains("playstore") { "yes" } else { "no" },
        abi = spec.abi,
        arch = if spec.abi.starts_with("arm") { "arm64" } else { "x86_64" },
        name = name,
        data = data,
        ram = ram,
        cores = spec.cores.clamp(1, 16),
        dpi = spec.dpi.max(120),
        w = w,
        h = h,
        gpu_enabled = gpu_enabled,
        gpu_mode = gpu_mode,
        sysdir = if image.external { image.path } else { sysdir_for_parts(&resolved_api, &resolved_tag, &spec.abi) },
        external = if image.external { "qgenie.external=yes\n" } else { "" },
        tag = resolved_tag,
        tag_display = match resolved_tag.as_str() {
            "playstore" | "google_apis_playstore" => "Google Play",
            "aosp" | "default" => "AOSP",
            "google_apis" => "Google APIs",
            tag => tag,
        },
        api = resolved_api,
        heap = format!("{}M", (spec.ram_mb / 8).clamp(128, 1024)),
    );

    fs::write(avd_dir.join("config.ini"), cfg).map_err(|e| format!("写 config.ini 失败: {e}"))?;

    // 指向 AVD 目录的 .ini（emulator 靠它找到 avd 目录）
    let ini = format!(
        "avd.ini.encoding=UTF-8\npath={}\ntarget=android-{}\n",
        avd_dir.display(),
        resolved_api
    );
    use std::io::Write;
    fs::OpenOptions::new().write(true).create_new(true)
        .open(Path::new(&sdk.avd_home).join(format!("{name}.ini")))
        .and_then(|mut f| f.write_all(ini.as_bytes()))
        .map_err(|e| format!("写 {name}.ini 失败: {e}"))?;

    // SELinux 想改得靠启动参数，记下来供 start_avd 使用
    if spec.selinux_permissive {
        let _ = fs::write(avd_dir.join("qgenie.selinux"), selinux);
    }

    // 新建实例首次开机时自动应用系统设置与安装预装目录中的 APK
    crate::preinstall::mark_first_boot_pending(&avd_dir);
    crate::preinstall::set_helper_choice(&avd_dir, spec.install_helper)?;
    crate::preinstall::mark_pending(&avd_dir);
    if let Some(mut fb) = spec.first_boot.clone() {
        if let Some(slim) = spec.slim_google {
            fb.slim_google = slim;
        }
        if resolved_tag != "google_apis" {
            fb.slim_google = false;
        }
        crate::preinstall::write_first_boot_override(&avd_dir, &fb);
    } else if resolved_tag == "google_apis" {
        if let Some(slim) = spec.slim_google {
            crate::preinstall::write_slim_google_override(&avd_dir, slim);
        }
    }

    // AVD 名缓存可能残留同名旧项
    forget_serial(name);
    Ok(name.to_string())
}

/// 修改已有 AVD 的可变项。名称与系统镜像不可改（跟 UI 上的「创建后不可修改」一致）。
/// 只改动 config.ini 里那几行，不重写整个文件，避免丢掉 emulator 自己维护的字段。
pub fn update_avd(sdk: &SdkPaths, spec: &NewAvdSpec) -> Result<(), String> {
    let name = spec.name.trim();
    if !avd_exists(sdk, name) {
        return Err(format!("实例 {name} 不存在"));
    }
    let path = PathBuf::from(&sdk.avd_home)
        .join(format!("{name}.avd"))
        .join("config.ini");
    let txt = fs::read_to_string(&path).map_err(|e| format!("读 config.ini 失败: {e}"))?;

    let w = spec.width.max(320) & !1;
    let h = spec.height.max(480) & !1;
    let (gpu_enabled, gpu_mode) = match spec.gpu.as_str() {
        "off" => ("no", "guest"),
        "swiftshader" => ("yes", "swiftshader_indirect"),
        _ => ("yes", "host"),
    };
    let set = |key: &str, val: &str, body: String| -> String {
        let mut out = String::new();
        let mut done = false;
        for line in body.lines() {
            if line.starts_with(&format!("{key}=")) {
                out.push_str(&format!("{key}={val}\n"));
                done = true;
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
        if !done {
            out.push_str(&format!("{key}={val}\n"));
        }
        out
    };

    let mut out = txt;
    out = set("hw.lcd.width", &w.to_string(), out);
    out = set("hw.lcd.height", &h.to_string(), out);
    out = set("hw.lcd.density", &spec.dpi.max(120).to_string(), out);
    out = set("hw.ramSize", &format!("{}M", spec.ram_mb.max(1024)), out);
    out = set("hw.cpu.ncore", &spec.cores.clamp(1, 16).to_string(), out);
    out = set("hw.gpu.enabled", gpu_enabled, out);
    out = set("hw.gpu.mode", gpu_mode, out);
    out = set(
        "disk.dataPartition.size",
        &format!("{}G", spec.disk_gb.max(2)),
        out,
    );
    // 分辨率改了之后，缓存的快照分辨率对不上，强制冷启动更安全
    out = set("fastboot.forceColdBoot", "yes", out);

    fs::write(&path, out).map_err(|e| format!("写 config.ini 失败: {e}"))?;

    // SELinux 想改得靠启动参数，记在 AVD 目录里由 start_avd 读。
    // 改配置时也要同步：以前只有 create 写这个文件，用户改了就等于没改。
    let marker = PathBuf::from(&sdk.avd_home)
        .join(format!("{name}.avd"))
        .join("qgenie.selinux");
    if spec.selinux_permissive {
        fs::write(&marker, "permissive").map_err(|e| format!("写 SELinux 标记失败: {e}"))?;
    } else {
        let _ = fs::remove_file(&marker);
    }
    Ok(())
}

/// 删除 AVD（三点菜单里可以扩展用，先提供能力）。
pub fn delete_avd(sdk: &SdkPaths, name: &str) -> Result<(), String> {
    if !avd_exists(sdk, name) {
        return Err(format!("实例 {name} 不存在"));
    }
    let dir = PathBuf::from(&sdk.avd_home).join(format!("{name}.avd"));
    let ini = PathBuf::from(&sdk.avd_home).join(format!("{name}.ini"));
    fs::remove_dir_all(&dir).map_err(|e| format!("删除目录失败: {e}"))?;
    let _ = fs::remove_file(ini);
    forget_serial(name);
    Ok(())
}

fn avd_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    AVD_NAME_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn avd_name_cached(sdk: &SdkPaths, serial: &str) -> String {
    if let Ok(g) = avd_cache().lock() {
        if let Some(v) = g.get(serial) {
            return v.clone();
        }
    }

    let mut name = String::new();
    if let Ok(o) = crate::host::background(&sdk.adb)
        .args(["-s", serial, "emu", "avd", "name"])
        .output()
    {
        let t = String::from_utf8_lossy(&o.stdout);
        name = t.lines().next().unwrap_or("").trim().to_string();
    }
    // 只有查到非空才缓存：设备刚起来时可能还答不上来，下一轮要能重试
    if !name.is_empty() {
        if let Ok(mut g) = avd_cache().lock() {
            g.insert(serial.to_string(), name.clone());
        }
    }
    name
}

#[derive(Clone, Debug, Default)]
struct PhysicalMeta {
    session_key: String,
    model: String,
    manufacturer: String,
    api: String,
    width: u32,
    height: u32,
    dpi: u32,
}

static PHYSICAL_CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, PhysicalMeta>>> =
    std::sync::OnceLock::new();

fn physical_cache() -> &'static std::sync::Mutex<HashMap<String, PhysicalMeta>> {
    PHYSICAL_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 判断 serial 是否属于无线/TCP ADB（`ip:port` 或 Android 11+ mDNS `_adb-tls-connect._tcp`）。
pub fn is_wireless_serial(serial: &str) -> bool {
    let s = serial.trim();
    if s.is_empty() || s.starts_with("emulator-") {
        return false;
    }
    s.contains(':') || s.contains("_adb-tls-connect")
}

/// 将设备 serial 归类为 "emulator" / "remote" / "wifi" / "usb"。
pub(crate) fn classify_device_kind(serial: &str, is_bound_remote: bool) -> &'static str {
    if serial.starts_with("emulator-") {
        "emulator"
    } else if is_bound_remote {
        "remote"
    } else if is_wireless_serial(serial) {
        "wifi"
    } else {
        "usb"
    }
}

/// 清理真机显示/会话名中的非法文件名字符（会话目录要以它命名）。
pub(crate) fn sanitize_device_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '-'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    trimmed.chars().take(40).collect()
}

/// 为物理真机生成可读且不重名的实例名（如 `Pixel 8`，重名时附带 serial 尾号 `Pixel 8 (01AB)`）。
pub(crate) fn physical_display_name(
    model: &str,
    serial: &str,
    used: &std::collections::HashSet<String>,
) -> String {
    let base_raw = if !model.trim().is_empty() {
        model.trim()
    } else {
        serial.trim()
    };
    let mut base = sanitize_device_name(base_raw);
    if base.is_empty() {
        base = "Android".into();
    }
    if !used.contains(&base) {
        return base;
    }
    let clean_ser: String = serial
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let suffix: String = if clean_ser.len() > 4 {
        clean_ser[clean_ser.len() - 4..].to_string()
    } else if !clean_ser.is_empty() {
        clean_ser
    } else {
        "dev".into()
    };
    let candidate = format!("{base} ({suffix})");
    if !used.contains(&candidate) {
        return candidate;
    }
    for n in 2..=99 {
        let alt = format!("{base} ({suffix}-{n})");
        if !used.contains(&alt) {
            return alt;
        }
    }
    format!("{base}-{suffix}")
}

/// 解析单次组合 shell 命令返回的真机属性。
fn parse_physical_probe(text: &str, serial: &str) -> PhysicalMeta {
    let parts: Vec<&str> = text.split("__P__").collect();
    let get = |i: usize| parts.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
    let model = get(0);
    let manufacturer = get(1);
    let api = get(2);
    let (width, height) = parse_wm_size(&get(3)).unwrap_or((1080, 2400));
    let dpi = parse_wm_density(&get(4)).unwrap_or(420);
    // 显示名取决于同型号设备的上线顺序，不能用它直接选历史。
    let base = physical_display_name(&model, serial, &Default::default());
    let alias = physical_display_name(&model, serial, &[base.clone()].into());
    let hardware = get(5);
    let id = match hardware.as_str() {
        "" | "unknown" | "null" | "0123456789ABCDEF" => serial,
        id if id.chars().all(|c| c == '0') => serial,
        id => id,
    };
    PhysicalMeta {
        session_key: crate::store::physical_key(id, &[base, alias]),
        model,
        manufacturer,
        api,
        width,
        height,
        dpi,
    }
}

fn physical_meta_cached(sdk: &SdkPaths, serial: &str) -> PhysicalMeta {
    if let Ok(g) = physical_cache().lock() {
        if let Some(m) = g.get(serial) {
            return m.clone();
        }
    }
    let mut cmd = crate::host::background(&sdk.adb);
    cmd.args([
        "-s",
        serial,
        "shell",
        "getprop ro.product.model; echo __P__; getprop ro.product.manufacturer; echo __P__; getprop ro.build.version.release; echo __P__; wm size; echo __P__; wm density; echo __P__; getprop ro.serialno",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let meta = cmd
        .output()
        .map(|o| parse_physical_probe(&String::from_utf8_lossy(&o.stdout), serial))
        .unwrap_or_else(|_| PhysicalMeta {
            session_key: crate::store::physical_key(serial, &[]),
            ..Default::default()
        });
    if !meta.model.is_empty() || !meta.api.is_empty() || meta.width > 0 {
        if let Ok(mut g) = physical_cache().lock() {
            g.insert(serial.to_string(), meta.clone());
        }
    }
    meta
}

/// 设备下线时清掉对应缓存（serial 会被复用）。
pub fn forget_serial(serial: &str) {
    if let Ok(mut g) = avd_cache().lock() {
        g.remove(serial);
    }
    if let Ok(mut g) = physical_cache().lock() {
        g.remove(serial);
    }
}

/// serial → AVD 名。占用监控要用它把「设备」映射回「本进程启动的那个 emulator 进程」，
/// 否则多实例同时跑时只能看到所有 qemu 的总和。
pub fn avd_of_serial(sdk: &SdkPaths, serial: &str) -> String {
    avd_name_cached(sdk, serial)
}

/// 设备列表的实时快照，由常驻 `adb track-devices` 线程维护。
///
/// 为什么不让前端每 2 秒调 `adb devices`：那是一次进程 fork + 35–40ms 的同步等待，
/// 落在 WebView 的 IPC 回调路径上，实测会周期性挤掉一帧（见 docs/卡顿归因与修复.md）。
/// `adb track-devices` 是一条长连接，设备增删时由 adb server 主动推送。
///
/// 协议（实测确认，不是照文档猜）：每次变化先发 4 位十六进制长度 + `\r\n`，
/// 再发该长度的内容，每行 `<serial>\t<state>`；列表为空时内容长度为 0（即只有 `0000`）。
static DEV_SNAPSHOT: std::sync::OnceLock<std::sync::Mutex<Option<Vec<DeviceInfo>>>> =
    std::sync::OnceLock::new();

fn dev_snapshot() -> &'static std::sync::Mutex<Option<Vec<DeviceInfo>>> {
    DEV_SNAPSHOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// 常驻线程是否已启动（只启动一次）。
static TRACK_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// 复用已连接设备的归属缓存，关闭窗口时不阻塞主线程查询 ADB。
pub fn online_local_names(sdk: &SdkPaths) -> Vec<String> {
    let online = dev_snapshot().lock().unwrap().clone().unwrap_or_default();
    let names = avd_cache().lock().unwrap();
    online.iter().filter(|d| d.state == "device" && d.serial.starts_with("emulator-"))
        .filter_map(|d| names.get(&d.serial))
        .filter(|name| valid_name(name) && avd_exists(sdk, name))
        .cloned().collect()
}

fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let _ = crate::host::background("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
    }
    #[cfg(not(windows))]
    {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}

/// 启动时调用：清掉本程序之前留下的孤儿 track-devices。
/// 只杀「命令行以 track-devices 结尾、且父进程已不存在」的，不会误伤别的东西。
pub fn reap_stale_track() {
    #[cfg(windows)]
    {
        let json = match crate::host::background("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='adb.exe'\" | \
                 Where-Object { $_.CommandLine -match 'track-devices' } | \
                 Select-Object ProcessId,ParentProcessId | ConvertTo-Json -Compress",
            ])
            .output()
        {
            Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
            Err(_) => return,
        };
        let v: serde_json::Value = match serde_json::from_str(json.trim()) {
            Ok(v) => v,
            Err(_) => return,
        };
        let items: Vec<&serde_json::Value> = match v {
            serde_json::Value::Array(ref a) => a.iter().collect(),
            serde_json::Value::Object(_) => vec![&v],
            _ => return,
        };
        let me = std::process::id();
        for it in items {
            let pid = it.get("ProcessId").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            let ppid = it.get("ParentProcessId").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            // 自己的不动；父进程还是自己的不动（正在进行时）
            if pid == 0 || pid == me || ppid == me {
                continue;
            }
            let parent_alive = crate::host::background("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "if (Get-Process -Id {} -ErrorAction SilentlyContinue) {{ 1 }} else {{ 0 }}",
                        ppid
                    ),
                ])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
                .unwrap_or(true); // 判断不了就当活着，宁可不杀
            if !parent_alive {
                kill_pid(pid);
            }
        }
    }
}

fn parse_track_list(text: &str) -> Vec<DeviceInfo> {
    let mut v = vec![];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split('\t');
        let serial = match it.next() {
            Some(s) if !s.is_empty() => s,
            _ => continue,
        };
        let state = it.next().unwrap_or("unknown").trim();
        v.push(DeviceInfo {
            serial: serial.to_string(),
            state: state.to_string(),
            avd: String::new(), // AVD / 真机名在 list_devices 里按需补
            ..Default::default()
        });
    }
    v
}

/// 起一个常驻线程跟着 adb server 的设备列表。幂等，重复调用无副作用。
pub fn start_track_devices(sdk: &SdkPaths) {
    if TRACK_STARTED.set(()).is_err() {
        return;
    }
    reap_stale_track();
    let adb = sdk.adb.clone();
    std::thread::spawn(move || loop {
        if crate::host::services_stopped() { break; }
        match crate::host::background(&adb)
            .arg("track-devices")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                use std::io::Read;
                if let Some(mut out) = child.stdout.take() {
                    let _service = crate::host::Service::own(child);
                    loop {
                        // 读 4 位长度
                        let mut len_buf = [0u8; 4];
                        if out.read_exact(&mut len_buf).is_err() {
                            break;
                        }
                        let hex = String::from_utf8_lossy(&len_buf).to_string();
                        let n = match usize::from_str_radix(hex.trim(), 16) {
                            Ok(n) => n,
                            Err(_) => break, // 协议乱了，重连
                        };
                        let mut body = vec![0u8; n];
                        if n > 0 && out.read_exact(&mut body).is_err() {
                            break;
                        }
                        let text = String::from_utf8_lossy(&body).to_string();
                        let list = parse_track_list(&text);
                        crate::ui::retain_online(|s| list.iter().any(|d| d.serial == s && d.state == "device"));
                        // 设备下线就清掉它的 AVD / 真机元数据缓存（serial 会被复用）
                        let alive: Vec<String> = list.iter().map(|d| d.serial.clone()).collect();
                        let mut stale: Vec<String> = match avd_cache().lock() {
                            Ok(g) => g
                                .keys()
                                .filter(|k| !alive.iter().any(|a| a == *k))
                                .cloned()
                                .collect(),
                            Err(_) => vec![],
                        };
                        if let Ok(g) = physical_cache().lock() {
                            for k in g.keys() {
                                if !alive.iter().any(|a| a == k) && !stale.iter().any(|s| s == k) {
                                    stale.push(k.clone());
                                }
                            }
                        }
                        for k in stale {
                            forget_serial(&k);
                        }
                        if let Ok(mut g) = dev_snapshot().lock() {
                            *g = Some(list);
                        }
                    }
                }
            }
            Err(_) => {}
        }
        // ADB 重启后原转发端口不再可信。
        crate::ui::retain_online(|_| false);
        // adb server 重启 / 被杀：稍等重连
        std::thread::sleep(std::time::Duration::from_millis(1500));
    });
}

/// 取设备列表：优先用常驻线程的快照，没有快照时回退到一次 `adb devices`。
pub fn list_devices(sdk: &SdkPaths) -> Result<Vec<DeviceInfo>, String> {
    start_track_devices(sdk);

    let cached = dev_snapshot().lock().ok().and_then(|g| g.clone());
    let mut base = match cached {
        Some(v) => v,
        None => adb_devices_once(sdk)?,   // 线程刚起、还没收到第一份列表
    };

    // 补实例名与来源分类：
    //   · emulator-* → 本地模拟器（反查 AVD 名）
    //   · 已绑定 remotes.json → 远程实例
    //   · 其余在线设备 → USB / 无线真机（一次组合探测并缓存，避免每次轮询 fork adb）
    let mut used_names: std::collections::HashSet<String> = list_remotes()
        .into_iter()
        .map(|r| r.name)
        .collect();
    // 第一轮先填好分类、emulator 与 remote 名字，把名字占位记入 used_names，避免真机名撞名
    for d in base.iter_mut() {
        let bound_remote = if d.serial.starts_with("emulator-") {
            None
        } else {
            remote_name_by_addr(&d.serial)
        };
        d.kind = classify_device_kind(&d.serial, bound_remote.is_some()).to_string();
        if d.state != "device" {
            continue;
        }
        if d.kind == "emulator" {
            d.avd = avd_name_cached(sdk, &d.serial);
            if !d.avd.is_empty() {
                used_names.insert(d.avd.clone());
            }
        } else if let Some(rn) = bound_remote {
            d.avd = rn;
        }
    }
    // 第二轮补齐 USB / 无线真机元数据与防碰撞名称
    for d in base.iter_mut() {
        if d.state != "device" || (d.kind != "usb" && d.kind != "wifi") {
            continue;
        }
        let meta = physical_meta_cached(sdk, &d.serial);
        d.session_key = meta.session_key;
        d.model = meta.model.clone();
        d.manufacturer = meta.manufacturer;
        d.api = meta.api;
        d.width = meta.width;
        d.height = meta.height;
        d.dpi = meta.dpi;
        let name = physical_display_name(&meta.model, &d.serial, &used_names);
        used_names.insert(name.clone());
        d.avd = name;
    }
    Ok(base)
}

/// 一次性抓取（只作为常驻线程就绪前的兜底）。
fn adb_devices_once(sdk: &SdkPaths) -> Result<Vec<DeviceInfo>, String> {
    let mut cmd = crate::host::background(&sdk.adb);
    cmd.arg("devices");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!("无法调用 adb: {e}"))?;

    let text = String::from_utf8_lossy(&out.stdout);
    let mut v = vec![];
    for line in text.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('*') {
            continue;
        }
        let mut it = line.split_whitespace();
        if let (Some(serial), Some(state)) = (it.next(), it.next()) {
            v.push(DeviceInfo {
                serial: serial.to_string(),
                state: state.to_string(),
                avd: String::new(),
                ..Default::default()
            });
        }
    }
    Ok(v)
}

/* ---------- 远程 ADB 实例管理 ---------- */

fn remotes_path() -> PathBuf {
    crate::paths::config().join("remotes.json")
}

fn load_remotes_disk() -> Vec<RemoteSpec> {
    let Ok(txt) = fs::read_to_string(remotes_path()) else {
        return Vec::new();
    };
    serde_json::from_str(&txt).unwrap_or_default()
}

fn save_remotes_disk(list: &[RemoteSpec]) {
    let p = remotes_path();
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Ok(s) = serde_json::to_string_pretty(list) {
        let _ = fs::write(&p, s);
    }
}

static REMOTES: std::sync::OnceLock<std::sync::Mutex<Vec<RemoteSpec>>> = std::sync::OnceLock::new();

fn remotes_cell() -> &'static std::sync::Mutex<Vec<RemoteSpec>> {
    REMOTES.get_or_init(|| std::sync::Mutex::new(load_remotes_disk()))
}

pub fn list_remotes() -> Vec<RemoteSpec> {
    remotes_cell().lock().unwrap().clone()
}

pub fn find_remote(name: &str) -> Option<RemoteSpec> {
    remotes_cell()
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.name == name)
        .cloned()
}

pub fn remote_name_by_addr(serial: &str) -> Option<String> {
    let s = serial.trim();
    remotes_cell()
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.addr.eq_ignore_ascii_case(s))
        .map(|r| r.name.clone())
}

/// 远程实例名称校验：允许中文与常规字符，但禁止路径穿越和 Windows 非法文件名字符（会话目录要以它命名）。
pub fn valid_remote_name(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 48 || n == "." || n == ".." {
        return false;
    }
    if n.starts_with('.') || n.ends_with('.') {
        return false;
    }
    !n.chars().any(|c| {
        c.is_control()
            || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    })
}

/// 规范化远程 ADB 地址为 `host:port`（默认端口 5555，支持直接粘贴 `adb connect host:port`）。
pub fn normalize_adb_addr(raw: &str) -> Result<String, String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return Err("请填写远程 ADB 地址（例如 192.168.1.10:5555）".into());
    }
    // 允许用户直接把云手机控制台给的整条 `adb connect host:port` 粘贴进来
    if let Some(rest) = s
        .strip_prefix("adb ")
        .or_else(|| s.strip_prefix("ADB "))
    {
        let rest = rest.trim();
        if let Some(after) = rest
            .strip_prefix("connect ")
            .or_else(|| rest.strip_prefix("CONNECT "))
        {
            s = after.trim();
        }
    }
    if let Some(after) = s.strip_prefix("tcp://").or_else(|| s.strip_prefix("TCP://")) {
        s = after.trim();
    }
    s = s.trim_end_matches('/');
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("ADB 地址格式无效，不能包含空格或控制字符".into());
    }
    let (host, port) = if s.starts_with('[') {
        let end = s
            .find(']')
            .ok_or_else(|| "IPv6 地址缺少右括号 `]`".to_string())?;
        let h = &s[1..end];
        let rest = &s[end + 1..];
        let p = if rest.is_empty() {
            5555u16
        } else if let Some(ps) = rest.strip_prefix(':') {
            ps.parse::<u16>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| format!("端口无效：{ps}"))?
        } else {
            return Err("IPv6 地址后只能跟 `:端口`".into());
        };
        (format!("[{h}]"), p)
    } else if let Some((h, ps)) = s.rsplit_once(':') {
        let p = ps
            .parse::<u16>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| format!("端口无效：{ps}"))?;
        (h.to_string(), p)
    } else {
        (s.to_string(), 5555u16)
    };

    let host_check = host.trim_start_matches('[').trim_end_matches(']');
    if host_check.is_empty()
        || !host_check
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
    {
        return Err(format!("主机名无效：{host}"));
    }
    Ok(format!("{host}:{port}"))
}

pub fn bind_remote(
    sdk: Option<&SdkPaths>,
    name: &str,
    raw_addr: &str,
    old_name: Option<&str>,
    probe: Option<&RemoteProbe>,
) -> Result<AvdInfo, String> {
    let name = name.trim();
    if !valid_remote_name(name) {
        return Err("名称不能为空，最多 48 字，且不能包含 / \\ : * ? \" < > |".into());
    }
    let addr = normalize_adb_addr(raw_addr)?;
    let old = old_name.map(|s| s.trim()).filter(|s| !s.is_empty());

    if let Some(sdk) = sdk {
        if avd_exists(sdk, name) {
            return Err(format!("本地 AVD「{name}」已占用该名称，请换一个"));
        }
    }

    let mut g = remotes_cell().lock().unwrap();
    if g.iter().any(|r| r.name == name && old != Some(r.name.as_str())) {
        return Err(format!("远程实例「{name}」已存在"));
    }
    if g.iter()
        .any(|r| r.addr.eq_ignore_ascii_case(&addr) && old != Some(r.name.as_str()))
    {
        return Err(format!("地址 {addr} 已被其他远程实例绑定"));
    }

    let prev = old.and_then(|o| g.iter().find(|r| r.name == o).cloned());
    let spec = RemoteSpec {
        name: name.to_string(),
        addr,
        width: probe.map(|p| p.width).filter(|v| *v > 0).or_else(|| prev.as_ref().map(|p| p.width)).unwrap_or(0),
        height: probe.map(|p| p.height).filter(|v| *v > 0).or_else(|| prev.as_ref().map(|p| p.height)).unwrap_or(0),
        dpi: probe.map(|p| p.dpi).filter(|v| *v > 0).or_else(|| prev.as_ref().map(|p| p.dpi)).unwrap_or(0),
        api: probe.map(|p| p.api.clone()).filter(|v| !v.is_empty()).or_else(|| prev.as_ref().map(|p| p.api.clone())).unwrap_or_default(),
        model: probe.map(|p| p.model.clone()).filter(|v| !v.is_empty()).or_else(|| prev.as_ref().map(|p| p.model.clone())).unwrap_or_default(),
        root: probe.map(|p| p.root).or_else(|| prev.as_ref().map(|p| p.root)).unwrap_or(false),
    };

    if let Some(o) = old {
        if let Some(slot) = g.iter_mut().find(|r| r.name == o) {
            *slot = spec.clone();
        } else {
            g.push(spec.clone());
        }
    } else {
        g.push(spec.clone());
    }
    save_remotes_disk(&g);
    Ok(spec.to_avd_info())
}

pub fn unbind_remote(name: &str) -> Result<Option<RemoteSpec>, String> {
    let mut g = remotes_cell().lock().unwrap();
    let Some(pos) = g.iter().position(|r| r.name == name) else {
        return Ok(None);
    };
    let removed = g.remove(pos);
    save_remotes_disk(&g);
    Ok(Some(removed))
}

pub fn update_remote_probe(name: &str, probe: &RemoteProbe) -> Option<AvdInfo> {
    let mut g = remotes_cell().lock().unwrap();
    let slot = g.iter_mut().find(|r| r.name == name)?;
    if probe.width > 0 && probe.height > 0 {
        slot.width = probe.width;
        slot.height = probe.height;
    }
    if probe.dpi > 0 {
        slot.dpi = probe.dpi;
    }
    if !probe.api.is_empty() {
        slot.api = probe.api.clone();
    }
    if !probe.model.is_empty() {
        slot.model = probe.model.clone();
    }
    slot.root = probe.root;
    let info = slot.to_avd_info();
    save_remotes_disk(&g);
    Some(info)
}

pub(crate) fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    // 优先 Override size，其次 Physical size
    let mut physical = None;
    for line in text.lines() {
        let l = line.trim();
        let val = l
            .strip_prefix("Override size:")
            .map(|v| (true, v))
            .or_else(|| l.strip_prefix("Physical size:").map(|v| (false, v)));
        if let Some((is_override, v)) = val {
            if let Some((ws, hs)) = v.trim().split_once('x') {
                if let (Ok(w), Ok(h)) = (ws.trim().parse::<u32>(), hs.trim().parse::<u32>()) {
                    if w > 0 && h > 0 {
                        if is_override {
                            return Some((w, h));
                        }
                        physical = Some((w, h));
                    }
                }
            }
        }
    }
    physical
}

pub(crate) fn parse_wm_density(text: &str) -> Option<u32> {
    let mut physical = None;
    for line in text.lines() {
        let l = line.trim();
        let val = l
            .strip_prefix("Override density:")
            .map(|v| (true, v))
            .or_else(|| l.strip_prefix("Physical density:").map(|v| (false, v)));
        if let Some((is_override, v)) = val {
            if let Ok(d) = v.trim().parse::<u32>() {
                if d > 0 {
                    if is_override {
                        return Some(d);
                    }
                    physical = Some(d);
                }
            }
        }
    }
    physical
}

/// 通过 `adb connect` 连接远程设备，校验状态并探测机型、系统版本、分辨率和 root 权限。
pub fn probe_remote_device(adb: &str, raw_addr: &str) -> Result<RemoteProbe, String> {
    let addr = normalize_adb_addr(raw_addr)?;
    let t0 = std::time::Instant::now();
    let out = crate::host::background(adb)
        .args(["connect", &addr])
        .output()
        .map_err(|e| format!("调用 adb 失败: {e}"))?;
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string();
    let low = msg.to_ascii_lowercase();
    if low.contains("unable to connect")
        || low.contains("failed to connect")
        || low.contains("cannot connect")
        || low.contains("refused")
        || low.contains("no route")
        || low.contains("timed out")
    {
        return Err(format!("无法连接 {addr}：{msg}"));
    }

    // 检查设备在 adb devices 中的真实状态（避免连上了但 unauthorized / offline）
    let mut state = String::new();
    for _ in 0..5 {
        if let Ok(dev_out) = crate::host::background(adb).arg("devices").output() {
            let txt = String::from_utf8_lossy(&dev_out.stdout);
            for line in txt.lines().skip(1) {
                let mut it = line.split_whitespace();
                if let (Some(ser), Some(st)) = (it.next(), it.next()) {
                    if ser.eq_ignore_ascii_case(&addr) {
                        state = st.to_string();
                        break;
                    }
                }
            }
        }
        if state == "device" || state == "unauthorized" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if state == "unauthorized" {
        return Err(format!("已连上 {addr}，但远程设备未授权 ADB 调试（请在设备上点允许）"));
    }
    if state != "device" {
        return Err(format!(
            "连接 {addr} 未就绪（状态：{}）{}",
            if state.is_empty() { "未在线" } else { &state },
            if msg.is_empty() { String::new() } else { format!(" · {msg}") }
        ));
    }

    let sh = |cmd: &str| -> String {
        crate::host::background(adb)
            .args(["-s", &addr, "shell", cmd])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    let size_txt = sh("wm size");
    let dens_txt = sh("wm density");
    let (width, height) = parse_wm_size(&size_txt).unwrap_or((1080, 2400));
    let dpi = parse_wm_density(&dens_txt).unwrap_or(420);
    let api = sh("getprop ro.build.version.release");
    let model = sh("getprop ro.product.model");
    let root = sh("id -u") == "0";
    let ms = t0.elapsed().as_millis() as u64;

    Ok(RemoteProbe {
        addr,
        width,
        height,
        dpi,
        api,
        model,
        root,
        ms,
    })
}

pub fn disconnect_remote(adb: &str, addr: &str) {
    let mut cmd = crate::host::background(adb);
    cmd.args(["disconnect", addr]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let _ = cmd.output();
}

/// 从 `ip route` 或 `ip addr` 输出中提取设备的局域网 IPv4 地址（排除 127.0.0.1 与链路本地）。
pub(crate) fn parse_wlan_ipv4(text: &str) -> Option<String> {
    let valid_lan = |ip: &str| -> bool {
        let octets: Vec<&str> = ip.split('.').collect();
        if octets.len() != 4 {
            return false;
        }
        let Ok(a) = octets[0].parse::<u8>() else { return false };
        let Ok(b) = octets[1].parse::<u8>() else { return false };
        if octets[2].parse::<u8>().is_err() || octets[3].parse::<u8>().is_err() {
            return false;
        }
        !(a == 0 || a == 127 || (a == 169 && b == 254))
    };
    // 优先匹配 `ip route` 里的 `src <ip>`（优先 wlan 接口行）
    let mut fallback: Option<String> = None;
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let is_wlan = line.contains("wlan");
        for win in tokens.windows(2) {
            if win[0] == "src" && valid_lan(win[1]) {
                if is_wlan {
                    return Some(win[1].to_string());
                }
                if fallback.is_none() {
                    fallback = Some(win[1].to_string());
                }
            } else if win[0] == "inet" {
                let ip = win[1].split('/').next().unwrap_or("");
                if valid_lan(ip) {
                    if is_wlan {
                        return Some(ip.to_string());
                    }
                    if fallback.is_none() {
                        fallback = Some(ip.to_string());
                    }
                }
            }
        }
    }
    fallback
}

/// Android 11+ 无线调试配对：`adb pair <host:port> <code>`。
pub fn adb_pair(adb: &str, raw_addr: &str, raw_code: &str) -> Result<String, String> {
    let addr = normalize_adb_addr(raw_addr)?;
    let code = raw_code.trim();
    if code.is_empty() || code.len() > 16 || !code.chars().all(|c| c.is_ascii_digit()) {
        return Err("请填写手机「无线调试 → 使用配对码配对」显示的 6 位数字配对码".into());
    }
    let mut cmd = crate::host::background(adb);
    cmd.args(["pair", &addr, code]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!("调用 adb pair 失败: {e}"))?;
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string();
    let low = msg.to_ascii_lowercase();
    if out.status.success() && (low.contains("successfully paired") || !low.contains("failed")) {
        Ok(if msg.is_empty() {
            format!("已成功配对 {addr}")
        } else {
            msg
        })
    } else {
        Err(if msg.is_empty() {
            format!("配对 {addr} 失败，请核对配对端口和 6 位配对码")
        } else {
            format!("配对失败：{msg}")
        })
    }
}

/// 将已插 USB 的真机切换为无线 ADB（`adb tcpip <port>` + `adb connect <ip>:<port>`），
/// 成功后可直接拔掉数据线继续投屏和操控。
pub fn adb_enable_tcpip(adb: &str, serial: &str, port: u16) -> Result<String, String> {
    let s = serial.trim();
    if s.is_empty() || s.starts_with("emulator-") {
        return Err("仅支持对 USB 连接的实体真机切换无线 ADB".into());
    }
    if is_wireless_serial(s) {
        return Err(format!("设备 {s} 已经是无线连接"));
    }
    let port = if port == 0 { 5555 } else { port };

    let run_sh = |arg: &str| -> String {
        let mut c = crate::host::background(adb);
        c.args(["-s", s, "shell", arg]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000);
        }
        c.output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    };

    let ip = parse_wlan_ipv4(&run_sh("ip route"))
        .or_else(|| parse_wlan_ipv4(&run_sh("ip -f inet addr show wlan0")))
        .ok_or_else(|| "未检测到手机 Wi-Fi 局域网 IP，请确认手机与电脑已连接同一局域网".to_string())?;

    let mut tcp = crate::host::background(adb);
    tcp.args(["-s", s, "tcpip", &port.to_string()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        tcp.creation_flags(0x0800_0000);
    }
    let tcp_out = tcp.output().map_err(|e| format!("执行 adb tcpip 失败: {e}"))?;
    if !tcp_out.status.success() {
        let err = String::from_utf8_lossy(&tcp_out.stderr).trim().to_string();
        return Err(format!("开启无线端口失败：{err}"));
    }

    std::thread::sleep(std::time::Duration::from_millis(900));
    let addr = format!("{ip}:{port}");
    let mut conn = crate::host::background(adb);
    conn.args(["connect", &addr]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        conn.creation_flags(0x0800_0000);
    }
    let conn_out = conn.output().map_err(|e| format!("执行 adb connect 失败: {e}"))?;
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&conn_out.stdout),
        String::from_utf8_lossy(&conn_out.stderr)
    )
    .trim()
    .to_string();
    let low = msg.to_ascii_lowercase();
    if low.contains("unable to connect") || low.contains("failed") || low.contains("refused") {
        return Err(format!("已开启 {addr}，但连接失败：{msg}"));
    }
    Ok(addr)
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    fn tmp_sdk() -> SdkPaths {
        let base = std::env::temp_dir().join(format!("qgenie-snap-{}", std::process::id()));
        SdkPaths {
            image_root: PathBuf::new(),
            root: String::new(),
            emulator: String::new(),
            adb: String::new(),
            avd_home: base.to_string_lossy().to_string(),
        }
    }

    fn seed(sdk: &SdkPaths, name: &str, dirty: bool, pb_len: usize) {
        let dir = snapshot_dir(sdk, name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ram.img"), b"x").unwrap();
        if dirty {
            std::fs::write(dir.join("ram.img.dirty"), b"0").unwrap();
        }
        std::fs::write(dir.join("snapshot.pb"), vec![0u8; pb_len]).unwrap();
    }

    #[test]
    fn 没有快照算可用() {
        let sdk = tmp_sdk();
        assert_eq!(snapshot_health(&sdk, "nope"), SnapshotHealth::Missing);
    }

    /// 脏标记 = 上次保存被打断，恢复出来会让 vCPU 跑飞，必须判成坏的
    #[test]
    fn 脏标记判为损坏() {
        let sdk = tmp_sdk();
        seed(&sdk, "dirty", true, 800);
        assert_eq!(snapshot_health(&sdk, "dirty"), SnapshotHealth::Corrupt);
    }

    /// 元数据被写坏（实测只剩 11 字节）同样算损坏
    #[test]
    fn 元数据过短判为损坏() {
        let sdk = tmp_sdk();
        seed(&sdk, "short", false, 11);
        assert_eq!(snapshot_health(&sdk, "short"), SnapshotHealth::Corrupt);
    }

    /// 缺 snapshot.pb 也算损坏，不能盲目去恢复
    #[test]
    fn 缺元数据判为损坏() {
        let sdk = tmp_sdk();
        let dir = snapshot_dir(&sdk, "nometa");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ram.img"), b"x").unwrap();
        assert_eq!(snapshot_health(&sdk, "nometa"), SnapshotHealth::Corrupt);
    }

    #[test]
    fn 正常快照判为可用且不误删() {
        let sdk = tmp_sdk();
        seed(&sdk, "good", false, 800);
        assert_eq!(snapshot_health(&sdk, "good"), SnapshotHealth::Ok);
        // 健康的快照不该被 drop 掉
        assert!(snapshot_dir(&sdk, "good").exists());
    }

    #[test]
    fn 丢快照只删快照目录() {
        let sdk = tmp_sdk();
        seed(&sdk, "drop", true, 800);
        let avd_dir = std::path::Path::new(&sdk.avd_home).join("drop.avd");
        std::fs::write(avd_dir.join("userdata-qemu.img"), b"data").unwrap();
        drop_snapshot(&sdk, "drop");
        assert!(!snapshot_dir(&sdk, "drop").exists());
        // userdata 必须留着：冷启动要靠它把装过的应用带回来
        assert!(avd_dir.join("userdata-qemu.img").exists());
    }

    #[test]
    fn 远程adb地址规范化与防注入校验() {
        assert_eq!(normalize_adb_addr("192.168.1.10:5555").unwrap(), "192.168.1.10:5555");
        assert_eq!(normalize_adb_addr("192.168.1.10").unwrap(), "192.168.1.10:5555");
        assert_eq!(normalize_adb_addr("adb connect 127.0.0.1:15555").unwrap(), "127.0.0.1:15555");
        assert_eq!(normalize_adb_addr("tcp://10.0.0.2:5555/").unwrap(), "10.0.0.2:5555");
        assert_eq!(normalize_adb_addr("[::1]:5555").unwrap(), "[::1]:5555");
        assert!(normalize_adb_addr("").is_err());
        assert!(normalize_adb_addr("192.168.1.10:0").is_err());
        assert!(normalize_adb_addr("192.168.1.10:99999").is_err());
        assert!(normalize_adb_addr("127.0.0.1:5555 && calc").is_err());
    }

    #[test]
    fn 远程实例名称校验与分辨率解析() {
        assert!(valid_remote_name("华为云手机-01"));
        assert!(valid_remote_name("redroid_01"));
        assert!(!valid_remote_name(""));
        assert!(!valid_remote_name("../evil"));
        assert!(!valid_remote_name("a:b"));

        let wm = "Physical size: 1080x2400\nOverride size: 720x1280\n";
        assert_eq!(parse_wm_size(wm), Some((720, 1280)));
        assert_eq!(parse_wm_size("Physical size: 1080x1920"), Some((1080, 1920)));
        assert_eq!(parse_wm_density("Physical density: 420\nOverride density: 320"), Some(320));
    }

    #[test]
    fn 识别强制冷启动配置() {
        let base = std::env::temp_dir().join(format!("qgenie-cold-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sdk = SdkPaths {
            image_root: PathBuf::new(),
            root: String::new(),
            adb: String::new(),
            emulator: String::new(),
            avd_home: base.to_string_lossy().to_string(),
        };

        let write_cfg = |name: &str, body: &str| {
            let dir = base.join(format!("{name}.avd"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("config.ini"), body).unwrap();
        };

        write_cfg(
            "aosp1",
            "tag.id=default\nimage.sysdir.1=system-images\\android-36\\default\\x86_64\\\nfastboot.forceColdBoot=no\n",
        );
        write_cfg(
            "aosp2",
            "tag.id=default\nimage.sysdir.1=system-images/android-36/default/x86_64/\nfastboot.forceColdBoot=yes\n",
        );
        write_cfg(
            "gapi",
            "tag.id=google_apis\nimage.sysdir.1=system-images\\android-36\\google_apis\\x86_64\\\n",
        );

        assert!(!force_cold_boot(&sdk, "aosp1"));
        assert!(force_cold_boot(&sdk, "aosp2"));
        assert!(!force_cold_boot(&sdk, "gapi"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn 真机分类与无线serial识别正确() {
        assert_eq!(classify_device_kind("emulator-5554", false), "emulator");
        assert_eq!(classify_device_kind("192.168.1.8:5555", true), "remote");
        assert_eq!(classify_device_kind("192.168.1.8:5555", false), "wifi");
        assert_eq!(
            classify_device_kind("adb-R5CW1234-_adb-tls-connect._tcp", false),
            "wifi"
        );
        assert_eq!(classify_device_kind("R5CW1234ABC", false), "usb");
        assert!(!is_wireless_serial("emulator-5554"));
        assert!(!is_wireless_serial("R5CW1234ABC"));
        assert!(is_wireless_serial("192.168.1.8:5555"));
    }

    #[test]
    fn 真机探测解析与同名防碰撞有效() {
        let raw = "Pixel 8\n__P__\nGoogle\n__P__\n15\n__P__\nPhysical size: 1080x2400\n__P__\nPhysical density: 420\n";
        let m = parse_physical_probe(raw, "mock-usb");
        let wifi = parse_physical_probe(&format!("{raw}__P__mock-usb"), "mock-wifi");
        assert_eq!(m.session_key, wifi.session_key);
        assert_ne!(m.session_key, parse_physical_probe(raw, "mock-other").session_key);
        assert_eq!(m.model, "Pixel 8");
        assert_eq!(m.manufacturer, "Google");
        assert_eq!(m.api, "15");
        assert_eq!((m.width, m.height, m.dpi), (1080, 2400, 420));

        let mut used = std::collections::HashSet::new();
        let n1 = physical_display_name("Pixel 8", "3A121FDH2001AB", &used);
        assert_eq!(n1, "Pixel 8");
        used.insert(n1);
        let n2 = physical_display_name("Pixel 8", "3A121FDH2009CD", &used);
        assert_eq!(n2, "Pixel 8 (09CD)");
        let n3 = physical_display_name("Mi/14:Pro", "ABC123", &used);
        assert_eq!(n3, "Mi-14-Pro");
    }

    #[test]
    fn 提取wlan局域网ip与配对码校验正确() {
        let route = "192.168.31.0/24 dev wlan0 proto kernel scope link src 192.168.31.88\n127.0.0.0/8 dev lo src 127.0.0.1\n";
        assert_eq!(parse_wlan_ipv4(route), Some("192.168.31.88".into()));
        let addr = "2: wlan0: <BROADCAST>\n    inet 10.0.0.42/24 brd 10.0.0.255 scope global wlan0\n";
        assert_eq!(parse_wlan_ipv4(addr), Some("10.0.0.42".into()));
        assert!(adb_pair("adb", "192.168.1.10:37123", "").is_err());
        assert!(adb_pair("adb", "192.168.1.10:37123", "12ab34").is_err());
        assert!(adb_pair("adb", "", "123456").is_err());
    }
}
