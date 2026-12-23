//! Local, on-demand support bundle. Never serialize raw config, errors or chat.
use serde_json::{json, Value};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static BUSY: AtomicBool = AtomicBool::new(false);
struct Guard;
impl Drop for Guard {
    fn drop(&mut self) { BUSY.store(false, Ordering::Release); }
}

// Record only that a Rust panic occurred. The previous hook still handles it.
pub fn install_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::cast_log::event("rust_panic", json!({}));
        previous(info);
    }));
}

fn recent(path: &Path) -> Value {
    let mut counts = std::collections::BTreeMap::new();
    let mut last = Vec::new();
    let mut data = Vec::new();
    let mut read = || -> std::io::Result<()> {
        if !path.symlink_metadata()?.is_file() {return Ok(());}
        let mut file = std::fs::File::open(path)?;
        let offset = file.metadata()?.len().saturating_sub(512 * 1024);
        file.seek(SeekFrom::Start(offset))?;
        file.take(512 * 1024).read_to_end(&mut data)?;
        Ok(())
    };
    let available = read().is_ok();
    for line in data.split(|b| *b == b'\n').rev().take(1000) {
        if line.len()>8192 {continue;}
        let Ok(v) = serde_json::from_slice::<Value>(line) else {continue};
        let event = match v["event"].as_str() {
            Some("rust_panic") => "rust_panic",
            Some("handshake_error") => "handshake_error",
            Some("retry") => "stream_retry",
            Some("health_pause") => "device_pause",
            Some("health_resume") => "device_resume",
            Some("first_frame") => "first_frame",
            Some("device_health") => match v["sample"]["state"].as_str() {
                Some("unresponsive") => "unresponsive",
                Some("recovering") => "recovering",
                Some("busy") => "busy",
                _ => continue,
            },
            _ => continue,
        };
        *counts.entry(event).or_insert(0u32) += 1;
        if last.len()<16 {
            last.push(json!({"event":event,"hour_utc":v["at_ms"].as_u64().map(|ms|ms/3600000)}));
        }
    }
    json!({"available":available,"counts":counts,"newest_first":last})
}

pub fn export(sdk: Option<crate::avd::SdkPaths>, streams: Option<usize>, instances: Option<usize>) -> Result<String,String> {
    use base64::Engine;
    if BUSY.swap(true, Ordering::AcqRel) {return Err("Diagnostic export already running".into());}
    let _guard = Guard;
    let (_, items) = crate::plugin::scan();
    let mut official = Vec::new();
    let mut others = 0;
    let mut enabled = 0;
    for p in items {
        if p.official {
            official.push(json!({"id":p.id,"version":p.version,"enabled":p.enabled}));
        } else {
            others += 1;
            enabled += usize::from(p.enabled);
        }
    }
    let report = json!({
        "schema":1, "version":env!("CARGO_PKG_VERSION"), "os":std::env::consts::OS,
        "arch":std::env::consts::ARCH, "desktop":cfg!(feature="desktop"),
        "logical_cpus":std::thread::available_parallelism().ok().map(|n|n.get()),
        "memory_gib":crate::avd::total_mem_gb().round(),
        "sdk_detected":sdk.is_some(), "active_streams":streams, "tracked_emulator_processes":instances,
        "adb_present":sdk.as_ref().is_some_and(|s|Path::new(&s.adb).is_file()),
        "emulator_present":sdk.as_ref().is_some_and(|s|Path::new(&s.emulator).is_file()),
        "plugins":{"official":official,"other_count":others,"other_enabled":enabled},
        "events":recent(&crate::paths::logs().join("cast.jsonl")),
        "agent":crate::failure_stats::summary(&crate::store::sessions_root()),
    });
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("diagnostics.json",zip::write::SimpleFileOptions::default()).map_err(|e|e.to_string())?;
    zip.write_all(report.to_string().as_bytes()).map_err(|e|e.to_string())?;
    let bytes = zip.finish().map_err(|e|e.to_string())?.into_inner();
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    #[test]
    fn events_never_copy_unknown_names_or_detail() {
        let path=std::env::temp_dir().join(format!("qg-safe-events-{}",std::process::id()));
        std::fs::write(&path,b"{\"event\":\"retry\",\"reason\":\"secret\"}\n{\"event\":\"secret\"}\nmalformed").unwrap();
        let result=super::recent(&path);
        std::fs::remove_file(path).unwrap();
        assert_eq!(result["counts"]["stream_retry"],1);
        assert!(!result.to_string().contains("secret"));
    }
}
