//! Scoped instance samples. Never fall back to summing unrelated host processes.
use crate::{avd, host, ui};
use std::{collections::HashMap, process::Child, sync::Mutex, time::Instant};

#[derive(serde::Serialize, Default)]
pub(crate) struct Usage {
    source: &'static str,
    cpu_pct: Option<f64>,
    mem_gb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mem_total_gb: Option<f64>,
    disk_gb: Option<f64>,
    disk_total_gb: Option<f64>,
    fps: Option<u32>,
    #[serde(flatten)]
    memory: Option<serde_json::Value>,
}

pub(crate) struct Baseline {
    at: Instant,
    identity: String,
    // Cumulative busy time and capacity, in seconds or device ticks.
    busy: f64,
    total: f64,
}

pub(crate) struct Sample(Usage, Option<Baseline>);

impl Sample {
    pub(crate) fn finish(mut self, serial: String, prev: &mut HashMap<String, Baseline>, fps: Option<u32>) -> Usage {
        self.0.fps = fps;
        prev.retain(|_, p| p.at.elapsed().as_secs() < 10);
        if let Some(now) = self.1 {
            if let Some(old) = prev.get(&serial) {
                if now.at <= old.at { return self.0; }
                let dt = now.total - old.total;
                if old.identity == now.identity && dt > 0.0 && now.busy >= old.busy {
                    self.0.cpu_pct = Some(((now.busy - old.busy) / dt * 100.0).clamp(0.0, 100.0));
                }
            }
            prev.insert(serial, now);
        } else {
            prev.remove(&serial);
        }
        self.0
    }
}

// Report transitions only. Never keep screen content or a background polling thread.
pub(crate) fn annotate_health(serial: &str, result: &mut serde_json::Value, adb: &str, hub: &ui::UiHub) {
    #[cfg(all(target_os="linux",feature="server",not(feature="desktop")))]
    if let Some(slot) = crate::service::configured().unwrap_or_default().into_iter()
        .find(|slot| serial == format!("127.0.0.1:{}", 15554 + slot))
    {
        result["memory"] = crate::container_usage::sample(slot as u8).as_ref()
            .and_then(crate::container_usage::memory).unwrap_or_default();
    }
    type Last = (String, u64, String, u64);
    static LAST: std::sync::LazyLock<Mutex<HashMap<String, Last>>> = std::sync::LazyLock::new(Default::default);
    let next = (
        result["state"].as_str().unwrap_or_default().to_owned(),
        result["generation"].as_u64().unwrap_or_default(),
        result["memory"]["pressure"].as_str().unwrap_or_default().to_owned(),
        result["memory"]["oom_kills"].as_u64().unwrap_or_default(),
    );
    let old = {
        let mut map = LAST.lock().unwrap();
        if map.get(serial) == Some(&next) { return; }
        if map.len() >= 128 && !map.contains_key(serial) { map.clear(); }
        map.insert(serial.to_owned(), next.clone())
    };
    if old.is_some() || next.0 != "online" || matches!(next.2.as_str(),"warning"|"critical") {
        crate::cast_log::event("device_health", serde_json::json!({"serial":serial,"sample":result}));
    }
    if old.is_some_and(|prev| next.1 > prev.1) {
        crate::read_backoff::clear(serial);
        access_reset(adb, serial, hub);
    }
}

fn access_reset(adb: &str, serial: &str, hub: &ui::UiHub) {
    crate::access::forget(adb, serial);
    hub.latest.lock().unwrap().remove(serial);
    ui::close_forwards(Some(serial));
}

fn disk(line: &str) -> Option<(f64, f64)> {
    let mut cols = line.split_whitespace();
    let total = cols.nth(1)?.parse::<u64>().ok()?;
    let used = cols.next()?.parse::<u64>().ok()?;
    (total > 0 && used <= total).then_some((used as f64 / 1048576., total as f64 / 1048576.))
}

pub(crate) fn collect(sdk: &avd::SdkPaths, procs: &Mutex<HashMap<String, Child>>, serial: &str) -> Result<Sample, String> {
    let device = avd::list_devices(sdk)?.into_iter()
        .find(|d| d.serial == serial && d.state == "device").ok_or("设备已离线")?;
    let mut usage = Usage { source: "device", ..Usage::default() };
    let mut native = None;
    if device.kind == "emulator" {
        if let Some(child) = procs.lock().unwrap().get_mut(&device.avd) {
            if let Ok(None) = child.try_wait() {
                usage.source = "qemu";
                usage.mem_total_gb = Some(avd::total_mem_gb()).filter(|n| *n > 0.);
                native = qemu_usage(child.id()).map(|(cpu, mem)| (
                    child.id().to_string(), cpu, mem,
                    std::thread::available_parallelism().map_or(1., |n| n.get() as f64)
                ));
            }
        }
    }
    #[cfg(all(target_os="linux",feature="server",not(feature="desktop")))]
    if let Some(slot) = crate::service::configured()?.into_iter()
        .find(|slot| serial == format!("127.0.0.1:{}", 15554 + slot))
    {
        usage.source = "container";
        native = crate::container_usage::sample(slot as u8);
        usage.memory = native.as_ref().and_then(crate::container_usage::memory);
    }

    let at = Instant::now();
    // A container's /proc may reflect the whole host. Only read guest metrics for ordinary devices.
    let script = if usage.source == "device" {
        "df -k /data; head -n 1 /proc/stat; echo __PL_MEM__; head -n 6 /proc/meminfo"
    } else { "df -k /data" };
    let mut cmd = host::background(&sdk.adb);
    cmd.args(["-s", serial, "shell", script]);
    let bytes = ui::Budget::default().cap(2500).output(&mut cmd).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    if let Some((used,total)) = text.lines().nth(1).and_then(disk) {
        usage.disk_gb = Some(used);
        usage.disk_total_gb = Some(total);
    }
    let base = if let Some((identity, busy, bytes, cores)) = native {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        usage.mem_gb = Some(bytes as f64 / 1073741824.);
        let total = at.duration_since(*START.get_or_init(|| at)).as_secs_f64() * cores;
        Some(Baseline { at, identity: format!("{identity}:{cores}"), busy, total })
    } else if usage.source == "device" {
        let (m, ticks) = crate::parse_device_metrics_output(&text, None, 0);
        if m["mem_total_mb"].as_f64().unwrap_or_default() > 0. {
            usage.mem_total_gb = m["mem_total_mb"].as_f64().map(|n| n / 1024.);
            usage.mem_gb = m["mem_used_mb"].as_f64().map(|n| n / 1024.);
        }
        ticks.map(|(all, idle)| Baseline { at, identity: device.avd, busy: all.saturating_sub(idle) as f64, total: all as f64 })
    } else { None };
    Ok(Sample(usage, base))
}

#[cfg(target_os = "linux")]
fn qemu_usage(parent: u32) -> Option<(f64, u64)> {
    let children = std::fs::read_to_string(format!("/proc/{parent}/task/{parent}/children")).ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if hz <= 0 || page <= 0 { return None; }
    children.split_whitespace().find_map(|pid| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (name, rest) = stat.rsplit_once(')')?;
        let cols: Vec<_> = rest.split_whitespace().collect();
        if !name.contains("(qemu-system") || cols.get(1)?.parse::<u32>().ok()? != parent { return None; }
        let ticks = cols.get(11)?.parse::<f64>().ok()? + cols.get(12)?.parse::<f64>().ok()?;
        Some((ticks / hz as f64, cols.get(21)?.parse::<u64>().ok()? * page as u64))
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn qemu_usage(_: u32) -> Option<(f64, u64)> { None }

#[test]
fn instance_change_resets_cpu_and_unknown_is_not_zero() {
    assert_eq!(disk("/dev/data 2097152 1048576 1048576 50% /data"), Some((1., 2.)));
    assert_eq!(disk("permission denied"), None);
    let mut prev = HashMap::new();
    let mut cpu = |id: &str, busy, total| Sample(Usage::default(), Some(Baseline {
        at: Instant::now(), identity: id.into(), busy, total,
    })).finish("one".into(), &mut prev, None).cpu_pct;
    assert_eq!(cpu("a", 1., 10.), None);
    assert_eq!(cpu("a", 2., 14.), Some(25.));
    assert_eq!(cpu("b", 3., 16.), None);
    assert_eq!(cpu("b", 3., 18.), Some(0.));
}

#[cfg(windows)]
fn qemu_usage(parent: u32) -> Option<(f64, u64)> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    let mut cpu_total = 0.0f64;
    let mut mem_total = 0u64;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut pe) != 0;
        while ok {
            let name = String::from_utf16_lossy(
                &pe.szExeFile[..pe.szExeFile.iter().position(|c| *c == 0).unwrap_or(pe.szExeFile.len())],
            );
            if name.starts_with("qemu-system") && pe.th32ParentProcessID == parent {
                let h = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
                    0,
                    pe.th32ProcessID,
                );
                if !h.is_null() {
                    let mut c = std::mem::zeroed();
                    let mut e = std::mem::zeroed();
                    let mut k = std::mem::zeroed();
                    let mut u = std::mem::zeroed();
                    if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0 {
                        let to_f = |ft: windows_sys::Win32::Foundation::FILETIME| -> f64 {
                            (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64) as f64
                                / 1e7
                        };

                        // 记住内存：用 GetProcessMemoryInfo 更准，这里用 WorkingSet 的近似
                        let mut pmc: windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS =
                            std::mem::zeroed();
                        pmc.cb = size_of::<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS>() as u32;
                        if windows_sys::Win32::System::ProcessStatus::GetProcessMemoryInfo(
                            h,
                            &mut pmc,
                            pmc.cb,
                        ) != 0
                        {
                            cpu_total += to_f(k) + to_f(u);
                            mem_total += pmc.WorkingSetSize as u64;
                        }
                    }
                    CloseHandle(h);
                }
            }
            ok = Process32NextW(snap, &mut pe) != 0;
        }
        CloseHandle(snap);
    }
    (mem_total > 0).then_some((cpu_total, mem_total))
}
