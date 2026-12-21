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
fn pkg_ok(pkg:&str)->bool{
    (3..=128).contains(&pkg.len())&&pkg.split('.').count()>=2&&pkg.split('.').all(|s|
        !s.is_empty()&&s.as_bytes()[0].is_ascii_alphabetic()&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'))
}
fn no_link(p:&Path)->Result<Option<fs::Metadata>,String>{
    match fs::symlink_metadata(p){
        Ok(m) if m.is_symlink()=>Err("路径不得使用符号链接".into()),
        #[cfg(windows)]
        Ok(m) if std::os::windows::fs::MetadataExt::file_attributes(&m)&0x400!=0=>Err("路径不得使用符号链接".into()),
        Ok(m)=>Ok(Some(m)),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(io(e)),
    }
}
fn mkdir_0700(p:&Path)->std::io::Result<()>{
    #[cfg(unix)]
    return std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(),0o700).create(p);
    #[cfg(not(unix))]
    fs::create_dir(p)
}
fn mode_is(m:&fs::Metadata,expected:u32)->bool{
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&m.permissions())&0o777==expected;
    #[cfg(not(unix))]
    {let _=(m,expected);true}
}
fn web_dest(dest:&Path)->Result<PathBuf,String>{
    let name=dest.file_name().and_then(|s|s.to_str()).filter(|s|s.starts_with("qgenie-job-")).ok_or("无效临时导出目录")?;
    let m=no_link(dest)?.filter(|m|m.is_dir()).ok_or("无效临时导出目录")?;
    if !mode_is(&m,0o700){return Err("临时导出目录权限异常".into())}
    let (canon,tmp)=(dest.canonicalize().map_err(io)?,std::env::temp_dir().canonicalize().map_err(io)?);
    if !dest.is_absolute()||canon.parent()!=Some(tmp.as_path())||canon.file_name().and_then(|s|s.to_str())!=Some(name){
        return Err("无效临时导出目录".into());
    }
    Ok(canon)
}
fn prepare_keys(dir:&Path)->Result<(),String>{
    let created=no_link(dir)?.is_none();
    if created{mkdir_0700(dir).map_err(io)?;}
    if !no_link(dir)?.is_some_and(|m|m.is_dir()){return Err("密钥目录异常".into())}
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt,PermissionsExt};
        let d=File::options().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_DIRECTORY).open(dir).map_err(io)?;
        if created{d.set_permissions(fs::Permissions::from_mode(0o700)).map_err(io)?;}
        else if !mode_is(&d.metadata().map_err(io)?,0o700){return Err("密钥目录权限异常".into())}
    }
    Ok(())
}
fn write_new(dest:&Path,bytes:&[u8],mode:u32,dup:&str)->Result<(),String>{
    if no_link(dest)?.is_some(){return Err(dup.into())}
    let mut opts=File::options();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(std::os::unix::fs::OpenOptionsExt::mode(&mut opts,mode),libc::O_NOFOLLOW);
    let mut out=opts.open(dest).map_err(|e|format!("{dup} · {e}"))?;
    let res=(||{
        #[cfg(unix)]
        if mode==0o600{out.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;}
        #[cfg(not(unix))]
        let _=mode;
        out.write_all(bytes).and_then(|_|out.sync_all())
    })();
    if let Err(e)=res{drop(out);let _=fs::remove_file(dest);return Err(io(e))}
    Ok(())
}
fn read_secret(path:&Path)->Result<Vec<u8>,String>{
    if !no_link(path)?.is_some_and(|m|m.is_file()){return Err("未找到发布签名密钥，请先创建".into())}
    let mut opts=File::options();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts,libc::O_NOFOLLOW);
    let mut f=opts.open(path).map_err(io)?;
    let m=f.metadata().map_err(io)?;
    if !m.is_file()||m.is_symlink()||!mode_is(&m,0o600){return Err("密钥文件或权限异常".into())}
    let mut buf=Vec::new();
    std::io::Read::read_to_end(&mut f,&mut buf).map_err(io).map(|_|buf)
}
fn export(dir:&Path,pkg:&str,id:&str,dest:&Path,mode:&str,password:&str,web:bool)->Result<(PathBuf,Option<String>),String>{
    let grant=crate::providers::Grant::get(crate::plugin::WORKSHOP);
    if !cfg!(test)&&!crate::plugin::workshop_enabled(){return Err("请先启用应用工坊".into())}
    let _guard=lock()?;
    let dest=if web{
        if !pkg_ok(pkg)||id.is_empty()||!id.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'||b==b'-'){return Err("构建标识无效".into())}
        web_dest(dest)?
    }else{
        let d=dest.canonicalize().map_err(io)?;
        if !d.is_dir(){return Err("请选择导出目录".into())}
        d
    };
    let save=|p:&Path,b:&[u8],m:u32,dup:&str|if web{write_new(p,b,m,dup)}else{publish(p,b).map(|_|())};
    let files=tree(dir)?;
    let raw=fs::read(dir.join("project.json")).map_err(io)?;
    let seal_path=stamp(pkg,id);
    if web{no_link(&seal_path)?;}
    if fs::read_to_string(seal_path).unwrap_or_default()!=digest(&files,&raw){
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
        let out=dest.join(format!("{name}-source.zip"));
        save(&out,&zip.finish().map_err(|e|e.to_string())?.into_inner(),0o644,"请选择空目录或移走同名文件")?;
        return Ok((out,None))
    }
    if !matches!(mode,"create"|"reuse")||password.len()<12||password.len()>128||!password.bytes().all(|b|b.is_ascii_graphic()){
        return Err("请使用 12–128 位可见英文字符、数字或符号作为密码".into())
    }
    if !web && !cfg!(test) && dest.starts_with(crate::host::work_dir()?.canonicalize().map_err(io)?){
        return Err("请在 Agent 工作区以外选择私密签名目录".into())
    }
    app::ready()?;
    let out=dest.join(format!("{name}-release.apk"));
    if (web&&no_link(&out)?.is_some())||out.try_exists().map_err(io)?{return Err("目标 APK 已存在，未覆盖".into())}
    let pin=root().join("versions").join(format!("{pkg}.cert"));
    if web{no_link(&pin)?;}
    let create=mode=="create";
    let (key,mut secret)=if web{
        if !no_link(&root())?.is_some_and(|m|m.is_dir()){return Err("开发目录异常".into())}
        let keys=root().join("release-keys");
        prepare_keys(&keys)?;
        let key=keys.join(format!("{pkg}.p12"));
        if create&&(no_link(&pin)?.is_some()||no_link(&key)?.is_some()){return Err("已有发布签名，请复用原密钥".into())}
        let secret=if create{Vec::new()}else{read_secret(&key)?};
        (key,secret)
    }else{
        let key=dest.join(format!("{pkg}.p12"));
        if create&&(pin.try_exists().map_err(io)?||key.try_exists().map_err(io)?){return Err("已有发布签名，请复用原密钥".into())}
        let secret=if create{Vec::new()}else{
            if !fs::symlink_metadata(&key).is_ok_and(|v|v.is_file()){return Err(format!("请选择含 {pkg}.p12 的目录"))}
            fs::read(&key).map_err(io)?
        };
        (key,secret)
    };
    let path=root().join(format!("release-{}",crate::store::new_turn_id()));
    mkdir_0700(&path).map_err(io)?;
    let scratch=Scratch(path);
    let work=&scratch.0;
    fs::create_dir(work.join("tmp")).map_err(io)?;
    for (k,v) in files{let p=work.join(k);fs::create_dir_all(p.parent().unwrap()).map_err(io)?;fs::write(p,v).map_err(io)?;}
    let build=Build{work,log:work.join("release.log"),stop:&||if grant.valid(){Ok(())}else{Err("工坊已停用".into())}};
    // Compile before materializing the signing key in the Gradle workspace.
    if !build.assemble(true,"assembleRelease")?{
        let log=fs::read_to_string(&build.log).unwrap_or_default();
        if !log.contains("offline mode")||!build.assemble(false,"assembleRelease")?{return Err("Release 编译失败，请核对依赖缓存和 Release Lint 检查".into())}
    }
    let temp=work.join("sign.p12");
    if create{
        let mut cmd=java(work);
        cmd.args(["-m","java.base/sun.security.tools.keytool.Main","-genkeypair","-storetype","PKCS12","-alias","release","-keyalg","RSA","-keysize","3072","-validity","10950","-dname","CN=Android Release","-storepass:env","QG_PASS","-keystore"]).arg(&temp).env("QG_PASS",password).stdin(std::process::Stdio::null());
        if !build.execute(cmd,"生成密钥")?{
            if no_link(&temp)?.is_some(){fs::remove_file(&temp).map_err(io)?;}
            return Err("生成密钥失败".into());
        }
        secret=fs::read(&temp).map_err(io)?;
    }else{write_new(&temp,&secret,0o600,"临时签名密钥冲突")?;}
    let apk=work.join("signed.apk");
    let jar=destination("build-tools").join("lib/apksigner.jar");
    let mut cmd=java(work);
    cmd.arg("-jar").arg(&jar).args(["sign","--ks"]).arg(&temp).args(["--ks-key-alias","release","--ks-pass","env:QG_PASS","--key-pass","env:QG_PASS","--out"]).arg(&apk).arg(work.join("build/outputs/apk/release/app-release-unsigned.apk")).env("QG_PASS",password).stdin(std::process::Stdio::null());
    let signed=build.execute(cmd,"签名");
    fs::remove_file(&temp).map_err(io)?;
    if !signed?{return Err("签名失败，请检查密钥和密码".into())}
    let mut verify=java(work);
    verify.arg("-jar").arg(jar).args(["verify","--print-certs"]).arg(&apk);
    if !build.execute(verify,"签名核验")?{return Err("验签失败".into())}
    let log=fs::read_to_string(&build.log).map_err(io)?;
    let cert=log.lines().find_map(|s|s.split_once("certificate SHA-256 digest: ").map(|v|v.1.trim())).filter(|v|v.len()==64&&v.bytes().all(|b|b.is_ascii_hexdigit())).ok_or("未能确认签名指纹")?.to_string();
    let old=meta["permissions"].clone();
    app::config::inspect(&apk,pkg,&mut meta)?;
    if !meta["permissions"].as_array().is_some_and(|list|list.iter().all(|p|old.as_array().is_some_and(|l|l.contains(p)))){return Err("发布版新增权限，已停止交付".into())}
    let _active=grant.enter()?;
    if (if web{no_link(&pin)?.is_some()}else{pin.try_exists().map_err(io)?})&&fs::read_to_string(&pin).map_err(io)?!=cert{return Err("签名与首次发布不一致".into())}
    if create{save(&key,&secret,0o600,"已有发布签名，请复用原密钥")?;}
    if if web{no_link(&pin)?.is_none()}else{!pin.exists()}{save(&pin,cert.as_bytes(),0o644,"签名指纹已存在")?;}
    save(&out,&fs::read(&apk).map_err(io)?,0o644,"请选择空目录或移走同名文件")?;
    Ok((out,Some(cert)))
}
pub(crate) fn deliver(dir:&Path,pkg:&str,id:&str,dest:&Path,mode:&str,password:&str)->Result<String,String>{
    let (out,cert)=export(dir,pkg,id,dest,mode,password,false)?;
    let file=out.display().to_string();
    Ok(match cert{Some(c)=>format!("{file} · 证书 SHA-256 {c}"),None=>file})
}
#[allow(dead_code)]
pub(crate) fn web_deliver(dir:&Path,pkg:&str,id:&str,dest:&Path,mode:&str,password:&str)->Result<PathBuf,String>{
    export(dir,pkg,id,dest,mode,password,true).map(|v|v.0)
}
#[test]
fn web_delivery_confines_job_dir_and_isolates_keys(){
    let _sig:fn(&Path,&str,&str,&Path,&str,&str)->Result<PathBuf,String>=web_deliver;
    assert!(pkg_ok("dev.qgenie.a01")&&!pkg_ok("../evil")&&!pkg_ok("a/b")&&!pkg_ok("bad"));
    let job=Scratch(std::env::temp_dir().join(format!("qgenie-job-{}",crate::store::new_turn_id())));
    mkdir_0700(&job.0).unwrap();
    assert!(web_dest(&job.0).is_ok());
    let sub=job.0.join("qgenie-job-nested");
    fs::create_dir(&sub).unwrap();
    assert!(web_dest(&sub).is_err()&&web_dest(&std::env::temp_dir()).is_err()&&web_dest(Path::new("qgenie-job-rel")).is_err());
    let keys=job.0.join("release-keys");
    prepare_keys(&keys).unwrap();
    let p12=keys.join("dev.qgenie.a01.p12");
    assert!(read_secret(&p12).is_err());
    write_new(&p12,b"pkcs12",0o600,"dup").unwrap();
    assert!(write_new(&p12,b"dup",0o600,"dup").is_err()&&read_secret(&p12).unwrap()==b"pkcs12");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt,symlink};
        assert!(mode_is(&fs::symlink_metadata(&keys).unwrap(),0o700)&&mode_is(&fs::symlink_metadata(&p12).unwrap(),0o600));
        fs::set_permissions(&p12,fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_secret(&p12).is_err());
        fs::set_permissions(&p12,fs::Permissions::from_mode(0o600)).unwrap();
        let link=Scratch(std::env::temp_dir().join(format!("qgenie-job-link-{}",crate::store::new_turn_id())));
        symlink(&job.0,&link.0).unwrap();
        let dangling=job.0.join("dangling.p12");
        let link_p12=keys.join("dev.qgenie.a02.p12");
        symlink(&dangling,&link_p12).unwrap();
        assert!(web_dest(&link.0).is_err()&&write_new(&link_p12,b"x",0o600,"dup").is_err()&&!dangling.exists()&&read_secret(&link_p12).is_err());
        fs::set_permissions(&keys,fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&job.0,fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_keys(&keys).is_err()&&web_dest(&job.0).is_err());
    }
}
