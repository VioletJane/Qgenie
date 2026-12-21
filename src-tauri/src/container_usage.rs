//! Read-only Linux cgroup v2 usage sampler for admin-provisioned ReDroid slots.
#[cfg(any(target_os = "linux", test))]
use std::{fs, io::{self, Read}, path::Path};

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn sample(slot: u8) -> Option<(String, f64, u64, f64)> {
    #[cfg(target_os = "linux")]
    {
        sample_at(Path::new("/etc/qgenie"), Path::new("/sys/fs/cgroup"), slot, host_cores)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = slot;
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn host_cores() -> Option<f64> {
    std::thread::available_parallelism().ok().map(|n| n.get() as f64)
}

#[cfg(any(target_os = "linux", test))]
fn read_small(path: &Path) -> io::Result<String> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut buf = String::new();
    if fs::File::open(path)?.take(8193).read_to_string(&mut buf)? > 8192 {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(buf)
}

#[cfg(any(target_os = "linux", test))]
fn parse_u64(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

#[cfg(any(target_os = "linux", test))]
fn parse_id(raw: &str) -> Option<String> {
    let id = raw.trim_ascii();
    (id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| id.to_owned())
}

#[cfg(any(target_os = "linux", test))]
fn parse_cpu_secs(raw: &str) -> Option<f64> {
    for line in raw.lines() {
        let mut it = line.split_ascii_whitespace();
        if it.next() == Some("usage_usec") {
            let usec = parse_u64(it.next()?)?;
            return it.next().is_none().then_some(usec as f64 / 1_000_000.0);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_cpu_cores(raw: &str, fallback: fn() -> Option<f64>) -> Option<f64> {
    let mut it = raw.split_ascii_whitespace();
    let quota = it.next()?;
    let period = it.next();
    if it.next().is_some() {
        return None;
    }
    let cores = if quota == "max" {
        if let Some(p) = period {
            parse_u64(p).filter(|&v| v > 0)?;
        }
        fallback()?
    } else {
        let q = parse_u64(quota).filter(|&v| v > 0)?;
        let p = parse_u64(period?).filter(|&v| v > 0)?;
        q as f64 / p as f64
    };
    (cores.is_finite() && cores > 0.0).then_some(cores)
}

#[cfg(any(target_os = "linux", test))]
fn sample_dir(dir: &Path, fallback_cores: fn() -> Option<f64>) -> Option<(f64, u64, f64)> {
    let cpu_secs = parse_cpu_secs(&read_small(&dir.join("cpu.stat")).ok()?)?;
    let mem_bytes = parse_u64(read_small(&dir.join("memory.current")).ok()?.trim_ascii())?;
    let cores = match read_small(&dir.join("cpu.max")) {
        Ok(max) => parse_cpu_cores(&max, fallback_cores)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fallback_cores().filter(|&c| c.is_finite() && c > 0.0)?
        }
        Err(_) => return None,
    };
    Some((cpu_secs, mem_bytes, cores))
}

#[cfg(any(target_os = "linux", test))]
fn sample_at(
    etc_dir: &Path,
    cgroup_root: &Path,
    slot: u8,
    fallback_cores: fn() -> Option<f64>,
) -> Option<(String, f64, u64, f64)> {
    if !(1..=8).contains(&slot) {
        return None;
    }
    let id = parse_id(&read_small(&etc_dir.join(format!("redroid-{slot}.id"))).ok()?)?;
    [
        cgroup_root.join("system.slice").join(format!("docker-{id}.scope")),
        cgroup_root.join("docker").join(&id),
    ]
    .into_iter()
    .find_map(|dir| sample_dir(&dir, fallback_cores))
    .map(|(cpu_secs, mem_bytes, cores)| (id, cpu_secs, mem_bytes, cores))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "qgenie-cu-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const VALID_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn fixed_cores() -> Option<f64> {
        Some(8.0)
    }

    #[test]
    fn parsers_enforce_strict_formats() {
        assert_eq!(parse_id(&format!("{VALID_ID}\r\n")).as_deref(), Some(VALID_ID));
        let upper = VALID_ID.replacen('a', "A", 1);
        for bad in ["", "0123456789ab", &VALID_ID[..63], &format!("{VALID_ID}0"), &upper, &format!("{VALID_ID}\nx")] {
            assert_eq!(parse_id(bad), None);
        }

        assert_eq!(parse_cpu_secs("user_usec 10\nusage_usec 2500000\nsystem_usec 5\n"), Some(2.5));
        assert_eq!(parse_cpu_secs("usage_usec 0\n"), Some(0.0));
        for bad in ["", "user_usec 10\n", "usage_usec -1\n", "usage_usec +1\n", "usage_usec 1 2\n"] {
            assert_eq!(parse_cpu_secs(bad), None);
        }

        assert_eq!(parse_u64("1610612736"), Some(1610612736));
        for bad in ["", "max", "+1", "-1", "12 34"] {
            assert_eq!(parse_u64(bad), None);
        }

        assert_eq!(parse_cpu_cores("150000 100000\n", fixed_cores), Some(1.5));
        assert_eq!(parse_cpu_cores("max 100000\n", fixed_cores), Some(8.0));
        for bad in ["", "0 100000", "100000 0", "max 0", "150000", "100 100 1"] {
            assert_eq!(parse_cpu_cores(bad, fixed_cores), None);
        }
    }

    #[test]
    fn samples_systemd_and_docker_cgroup_v2_layouts() {
        assert_eq!(sample(0), None);
        assert_eq!(sample(9), None);

        let tmp = TempDir::new();
        let etc = tmp.0.join("etc");
        let cg = tmp.0.join("cgroup");
        fs::create_dir_all(&etc).unwrap();

        fs::write(etc.join("redroid-1.id"), format!("{VALID_ID}\n")).unwrap();
        assert_eq!(sample_at(&etc, &cg, 0, fixed_cores), None);
        assert_eq!(sample_at(&etc, &cg, 9, fixed_cores), None);
        assert_eq!(sample_at(&etc, &cg, 1, fixed_cores), None);

        let scope = cg.join("system.slice").join(format!("docker-{VALID_ID}.scope"));
        fs::create_dir_all(&scope).unwrap();
        fs::write(scope.join("cpu.stat"), "usage_usec 1250000\nuser_usec 1000000\n").unwrap();
        fs::write(scope.join("memory.current"), "536870912\n").unwrap();
        fs::write(scope.join("cpu.max"), "150000 100000\n").unwrap();
        assert_eq!(
            sample_at(&etc, &cg, 1, fixed_cores),
            Some((VALID_ID.to_owned(), 1.25, 536_870_912, 1.5))
        );

        let id8 = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        fs::write(etc.join("redroid-8.id"), id8).unwrap();
        let docker_dir = cg.join("docker").join(id8);
        fs::create_dir_all(&docker_dir).unwrap();
        fs::write(docker_dir.join("cpu.stat"), "usage_usec 500000\n").unwrap();
        fs::write(docker_dir.join("memory.current"), "1048576\n").unwrap();
        fs::write(docker_dir.join("cpu.max"), "max 100000\n").unwrap();
        let (got_id, cpu, mem, cores) = sample_at(&etc, &cg, 8, host_cores).unwrap();
        assert_eq!((got_id.as_str(), cpu, mem), (id8, 0.5, 1_048_576));
        assert!(cores >= 1.0);

        fs::remove_file(docker_dir.join("cpu.max")).unwrap();
        assert_eq!(
            sample_at(&etc, &cg, 8, fixed_cores),
            Some((id8.to_owned(), 0.5, 1_048_576, 8.0))
        );

        fs::write(docker_dir.join("cpu.max"), "0 100000\n").unwrap();
        assert_eq!(sample_at(&etc, &cg, 8, fixed_cores), None);
    }
}
