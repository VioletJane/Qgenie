//! Desktop-only export. Never execute editable Gradle files without checking the build receipt.
use super::*;
use sha2::{Digest,Sha256};
use std::{collections::BTreeMap,io::Write};
type Tree=BTreeMap<String,Vec<u8>>;
fn tree(dir:&Path)->Result<Tree,String>{
    let mut files=Tree::new();
    let mut todo=vec!["settings.gradle".to_string(),"build.gradle".into(),"src".into()];
    let mut total=0;
    let mut count=0;
    while let Some(name)=todo.pop(){
        count+=1;
        let p=dir.join(&name);
        let m=fs::symlink_metadata(&p).map_err(io)?;
        if count>1024 || !p.canonicalize().map_err(io)?.starts_with(dir.canonicalize().map_err(io)?) || m.is_symlink(){return Err("工程目录异常".into());}
        if m.is_dir(){
            for entry in fs::read_dir(&p).map_err(io)? {
                let part=entry.map_err(io)?.file_name().into_string().map_err(|_|"文件名无效")?;
                todo.push(format!("{name}/{part}"));
            }
        }else{
            if !m.is_file()||m.len()>80<<20{return Err("文件异常".into())}
            total+=m.len();
            if total>80<<20{return Err("工程过大".into())}
            files.insert(name,fs::read(p).map_err(io)?);
        }
    }
    Ok(files)
}
fn digest(files:&Tree,meta:&[u8])->String{
    let mut h=Sha256::new();
    h.update(Sha256::digest(meta));
    for (k,v) in files {h.update(Sha256::digest(k.as_bytes()));h.update(Sha256::digest(v));}
    h.finalize().iter().map(|v|format!("{v:02x}")).collect()
}
fn stamp(pkg:&str,id:&str)->PathBuf{root().join("versions").join(format!("{pkg}-{id}.seal"))}
pub(super) fn seal(work:&Path,pkg:&str,id:&str,meta:&serde_json::Value)->Result<(),String>{
    fs::write(stamp(pkg,id),digest(&tree(work)?,meta.to_string().as_bytes())).map_err(io)
}
struct Scratch(PathBuf);
impl Drop for Scratch{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
fn publish(dest:&Path,bytes:&[u8])->Result<String,String>{
    let mut out=File::create_new(dest).map_err(|e|format!("请选择空目录或移走同名文件 · {e}"))?;
    if let Err(e)=out.write_all(bytes).and_then(|_|out.sync_all()){
        drop(out);let _=fs::remove_file(dest);return Err(io(e))
    }
    Ok(dest.display().to_string())
}
pub(crate) fn deliver(dir:&Path,pkg:&str,id:&str,dest:&Path,mode:&str,password:&str)->Result<String,String>{
    let grant=crate::providers::Grant::get(crate::plugin::WORKSHOP);
    if !cfg!(test)&&!crate::plugin::workshop_enabled(){return Err("请先启用应用工坊".into())}
    let _guard=lock()?;
    let dest=dest.canonicalize().map_err(io)?;
    if !dest.is_dir(){return Err("请选择导出目录".into())}
    let files=tree(dir)?;
    let raw=fs::read(dir.join("project.json")).map_err(io)?;
    if fs::read_to_string(stamp(pkg,id)).unwrap_or_default()!=digest(&files,&raw){
        return Err("此版本缺少工程校验记录或内容有变化，请重新构建后再交付".into());
    }
    let mut meta:serde_json::Value=serde_json::from_slice(&raw).map_err(|_|"版本记录异常")?;
    let name=format!("{}-{}",pkg,meta["versionCode"]);
    if mode=="source"{
        let mut zip=zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let mut files=files;
        files.insert("gradle.properties".into(),b"android.useAndroidX=true\n".to_vec());
        files.insert("README.md".into(),format!("JDK {} / Gradle {} / Android SDK {} / Build Tools {}\n\nSet ANDROID_HOME. Run gradle assembleDebug or gradle assembleRelease. Release output is unsigned. Keys are not included.\n", KIT.java,KIT.gradle,KIT.api,KIT.tools).into_bytes());
        for (key,data) in files{
            zip.start_file(key,zip::write::SimpleFileOptions::default()).map_err(|e|e.to_string())?;
            zip.write_all(&data).map_err(io)?;
        }
        let _active=grant.enter()?;
        return publish(&dest.join(format!("{name}-source.zip")),&zip.finish().map_err(|e|e.to_string())?.into_inner())
    }
    if !matches!(mode,"create"|"reuse")||password.len()<12||password.len()>128||!password.bytes().all(|b|b.is_ascii_graphic()){
        return Err("请使用 12–128 位可见英文字符、数字或符号作为密码".into())
    }
    if !cfg!(test) && dest.starts_with(crate::host::work_dir()?.canonicalize().map_err(io)?){
        return Err("请在 Agent 工作区以外选择私密签名目录".into())
    }
    app::ready()?;
    let key=dest.join(format!("{pkg}.p12"));
    let out=dest.join(format!("{name}-release.apk"));
    if out.try_exists().map_err(io)?{return Err("目标 APK 已存在，未覆盖".into())}
    let pin=root().join("versions").join(format!("{pkg}.cert"));
    let create=mode=="create";
    if create&&(pin.try_exists().map_err(io)?||key.try_exists().map_err(io)?){return Err("已有发布签名，请复用原密钥".into())}
    if !create&&!fs::symlink_metadata(&key).is_ok_and(|v|v.is_file()){return Err(format!("请选择含 {pkg}.p12 的目录"))}
    let path=root().join(format!("release-{}",crate::store::new_turn_id()));
    fs::create_dir(&path).map_err(io)?;
    let scratch=Scratch(path);
    let work=&scratch.0;
    fs::create_dir(work.join("tmp")).map_err(io)?;
    for (k,v) in files{let p=work.join(k);fs::create_dir_all(p.parent().unwrap()).map_err(io)?;fs::write(p,v).map_err(io)?;}
    let build=Build{work,log:work.join("release.log"),stop:&||if grant.valid(){Ok(())}else{Err("工坊已停用".into())}};
    let temp=work.join("sign.p12");
    if create{
        let mut cmd=java(work);
        cmd.args(["-m","java.base/sun.security.tools.keytool.Main","-genkeypair","-storetype","PKCS12","-alias","release","-keyalg","RSA","-keysize","3072","-validity","10950","-dname","CN=Android Release","-storepass:env","QG_PASS","-keystore"]).arg(&temp).env("QG_PASS",password).stdin(std::process::Stdio::null());
        if !build.execute(cmd,"生成密钥")?{return Err("生成密钥失败".into())}
    }else{fs::copy(&key,&temp).map_err(io)?;}
    // The private key must not be visible to Gradle project file scans.
    let secret=fs::read(&temp).map_err(io)?;
    fs::remove_file(&temp).map_err(io)?;
    if !build.assemble(true,"assembleRelease")?{
        let log=fs::read_to_string(&build.log).unwrap_or_default();
        if !log.contains("offline mode")||!build.assemble(false,"assembleRelease")?{return Err("Release 编译失败，请核对依赖缓存和 Release Lint 检查".into())}
    }
    fs::write(&temp,&secret).map_err(io)?;
    let apk=work.join("signed.apk");
    let jar=destination("build-tools").join("lib/apksigner.jar");
    let mut cmd=java(work);
    cmd.arg("-jar").arg(&jar).args(["sign","--ks"]).arg(&temp).args(["--ks-key-alias","release","--ks-pass","env:QG_PASS","--key-pass","env:QG_PASS","--out"]).arg(&apk).arg(work.join("build/outputs/apk/release/app-release-unsigned.apk")).env("QG_PASS",password).stdin(std::process::Stdio::null());
    if !build.execute(cmd,"签名")?{return Err("签名失败，请检查密钥和密码".into())}
    let mut verify=java(work);
    verify.arg("-jar").arg(jar).args(["verify","--print-certs"]).arg(&apk);
    if !build.execute(verify,"签名核验")?{return Err("验签失败".into())}
    let log=fs::read_to_string(&build.log).map_err(io)?;
    let cert=log.lines().find_map(|s|s.split_once("certificate SHA-256 digest: ").map(|v|v.1.trim())).filter(|v|v.len()==64&&v.bytes().all(|b|b.is_ascii_hexdigit())).ok_or("未能确认签名指纹")?;
    let old=meta["permissions"].clone();
    app::config::inspect(&apk,pkg,&mut meta)?;
    if !meta["permissions"].as_array().is_some_and(|list|list.iter().all(|p|old.as_array().is_some_and(|l|l.contains(p)))){return Err("发布版新增权限，已停止交付".into())}
    let _active=grant.enter()?;
    if pin.try_exists().map_err(io)?&&fs::read_to_string(&pin).map_err(io)?!=cert{return Err("签名与首次发布不一致".into())}
    if create{publish(&key,&secret)?;}
    if !pin.exists(){publish(&pin,cert.as_bytes())?;}
    let file=publish(&out,&fs::read(&apk).map_err(io)?)?;
    Ok(format!("{file} · 证书 SHA-256 {cert}"))
}
