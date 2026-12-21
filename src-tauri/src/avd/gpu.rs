//! Linux 只读 sysfs GPU 提示（仅读 driver/vendor/device，排除明显虚拟帧缓冲，无依据返回空）。
#[cfg(any(target_os = "linux", test))]
use std::{fs, path::{Path, PathBuf}};

#[cfg(target_os = "linux")]
pub(super) fn linux_hint() -> String {
    hint_from_drm(Path::new("/sys/class/drm"))
}

#[cfg(any(target_os = "linux", test))]
fn hint_from_drm(drm: &Path) -> String {
    let mut cards: Vec<(u32, PathBuf)> = fs::read_dir(drm)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let d = name.to_str()?.strip_prefix("card")?;
            (!d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                .then(|| Some((d.parse().ok()?, e.path().join("device"))))?
        })
        .collect();
    cards.sort_by_key(|(idx, _)| *idx);
    let mut best: Option<(u8, String)> = None;
    for (_, dev) in cards {
        if let Some((prio, label)) = inspect_card(&dev) {
            if best.as_ref().is_none_or(|(cur, _)| prio > *cur) {
                best = Some((prio, label));
            }
        }
    }
    best.map(|(_, s)| s).unwrap_or_default()
}

#[cfg(any(target_os = "linux", test))]
fn inspect_card(dev: &Path) -> Option<(u8, String)> {
    let driver = fs::read_link(dev.join("driver"))
        .ok()
        .and_then(|p| p.file_name()?.to_str().map(str::to_owned))
        .or_else(|| {
            fs::read_to_string(dev.join("uevent")).ok()?.lines().find_map(|l| {
                l.strip_prefix("DRIVER=").map(|v| v.trim().to_owned())
            })
        })
        .filter(|s| !s.is_empty())?;
    if matches!(
        driver.to_ascii_lowercase().as_str(),
        "simpledrm" | "simple-framebuffer" | "efifb" | "vesafb" | "offb" | "vgem" | "vkms"
            | "evdi" | "udl" | "ast" | "mgag200" | "hibmc-drm" | "bochs-drm" | "bochs"
            | "cirrus" | "qxl" | "hyperv_drm" | "vfio-pci"
    ) {
        return None;
    }
    let (vendor, device) = (read_hex4(&dev.join("vendor"))?, read_hex4(&dev.join("device"))?);
    if matches!(vendor.as_str(), "1a03" | "102b" | "1234" | "1013" | "1b36" | "1414") {
        return None;
    }
    let (prio, tag) = match vendor.as_str() {
        "10de" => (3, "NVIDIA"),
        "1002" | "1022" => (3, "AMD"),
        "8086" => (2, "Intel"),
        "1af4" => (1, "VirtIO"),
        "15ad" => (1, "VMware"),
        _ => (2, "PCI"),
    };
    Some((prio, format!("{tag} {vendor}:{device} ({driver})")))
}

#[cfg(any(target_os = "linux", test))]
fn read_hex4(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let hex = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    (!hex.is_empty() && hex.len() <= 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("{:0>4}", hex.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysfs过滤虚拟帧缓冲且无依据返回空() {
        let dir = std::env::temp_dir().join(format!("qgenie-gpu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(hint_from_drm(&dir), "");
        for (card, drv, v) in [("card0", "simpledrm", ""), ("card1", "ast", "0x1a03")] {
            let dev = dir.join(card).join("device");
            fs::create_dir_all(&dev).unwrap();
            fs::write(dev.join("uevent"), format!("DRIVER={drv}\n")).unwrap();
            if !v.is_empty() {
                fs::write(dev.join("vendor"), v).unwrap();
                fs::write(dev.join("device"), "0x2000").unwrap();
            }
        }
        assert_eq!(hint_from_drm(&dir), "");
        fs::create_dir_all(dir.join("card0-HDMI-A-1")).unwrap();
        for (card, drv, v, d) in [("card2", "i915", "0x8086", "0x46a6"), ("card3", "nvidia", "0x10de", "0x2684")] {
            let dev = dir.join(card).join("device");
            fs::create_dir_all(&dev).unwrap();
            fs::write(dev.join("uevent"), format!("DRIVER={drv}\n")).unwrap();
            fs::write(dev.join("vendor"), v).unwrap();
            fs::write(dev.join("device"), d).unwrap();
        }
        assert_eq!(hint_from_drm(&dir), "NVIDIA 10de:2684 (nvidia)");
        let _ = fs::remove_dir_all(&dir);
    }
}
