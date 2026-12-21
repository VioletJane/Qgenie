//! Adaptive Gradle memory, worker, and daemon idle budget for APK builds.
#[cfg(any(target_os = "linux", test))]
use std::{fs, io::Read, path::Path};

pub(super) fn limits() -> Result<(u32, u32, u32), String> {
    #[cfg(target_os = "linux")]
    {
        linux_limits(Path::new("/proc/meminfo"), Path::new("/proc/self/cgroup"), Path::new("/sys/fs/cgroup"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((1536, 2, 120_000))
    }
}

#[cfg(any(target_os = "linux", test))]
fn read_text(path: &Path) -> Option<String> {
    let mut buf = String::new();
    (fs::File::open(path).ok()?.take(16_384).read_to_string(&mut buf).ok()? < 16_384).then_some(buf)
}

#[cfg(any(target_os = "linux", test))]
fn linux_limits(meminfo: &Path, self_cg: &Path, cg_root: &Path) -> Result<(u32, u32, u32), String> {
    let (mut total, mut avail): (Option<u64>, Option<u64>) = (None, None);
    if let Some(txt) = read_text(meminfo) {
        for line in txt.lines() {
            let mut it = line.split_ascii_whitespace();
            match (it.next(), it.next().and_then(|v| v.parse::<u64>().ok()), it.next()) {
                (Some("MemTotal:"), Some(kb), Some("kB") | None) => total = kb.checked_mul(1024),
                (Some("MemAvailable:"), Some(kb), Some("kB") | None) => avail = kb.checked_mul(1024),
                _ => {}
            }
        }
    }
    if let Some(rel) = read_text(self_cg).and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::").map(str::trim)).map(str::to_owned)) {
        if rel.starts_with('/') && !rel.split('/').any(|p| p == "..") {
            let leaf = rel.split('/').filter(|s| !s.is_empty()).fold(cg_root.to_path_buf(), |p, s| p.join(s));
            for dir in leaf.ancestors().take_while(|d| d.starts_with(cg_root)) {
                let Some(max) = read_text(&dir.join("memory.max")).and_then(|s| s.trim().parse::<u64>().ok()).filter(|&n| n > 0 && n < (1 << 60)) else { continue };
                total = Some(total.map_or(max, |t| t.min(max)));
                if let Some(cur) = read_text(&dir.join("memory.current")).and_then(|s| s.trim().parse::<u64>().ok()) {
                    let reclaim = read_text(&dir.join("memory.stat"))
                        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("inactive_file ")?.trim().parse::<u64>().ok()))
                        .unwrap_or(0);
                    let rem = max.saturating_sub(cur.saturating_sub(reclaim));
                    avail = Some(avail.map_or(rem, |a| a.min(rem)));
                }
            }
        }
    }
    decide(total, avail)
}

#[cfg(any(target_os = "linux", test))]
fn decide(total: Option<u64>, avail: Option<u64>) -> Result<(u32, u32, u32), String> {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    let avail = match (avail, total) { (Some(a), Some(t)) => Some(a.min(t)), (a, _) => a };
    if let Some(a) = avail.filter(|&a| a < 1152 * MIB) {
        return Err(format!("可用内存不足（约 {} MiB，至少需 1152 MiB），请先释放内存", a / MIB));
    }
    let (Some(t), Some(a)) = (total, avail) else { return Ok((896, 1, 20_000)); };
    if t <= 4 * GIB || a < 2560 * MIB {
        return Ok((if a < 1536 * MIB { 896 } else { 1024 }, 1, 20_000));
    }
    Ok((1536, 2, 120_000))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budget_tiers_cgroup_caps_and_fallbacks() {
        const M: u64 = 1 << 20;
        #[cfg(not(target_os = "linux"))]
        assert_eq!(limits(), Ok((1536, 2, 120_000)));
        assert!(decide(Some(8192 * M), Some(1151 * M)).is_err());
        assert_eq!(decide(Some(8192 * M), Some(1152 * M)), Ok((896, 1, 20_000)));
        assert_eq!(decide(Some(8192 * M), Some(2048 * M)), Ok((1024, 1, 20_000)));
        assert_eq!(decide(Some(4096 * M), Some(3200 * M)), Ok((1024, 1, 20_000)));
        assert_eq!(decide(Some(4097 * M), Some(2560 * M)), Ok((1536, 2, 120_000)));
        assert_eq!(decide(None, None), Ok((896, 1, 20_000)));

        struct Clean(std::path::PathBuf);
        impl Drop for Clean { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
        let tmp = Clean(std::env::temp_dir().join(format!("qgenie-budget-{}", std::process::id())));
        let slice = tmp.0.join("cg").join("system.slice");
        let leaf = slice.join("qgenie.service");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(tmp.0.join("meminfo"), "MemTotal: 16777216 kB\nMemAvailable: 12582912 kB\n").unwrap();
        fs::write(tmp.0.join("cgroup"), "0::/system.slice/qgenie.service\n").unwrap();
        fs::write(slice.join("memory.max"), (3072 * M).to_string()).unwrap();
        fs::write(slice.join("memory.current"), (2200 * M).to_string()).unwrap();
        fs::write(slice.join("memory.stat"), format!("inactive_file {}\n", 400 * M)).unwrap();
        fs::write(leaf.join("memory.max"), "max\n").unwrap();
        assert_eq!(linux_limits(&tmp.0.join("meminfo"), &tmp.0.join("cgroup"), &tmp.0.join("cg")), Ok((896, 1, 20_000)));
        fs::write(slice.join("memory.stat"), "inactive_file 0\n").unwrap();
        assert!(linux_limits(&tmp.0.join("meminfo"), &tmp.0.join("cgroup"), &tmp.0.join("cg")).is_err());
    }
}
