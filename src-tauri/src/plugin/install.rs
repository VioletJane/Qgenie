//! 同一安装入口处理本地开发目录和带签名的发行目录。先预览，确认时重新校验。
use super::*;
use std::{fs, sync::Mutex};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use serde_json::{Value, json};

static WRITE: Mutex<()> = Mutex::new(());
pub(crate) fn lock() -> Result<std::sync::MutexGuard<'static, ()>,String> {
    WRITE.try_lock().map_err(|_|"正在变更插件，请稍后再试".into())
}

pub(crate) fn wait_lock() -> std::sync::MutexGuard<'static, ()> {
    WRITE.lock().unwrap_or_else(|e|e.into_inner())
}

fn version(s: &str) -> Result<[u32;3],String> {
    if !version_ok(s) { return Err(format!("不支持的版本号 {s}")); }
    let mut v = [0;3];
    for (n,t) in v.iter_mut().zip(s.split('.')) { *n = t.parse().map_err(|_|"版本号无效")?; }
    Ok(v)
}

pub(super) fn compatible(m: &Manifest) -> Result<(),String> {
    supports(m.api,m.min_host.as_deref(),&m.platforms)
}

pub(super) fn supports(api:Option<u32>,min_host:Option<&str>,platforms:&[String])->Result<(),String>{
    if api.is_some_and(|api|api != 2) { return Err("当前宿主只支持插件 API 2".into()); }
    if let Some(min) = min_host {
        if version(min)? > version(env!("CARGO_PKG_VERSION").split('-').next().unwrap())? { return Err(format!("需要 Qgenie {min} 或更高版本")); }
    }
    if !platforms.is_empty() && !platforms.iter().any(|p|p==std::env::consts::OS) {
        return Err(format!("仅支持 {}",platforms.join("、")));
    }
    Ok(())
}

#[derive(Serialize,Deserialize)]
pub(super) struct Receipt {
    origin: String,
    version: String,
    digest: String,
    pub(super) review: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof { repository: u64, key: String, signature: String }

const SIG: &str = "qgenie.sig";
fn hex(bytes:&[u8]) -> String { bytes.iter().map(|b|format!("{b:02x}")).collect() }
fn sha(bytes: &[u8]) -> String { hex(&Sha256::digest(bytes)) }
fn digest(files: &BTreeMap<String,Vec<u8>>) -> String {
    let mut h = Sha256::new();
    for (name, bytes) in files {
        if name == SIG { continue; }
        h.update(name.as_bytes());
        h.update([0]);
        h.update(Sha256::digest(bytes));
    }
    hex(&h.finalize())
}

fn signer(files: &BTreeMap<String,Vec<u8>>, hash: &str) -> Result<Option<(String,bool)>,String> {
    let Some(raw) = files.get(SIG) else { return Ok(None) };
    let p: Proof = serde_json::from_slice(raw).map_err(|_|"插件签名格式错误")?;
    if p.repository == 0 { return Err("仓库编号无效".into()); }
    let key = STANDARD.decode(&p.key).map_err(|_|"发布者公钥格式错误")?;
    let sig = STANDARD.decode(p.signature).map_err(|_|"签名编码错误")?;
    let msg = format!("qgenie-plugin-v1\n{}\n{hash}",p.repository);
    UnparsedPublicKey::new(&ED25519,&key).verify(msg.as_bytes(),&sig).map_err(|_|"插件签名验证失败")?;
    let official = option_env!("QGENIE_OFFICIAL_ED25519")==Some(p.key.as_str());
    Ok(Some((format!("github:{}:{}",p.repository,sha(&key)),official)))
}

pub(super) fn metadata(p: &Path) -> Result<fs::Metadata,String> {
    let md = fs::symlink_metadata(p).map_err(|e|e.to_string())?;
    #[cfg(windows)]
    if std::os::windows::fs::MetadataExt::file_attributes(&md) & 0x400 != 0 {
        return Err("插件目录不允许重解析点".into());
    }
    if !md.is_file() && !md.is_dir() { return Err("插件目录不允许链接或特殊文件".into()); }
    Ok(md)
}

// 读取的是实际将被安装的内容，签名和落盘共用同一份字节。
pub(super) fn read(root: &Path, importing: bool) -> Result<BTreeMap<String,Vec<u8>>,String> {
    use std::io::Read;
    if !metadata(root)?.is_dir() { return Err("请选择插件目录".into()); }
    let mut files = BTreeMap::new();
    let mut dirs = vec![String::new()];
    let mut left = COPY_MAX_BYTES;
    let mut entries = 0;
    while let Some(prefix) = dirs.pop() {
        for entry in fs::read_dir(root.join(&prefix)).map_err(|e|e.to_string())? {
            let entry = entry.map_err(|e|e.to_string())?;
            let name = entry.file_name().into_string().map_err(|_|"文件名必须是 UTF-8")?;
            if importing && matches!(name.as_str(),".git"|"node_modules"|"target") { continue; }
            let path = format!("{prefix}{name}");
            entries += 1;
            if entries > COPY_MAX_FILES || path.len()>512 || name.contains(['\\',':']) || name.ends_with(['.',' ']) {
                return Err(format!("文件名不安全或文件超过 {COPY_MAX_FILES} 项"));
            }
            let md = metadata(&entry.path())?;
            if md.is_dir() { dirs.push(format!("{path}/")); continue; }
            let mut data = Vec::new();
            fs::File::open(entry.path()).and_then(|f|f.take(left+1).read_to_end(&mut data)).map_err(|e|e.to_string())?;
            left = left.checked_sub(data.len() as u64).ok_or("插件超过 32 MB")?;
            files.insert(path,data);
        }
    }
    Ok(files)
}

// 首次扫描、显式刷新或替换时比对随包字节，不在 Agent 每轮扫描重复读立绘。
static VERIFIED: Mutex<BTreeMap<String,Result<bool,String>>> = Mutex::new(BTreeMap::new());
pub(super) fn forget(id:&str) { VERIFIED.lock().unwrap().remove(id); }
pub(super) fn reset_cache() { VERIFIED.lock().unwrap().clear(); }

pub(super) fn verify(path:&Path,id:&str,receipt:Option<&Receipt>) -> Result<bool,String> {
    let signed = receipt.filter(|p|p.origin.starts_with("github:"));
    if signed.is_none() && !is_official_id(id) { return Ok(false); }
    VERIFIED.lock().unwrap().entry(id.into()).or_insert_with(|| {
        if let Some(p) = signed {
            let files = read(path,false)?;
            let hash = digest(&files);
            let (origin, official) = signer(&files,&hash)?.ok_or("签名缺失")?;
            if p.digest!=hash || origin!=p.origin { return Err("插件内容或来源与安装记录不符".into()); }
            return Ok(official);
        }
        Ok(read(path,false).is_ok_and(|files|bundled(&files,id)))
    }).clone()
}

fn check_origin(id:&str, files:&BTreeMap<String,Vec<u8>>, hash:&str, src:&Path) -> Result<String,String> {
    let proof = signer(files,hash)?;
    if (is_official_id(id) || id.starts_with("com.qgenie.")) && !matches!(proof,Some((_,true))) {
        return Err("官方命名空间需要官方签名".into());
    }
    Ok(proof.map(|p|p.0).unwrap_or_else(||src.to_string_lossy().into_owned()))
}

fn plan(s: &mut State, root:&Path, src:&Path, files:&BTreeMap<String,Vec<u8>>) -> Result<Value,String> {
    let raw = files.get(MANIFEST).ok_or("缺少 manifest.json")?;
    let m = Manifest::parse(std::str::from_utf8(raw).map_err(|_|"清单必须是 UTF-8")?)?;
    let id = &m.id;
    let errors = validate(&m,id,None);
    if !errors.is_empty() { return Err(errors.join("；")); }
    let hash = digest(files);
    let origin = check_origin(id,files,&hash,src)?;
    let dst = root.join(id);
    let previous = s.receipts.get(id);
    let mut review = previous.is_some_and(|p|p.review);
    if let Some(p) = previous {
        if p.origin!=origin { return Err("仓库、发布者或本地来源与原安装不符".into()); }
        if version(&m.version)? < version(&p.version)? || (version(&m.version)?==version(&p.version)? && hash!=p.digest) {
            return Err("不能降级或替换同版本内容".into());
        }
    }
    let declared = declared_caps(&m);
    let mut added = declared.clone();
    let mut old = None;
    let enabled = s.enabled.contains(id);
    if dst.try_exists().map_err(|e|e.to_string())? {
        let current = read(&dst,false)?;
        if let Some(p) = previous {
            let d = digest(&current);
            if d!=p.digest || (p.origin.starts_with("github:") && check_origin(id,&current,&d,src)?!=origin) {
                return Err("检测到本地改动，已保护当前插件".into());
            }
        } else if !(origin.starts_with("github:") && bundled(&current,id)) {
            return Err("未托管的本地插件不会被覆盖".into());
        }
        let before = Manifest::parse(std::str::from_utf8(current.get(MANIFEST).ok_or("旧清单缺失")?).map_err(|_|"旧清单损坏")?)?;
        if version(&m.version)? <= version(&before.version)? { return Err("只允许更新到更高版本".into()); }
        added = approval_need(&declared,&declared_caps(&before));
        review |= !added.is_empty();
        old = Some(before.version);
    } else {
        s.approved.remove(id);
        s.scopes.remove(id);
        s.config.remove(id);
    }
    review &= !declared.is_empty();
    if review || old.is_none() { s.enabled.retain(|x|x!=id); }
    if let Some(caps) = s.approved.get_mut(id) { caps.retain(|c|declared.contains(c) && !added.contains(c)); }
    if let Some(scopes) = s.scopes.get_mut(id) { scopes.retain(|c,_|declared.contains(c) && !added.contains(c)); }
    let preview = json!({"id":id,"version":m.version,"old":old,"origin":origin,"added":added,"review":review,
        "enabled":enabled,"digest":hash});
    s.sources.insert(id.clone(),origin.clone());
    s.receipts.insert(id.clone(),Receipt{origin,version:m.version,digest:hash,review});
    Ok(preview)
}

fn bundled(files:&BTreeMap<String,Vec<u8>>, id:&str) -> bool {
    OFFICIAL_PLUGINS.iter().any(|&(oid,name,kind,_)| oid==id && template(id,name,kind).is_ok_and(|t| &t==files))
}

pub(super) fn write(dir:&Path, files:&BTreeMap<String,Vec<u8>>) -> Result<(),String> {
    use std::io::Write;
    for (name,bytes) in files {
        let file = dir.join(name);
        fs::create_dir_all(file.parent().unwrap())
            .and_then(|_|fs::File::create_new(file))
            .and_then(|mut f|f.write_all(bytes))
            .map_err(|e|format!("写入 {name} 失败：{e}"))?;
    }
    Ok(())
}

// 旧目录始终留到状态落盘和运行时启动成功。恢复失败时保留现场，禁止再覆盖。
fn swap(root:&Path, id:&str, stage:&Path, commit:impl FnOnce()->Result<(),String>) -> Result<(),String> {
    let dst = root.join(id);
    let backup = root.join(format!(".previous-{id}"));
    if backup.exists() { return Err(format!("上次备份待恢复：{}",backup.display())); }
    let old = dst.exists();
    if old { fs::rename(&dst,&backup).map_err(|e|format!("备份插件失败：{e}"))?; }
    let result = fs::rename(stage,&dst).map_err(|e|e.to_string()).and_then(|_|commit());
    if let Err(e) = result {
        let restore = || -> std::io::Result<()> {
            if !stage.exists() { fs::rename(&dst,stage)?; }
            if old { fs::rename(&backup,&dst)?; }
            Ok(())
        };
        restore().map_err(|err|format!("{e}；恢复失败 {err}，请检查 {}",backup.display()))?;
        return Err(format!("{e}，已撤回本次安装"));
    }
    if old { let _ = fs::remove_dir_all(backup); }
    Ok(())
}

pub(crate) fn apply(src:String, confirm:Option<String>, busy:bool) -> Result<Value,String> {
    metadata(Path::new(&src))?;
    let src = Path::new(&src).canonicalize().map_err(|e|e.to_string())?;
    install(&read(&src,true)?,&src,None,confirm,busy)
}

pub(super) fn install(files:&BTreeMap<String,Vec<u8>>,src:&Path,repository:Option<u64>,confirm:Option<String>,busy:bool) -> Result<Value,String> {
    let _guard = lock()?;
    let root = dir()?;
    let mut next = state()?;
    let preview = plan(&mut next,&root,src,files)?;
    if let Some(repo) = repository {
        if !preview["origin"].as_str().unwrap_or_default().starts_with(&format!("github:{repo}:")) {
            return Err("发布包缺少签名或仓库编号不符".into());
        }
    }
    let id = preview["id"].as_str().unwrap();
    let token = sha(preview.to_string().as_bytes());
    let Some(confirm) = confirm else { return Ok(json!({"preview":preview,"token":token})); };
    if confirm!=token { return Err("插件或来源已变化，请重新确认".into()); }
    let update = !preview["old"].is_null();
    if update && (busy || crate::plugin_agent::ARBITER.activity_view(None)["active"].as_array()
        .is_some_and(|items|items.iter().any(|v|v["plugin_id"]==id))) {
        return Err("Agent 正在操作，请在任务结束后更新".into());
    }
    let stage = root.join(format!(".install-{id}"));
    fs::create_dir(&stage).map_err(|e|format!("无法创建暂存目录：{e}"))?;
    let result = (|| {
        write(&stage,files)?;
        let m = Manifest::parse(std::str::from_utf8(&files[MANIFEST]).map_err(|_|"清单编码错误")?)?;
        let errors = validate(&m,id,Some(&stage));
        if !errors.is_empty() { return Err(errors.join("；")); }
        if read(&stage,false)? != *files { return Err("暂存文件与预览不符".into()); }
        let old = state()?;
        if update {
            crate::runtime::stop(id);
            crate::providers::revoke(id);
            crate::plugin_agent::ARBITER.clear_debug(Some(id));
        }
        let result = swap(&root,id,&stage,|| {
            save(&next)?;
            forget(id);
            if next.enabled.iter().any(|x|x==id) {
                if let Err(error) = crate::launch_plugin(id,true) {
                    crate::runtime::stop(id);
                    save(&old).map_err(|e|format!("{error}；恢复配置失败：{e}"))?;
                    return Err(error);
                }
            }
            Ok(())
        });
        if result.is_err() {
            forget(id);
            invalidate_tools();
            if update && old.enabled.iter().any(|x|x==id) { crate::start_runtime_for(id); }
        }
        result?;
        Ok(json!({"id":id}))
    })();
    if stage.exists() { let _ = fs::remove_dir_all(stage); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatible_versions_and_platforms() {
        assert_eq!(version("1.2").unwrap(),version("1.2.0").unwrap());
        assert!(version("1.10").unwrap()>version("1.9").unwrap());
        for bad in ["1.0.0.1","4294967296","1..2"] { assert!(version(bad).is_err()); }
        let mut m=Manifest::parse(r#"{"id":"ex.test","name":"Example","version":"1"}"#).unwrap();
        assert!(compatible(&m).is_ok());
        m.api=Some(3);
        assert!(compatible(&m).is_err());
        m.api=Some(2);
        m.platforms=vec!["unsupported".into()];
        assert!(compatible(&m).is_err());
        m.platforms=vec![std::env::consts::OS.into()];
        m.min_host=Some("999.1".into());
        assert!(compatible(&m).is_err());
        m.min_host=Some(env!("CARGO_PKG_VERSION").split('-').next().unwrap().into());
        assert!(compatible(&m).is_ok());
    }

    #[test]
    fn local_receipt_protects_code_and_source() {
        let root=std::env::temp_dir().join(format!("qgenie-local-{}",std::process::id()));
        fs::create_dir(&root).unwrap();
        let id="org.example.local";
        let mut s=State::default();
        let mut files=template(id,"Demo","tasks").unwrap();
        let src=root.join("dev");
        plan(&mut s,&root,&src,&files).unwrap();
        write(&root.join(id),&files).unwrap();
        let mut m: Value=serde_json::from_slice(&files[MANIFEST]).unwrap();
        m["version"]=json!("2.0");
        files.insert(MANIFEST.into(),serde_json::to_vec(&m).unwrap());
        assert!(plan(&mut s,&root,&root.join("other"),&files).is_err());
        assert!(plan(&mut s,&root,&src,&files).unwrap()["old"].is_string());
        let mut local=read(&root.join(id),false).unwrap();
        assert!(check_origin(WORKSHOP,&local,&digest(&local),&src).is_err());
        local.insert(SIG.into(),b"broken".to_vec());
        assert!(signer(&local,&digest(&local)).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
