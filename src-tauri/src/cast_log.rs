//! 投屏与 Quick Boot 诊断。按事件写入，不记录设备画面或输入文本。
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const LIMIT: u64 = 2 * 1024 * 1024;

fn append(path: &Path, line: &str, limit: u64) -> std::io::Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if path.metadata().is_ok_and(|m| m.len() + line.len() as u64 + 1 > limit) {
        let backup = path.with_added_extension("1");
        std::fs::rename(path, backup)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

fn now() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
}

pub fn event(name: &str, mut fields: Value) {
    let dir = crate::paths::logs();
    let _ = std::fs::create_dir_all(&dir);
    fields["at_ms"] = json!(now());
    fields["event"] = json!(name);
    let _ = append(&dir.join("cast.jsonl"), &fields.to_string(), LIMIT);
}

pub fn frontend(msg: &str) {
    if let Some(body) = msg.strip_prefix("@cast ") {
        if body.len() <= 4096 {
            if let Ok(Value::Object(map)) = serde_json::from_str(body) {
                if let Some(name) = map.get("event").and_then(Value::as_str) {
                    event(name, Value::Object(map.clone()));
                }
            }
        }
        return;
    }
    let dir = crate::paths::logs();
    let _ = std::fs::create_dir_all(&dir);
    let _ = append(&dir.join("ui.log"), &format!("{} {msg}", now()), LIMIT);
}

pub struct Trace {
    pub avd: String,
    pub id: u64,
    pub start: Instant,
}

impl Trace {
    pub fn mark(&self, phase: &str, mut fields: Value) {
        fields["avd"] = json!(self.avd);
        fields["stream_id"] = json!(self.id);
        fields["elapsed_ms"] = json!(self.start.elapsed().as_millis());
        event(phase, fields);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rotation_keeps_last_generation() {
        let dir = std::env::temp_dir().join(format!("qgenie-cast-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.jsonl");
        for line in ["one","two","end"] {
            super::append(&path, line, 5).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "end");
        let backup = path.with_added_extension("1");
        assert_eq!(std::fs::read_to_string(&backup).unwrap().trim(), "two");
        std::fs::remove_file(backup).unwrap();
        std::fs::remove_file(path).unwrap();
        let _ = std::fs::remove_dir(dir);
    }
}
