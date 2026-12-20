//! Drafts reference immutable, content-addressed files. Only metadata enters model context.
use crate::host::files::checked;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::{Read, Write}, path::Path, sync::Arc};

pub(crate) static DRAFT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const MIB: u64 = 1024 * 1024;
#[derive(Clone, Serialize, Deserialize)]
pub struct Asset {
    pub bytes: u64,
    pub sha256: String,
    #[serde(skip)]
    data: Arc<Vec<u8>>,
}
pub type Assets = BTreeMap<String, Asset>;

fn target(name: &str) -> Result<(), String> {
    let rel = name.strip_prefix("assets/").ok_or("目标应为 assets/ 下的相对文件名")?;
    if name.len() > 150 || rel.split('/').count() > 6 || rel.split('/').any(|part| {
        part.is_empty() || part.starts_with(['.', '_']) || part.ends_with('.')
            || !part.chars().all(|c| c.is_alphanumeric() || matches!(c, '-'|'_'|'.'))
            || matches!(part.to_ascii_lowercase().as_str(), "cvs"|"sccs"|"thumbs.db")
    }) {
        return Err("资源路径仅支持字母、数字、点、横线、下划线和 / 分层".into());
    }
    let suffix = rel.rsplit_once('.').map(|(_,v)|v.to_ascii_lowercase()).unwrap_or_default();
    if !matches!(suffix.as_str(),
        "csv"|"tsv"|"json"|"jsonl"|"xml"|"txt"|"md"|"db"|"sqlite"|"sqlite3"|"pdf"|
        "png"|"jpg"|"jpeg"|"webp"|"gif"|"svg"|"ttf"|"otf"|"wav"|"mp3"|"ogg"|"m4a"|"mp4"|"webm")
    { return Err("仅支持离线数据、文档、图片、字体和音视频资源".into()); }
    Ok(())
}

pub fn validate(items: &Assets) -> Result<(), String> {
    if items.len() > 64 { return Err("每个工程最多 64 个资源".into()); }
    let mut total = 0;
    let mut names = std::collections::HashMap::new();
    for (name, item) in items {
        target(name)?;
        if !(1..=32*MIB).contains(&item.bytes) || item.sha256.len()!=64
            || !item.sha256.bytes().all(|b|b.is_ascii_hexdigit()) {
            return Err(format!("资源元数据无效或单文件超过 32 MiB：{name}"));
        }
        total += item.bytes;
        let mut prefix = String::new();
        for part in name.split('/') {
            if !prefix.is_empty() { prefix.push('/'); }
            prefix.push_str(part);
            let value = (prefix.clone(), prefix == *name);
            if names.insert(prefix.to_lowercase(),value.clone()).is_some_and(|v|v!=value) {
                return Err("资源路径存在大小写或文件与目录冲突".into());
            }
        }
    }
    if total > 64*MIB { return Err("工程资源总量超过 64 MiB".into()); }
    Ok(())
}

fn hex(hash: [u8;32]) -> String {
    hash.iter().map(|b|format!("{b:02x}")).collect()
}

fn read(root: &Path, rel: &str) -> Result<Asset,String> {
    let path = checked(root,rel)?;
    let meta = fs::symlink_metadata(&path).map_err(|_|format!("未找到资源 {rel}"))?;
    if !meta.is_file() || !(1..=32*MIB).contains(&meta.len()) {
        return Err("资源必须是非空普通文件，单文件最多 32 MiB".into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    fs::File::open(path).and_then(|f|f.take(32*MIB+1).read_to_end(&mut bytes)).map_err(io)?;
    if bytes.len() as u64 != meta.len() { return Err("资源读取期间发生变化".into()); }
    Ok(Asset { bytes:meta.len(), sha256:hex(Sha256::digest(&bytes).into()), data:Arc::new(bytes) })
}

pub fn change(items: &mut Assets, args: &serde_json::Value, root: &Path) -> Result<String,String> {
    let name = args["target"].as_str().ok_or("需要资源目标路径")?;
    target(name)?;
    checked(root,name)?;
    let action = args.get("action").map_or(Some("add"),|v|v.as_str()).ok_or("资源操作无效")?;
    match action {
        "remove" => {
            items.remove(name).ok_or("未找到工程资源")?;
            return Ok(format!("已从工程移除 {name}"));
        }
        "replace" if !items.contains_key(name) => return Err("资源不存在，请用 add".into()),
        "add" if items.contains_key(name) => return Err("资源已存在，请确认后用 replace".into()),
        "add" | "replace" => {}
        _ => return Err("仅支持 add、replace、remove".into()),
    }
    let src = args["source"].as_str().ok_or("请指定工作区文件 source")?;
    if crate::providers::private_path(Path::new(src)) {return Err("请从普通工作区复制文件".into());}
    let asset = read(root,src)?;
    if [b"\x7fELF".as_slice(), b"dex\n", b"PK\x03\x04"].iter().any(|sig|asset.data.starts_with(sig))
        || (asset.data.starts_with(b"MZ") && asset.data.windows(4).any(|w|w == b"PE\0\0")) {
        return Err("请先解压数据包，不要导入可执行文件或安装包".into());
    }
    if args.get("sha256").is_some_and(|v|!v.as_str().is_some_and(|s|s.eq_ignore_ascii_case(&asset.sha256))) {
        return Err("资源 SHA-256 不匹配，未导入".into());
    }
    if items.get(name).is_some_and(|v|v.sha256==asset.sha256) { return Err("资源内容未变化".into()); }
    let mut next = items.clone();
    next.insert(name.into(),asset);
    validate(&next)?;
    *items = next;
    Ok(format!("已{} {name}",if action=="add" {"导入"} else {"替换"}))
}

fn io(e: std::io::Error) -> String { format!("工程资源读写失败：{e}") }

pub fn hydrate(root: &Path, id: &str, items: &mut Assets) -> Result<(),String> {
    validate(items)?;
    for (name,item) in items {
        let rel = if id.starts_with("draft-") {
            format!("apk-{id}.assets/{}",item.sha256)
        } else { format!("apk-{id}/src/main/{name}") };
        let got = read(root,&rel)?;
        if got.sha256!=item.sha256 || got.bytes!=item.bytes { return Err(format!("资源已变化，请核对 {name}")); }
        item.data = got.data;
    }
    Ok(())
}

pub fn save_draft(path: &Path, items: &Assets) -> Result<(),String> {
    if items.is_empty() { return Ok(()); }
    let dir = path.with_extension("assets");
    let root = path.parent().ok_or("草稿路径无效")?;
    checked(root,dir.file_name().unwrap().to_str().unwrap())?;
    fs::create_dir_all(&dir).map_err(io)?;
    for item in items.values() {
        let dest = checked(&dir,&item.sha256)?;
        if dest.is_file() {
            if dest.metadata().map_err(io)?.len() != item.bytes { return Err("草稿资源不完整".into()); }
            continue;
        }
        let mut f = fs::File::create_new(&dest).map_err(io)?;
        if let Err(e) = f.write_all(&item.data) {
            drop(f);
            let _ = fs::remove_file(dest);
            return Err(io(e));
        }
    }
    Ok(())
}

// Only remove known, obsolete digests generated by this draft, never a directory tree.
pub fn prune(path: &Path, old: &Assets, current: &Assets) {
    let dir = path.with_extension("assets");
    if old.is_empty() || checked(path.parent().unwrap(),dir.file_name().unwrap().to_str().unwrap()).is_err() { return; }
    for item in old.values() {
        if !current.values().any(|now|now.sha256==item.sha256) {
            let _ = fs::remove_file(dir.join(&item.sha256));
        }
    }
    let _ = fs::remove_dir(dir);
}

pub fn materialize(dir: &Path, items: &Assets) -> Result<(),String> {
    validate(items)?;
    for (name,item) in items {
        if item.bytes != item.data.len() as u64 { return Err("资源未完整载入".into()); }
        let target = checked(dir,name)?;
        fs::create_dir_all(target.parent().unwrap()).map_err(io)?;
        fs::File::create_new(target).and_then(|mut f|f.write_all(&item.data)).map_err(io)?;
    }
    Ok(())
}

pub fn verify(apk: &Path, items: &Assets) -> Result<(),String> {
    if items.is_empty() { return Ok(()); }
    let mut zip = zip::ZipArchive::new(fs::File::open(apk).map_err(io)?).map_err(|_|"APK 无法读取")?;
    for (name,item) in items {
        let file = zip.by_name(name).map_err(|_|format!("APK 缺少资源 {name}"))?;
        let mut hash = Sha256::new();
        let mut reader = file.take(item.bytes+1);
        let mut buffer = [0;16384];
        loop {
            let n = reader.read(&mut buffer).map_err(io)?;
            if n == 0 { break; }
            hash.update(&buffer[..n]);
        }
        if reader.limit() != 1 || hex(hash.finalize().into()) != item.sha256 {
            return Err(format!("APK 资源校验失败 {name}"));
        }
    }
    Ok(())
}

pub fn archive(out: fs::File, draft: &Path, items: &Assets) -> Result<(),String> {
    let mut zip = zip::ZipWriter::new(out);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file(draft.file_name().unwrap().to_string_lossy(),options).map_err(|e|e.to_string())?;
    zip.write_all(&fs::read(draft).map_err(io)?).map_err(io)?;
    let mut seen = std::collections::HashSet::new();
    for item in items.values() {
        if !seen.insert(&item.sha256) { continue; }
        let path = format!("{}.assets/{}",draft.file_stem().unwrap().to_string_lossy(),item.sha256);
        zip.start_file(path,options).map_err(|e|e.to_string())?;
        zip.write_all(&item.data).map_err(io)?;
    }
    zip.finish().map_err(|e|e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resource_boundaries_and_tampering() {
        let dir = std::env::temp_dir().join(crate::store::new_turn_id());
        fs::create_dir(&dir).unwrap();
        let mut items = Assets::new();
        let src = dir.join("sample.csv");
        fs::write(&src,"sample").unwrap();
        for name in ["../x.csv","assets/../x.csv","assets/NUL.csv","assets/.x.csv",
            "assets/x.apk","assets/code.kt","assets/C:/x.csv","assets/a\\b.csv","assets/dir//a.csv"] {
            assert!(change(&mut items,&json!({"source":"sample.csv","target":name}),&dir).is_err(),"{name}");
        }
        assert!(change(&mut items,&json!({"source":"../sample.csv","target":"assets/ok.csv"}),&dir).is_err());
        let name = "assets/sample.csv";
        change(&mut items,&json!({"source":"sample.csv","target":name}),&dir).unwrap();
        for conflict in ["assets/Sample.csv","assets/sample.csv/x.csv"] {
            assert!(change(&mut items,&json!({"source":"sample.csv","target":conflict}),&dir).is_err());
        }
        let target = dir.join("apk-aa/src/main");
        materialize(&target,&items).unwrap();
        fs::write(target.join(name),"broken").unwrap();
        assert!(hydrate(&dir,"aa",&mut items).is_err());
        assert_eq!(items.len(),1);
        items.get_mut(name).unwrap().bytes = 32*MIB+1;
        assert!(validate(&items).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
