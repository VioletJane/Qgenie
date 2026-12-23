//! Aggregate recent step outcomes only. No event text or identifiers leave this module.
use serde_json::{json, Value};
use std::{fs, io::{Read, Seek, SeekFrom}, path::Path};

pub(crate) fn summary(root: &Path) -> Value {
    const LIMIT: u64 = 128 * 1024;
    let mut counts = std::collections::BTreeMap::new();
    let mut sampled = 0;
    let mut entries = Vec::new();
    if let Ok(dirs) = fs::read_dir(root) {
        for dir in dirs.take(256).flatten() {
            if !dir.file_type().is_ok_and(|t| t.is_dir()) { continue; }
            let file = dir.path().join("current.jsonl");
            if let Ok(meta) = file.symlink_metadata() {
                if meta.is_file() { entries.push((meta.modified().ok(),file)); }
            }
        }
    }
    entries.sort_unstable_by(|a,b| b.0.cmp(&a.0));
    for (_,path) in entries.into_iter().take(16) {
        let Ok(mut f) = fs::File::open(path) else { continue };
        let Ok(meta) = f.metadata() else { continue };
        let mut data=Vec::new();
        if f.seek(SeekFrom::Start(meta.len().saturating_sub(LIMIT))).is_err()
            || f.take(LIMIT).read_to_end(&mut data).is_err() { continue; }
        sampled += 1;
        for line in data.split(|b| *b == b'\n') {
            if line.is_empty() { continue; }
            let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
            if v["t"] != "step" { continue; }
            let Some(kind @ ("act"|"perceive"|"verify")) = v["kind"].as_str() else { continue };
            let Some(state @ ("done"|"failed"|"nonzero"|"partial"|"unconfirmed"|"rejected"))
                = v["status"].as_str() else { continue };
            *counts.entry(format!("{kind}_{state}")).or_insert(0u32) += 1;
        }
    }
    json!({"sampled_sessions":sampled,"step_counts":counts})
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_known_categories_leave_the_session() {
        let root=std::env::temp_dir().join(format!("qg-counts-{}",std::process::id()));
        let dir=root.join("private-name");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("current.jsonl"),r#"{"t":"step","kind":"act","status":"failed","detail":{"key":"secret"}}
invalid
{"t":"step","kind":"secret","status":"failed"}
{"t":"step","kind":"verify","status":"secret"}
{"t":"turn_start","goal":"private"}"#).unwrap();
        assert_eq!(super::summary(&root),serde_json::json!({"sampled_sessions":1,"step_counts":{"act_failed":1}}));
        std::fs::remove_dir_all(root).unwrap();
    }
}
