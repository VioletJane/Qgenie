//! Signed GitHub Releases. The software trust root is independent of the plugin market.
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::signature::{UnparsedPublicKey, ED25519};
use semver::Version;
use serde::Deserialize;
use serde_json::{json,Value};
use sha2::{Digest,Sha256};
use std::{fs,io::{self,Read,Write},path::Path,time::Duration};

const CURRENT:&str=env!("CARGO_PKG_VERSION");
const REPO:Option<&str>=option_env!("QGENIE_UPDATE_REPO");
const KEY:Option<&str>=option_env!("QGENIE_UPDATE_PUBLIC_KEY");
const MAX:usize=128<<20;
const MANIFEST:usize=8192;
const WINDOWS:bool=cfg!(all(windows,feature="desktop"));
const LINUX:bool=cfg!(all(target_os="linux",feature="server",not(feature="desktop")));
const SOCKET:&str="/run/qgenie-update.sock";
const EXE:&str=if WINDOWS {"Qgenie.exe"} else {"qgenie-server"};

fn source()->Result<(&'static str,Vec<u8>),String>{
    let repo=crate::github::repo(REPO.unwrap_or(""))?;
    let key=STANDARD.decode(KEY.unwrap_or("")).map_err(|_|"更新公钥格式无效")?;
    if key.len()!=32 {return Err("未配置更新公钥".into());}
    Ok((repo,key))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    repository:String, version:String, windows:String, linux:String,
    zip:String, tar:String, signature:String,
}

impl Release {
    fn message(&self)->String {
        format!("qgenie-release-v1\n{}\n{}\n{}\n{}\n{}\n{}",self.repository,self.version,self.windows,self.linux,self.zip,self.tar)
    }
    fn verify(bytes:&[u8],repo:&str,key:&[u8])->Result<Self,String>{
        let r:Self=serde_json::from_slice(bytes).map_err(|_|"发布清单格式错误")?;
        if r.repository!=repo || parse(&r.version).is_none() ||
            [&r.windows,&r.linux,&r.zip,&r.tar].iter().any(|h|h.len()!=64||!h.bytes().all(|c|c.is_ascii_hexdigit())){
            return Err("版本、仓库或文件摘要无效".into());
        }
        let sig=STANDARD.decode(&r.signature).map_err(|_|"更新签名格式错误")?;
        UnparsedPublicKey::new(&ED25519,key).verify(r.message().as_bytes(),&sig)
            .map_err(|_|"软件更新签名验证失败")?;
        Ok(r)
    }
    fn check(&self,bin:&[u8],windows:bool)->Result<(),String>{
        let hash:String=Sha256::digest(bin).iter().map(|v|format!("{v:02x}")).collect();
        if hash != *if windows {&self.windows} else {&self.linux} {return Err("程序摘要不匹配".into());}
        Ok(())
    }
}

fn parse(v:&str)->Option<Version>{
    Version::parse(v).ok().filter(|v|v.build.is_empty())
}

fn select(list:&Value,preview:bool)->Option<Version>{
    list.as_array()?.iter().filter(|r|r["draft"]==false && (preview||r["prerelease"]==false))
        .filter_map(|r|parse(r["tag_name"].as_str()?.strip_prefix('v')?))
        .filter(|v|preview||v.pre.is_empty()).max()
}

async fn latest(repo:&str,key:&[u8],preview:bool)->Result<Vec<u8>,String>{
    let endpoint=if preview {"releases?per_page=30"} else {"releases/latest"};
    let raw=crate::github::get(format!("https://api.github.com/repos/{repo}/{endpoint}"),4<<20).await?;
    let data:Value=serde_json::from_slice(&raw).map_err(|_|"无法解析 GitHub 版本信息")?;
    let list=if preview {data} else {json!([data])};
    let version=select(&list,preview).ok_or("未找到符合通道的发布版本")?;
    let bytes=crate::github::get(format!("https://github.com/{repo}/releases/download/v{version}/latest.json"),MANIFEST).await?;
    let r=Release::verify(&bytes,repo,key)?;
    if r.version!=version.to_string(){return Err("清单与发布标签不匹配".into());}
    Ok(bytes)
}

static BUSY:tokio::sync::Mutex<()>=tokio::sync::Mutex::const_new(());

fn supported()->bool {
    cfg!(target_arch="x86_64") && (WINDOWS && std::env::current_exe().is_ok_and(|p|
        p.file_name().is_some_and(|s|s.eq_ignore_ascii_case(EXE))) ||
        LINUX && Path::new(SOCKET).exists() &&
        std::env::current_exe().is_ok_and(|p|p==Path::new("/opt/qgenie/qgenie-server")))
}

pub(crate) fn configured()->bool { !REPO.unwrap_or("").trim().is_empty() }

pub(crate) async fn check(preview:bool,force:bool)->Result<Value,String>{
    let _guard=BUSY.try_lock().map_err(|_|"更新操作正在进行")?;
    if !configured(){return Ok(json!({"configured":false}));}
    let (repo,key)=source()?;
    let path=crate::paths::cache().join(if preview {"release-preview.json"} else {"release.json"});
    let cached=if !force && path.metadata().is_ok_and(|m|m.len()<=MANIFEST as u64 &&
        m.modified().ok().and_then(|t|t.elapsed().ok()).is_some_and(|age|age.as_secs()<86400)){
        fs::read(&path).ok().and_then(|b|Release::verify(&b,repo,&key).ok())
    }else{None};
    let r=if let Some(r)=cached {r} else {
        let bytes=latest(repo,&key,preview).await?;
        let _=fs::create_dir_all(path.parent().unwrap()).and_then(|_|fs::write(path, &bytes));
        Release::verify(&bytes,repo,&key)?
    };
    let version=parse(&r.version).unwrap();
    let supported=supported();
    Ok(json!({"configured":true,"version":r.version,"available":version>Version::parse(CURRENT).unwrap()
        && (preview||version.pre.is_empty()),"supported":supported,
        "url":format!("https://github.com/{repo}/releases/tag/v{}",r.version)}))
}

fn idle(st:&crate::AppState)->Result<(),String>{
    if st.agent.lock().unwrap().values().any(|rt|rt.is_running()) ||
        crate::downloads::component_status().is_some_and(|s|s.busy) ||
        crate::plugin_agent::ARBITER.activity_view(None)["active"].as_array().is_some_and(|l|!l.is_empty()){
        return Err("请等待运行中的任务结束再更新".into());
    }
    Ok(())
}

pub(crate) async fn apply(st:&crate::AppState,version:String,preview:bool)->Result<(),String>{
    let _guard=BUSY.try_lock().map_err(|_|"更新操作正在进行")?;
    let (repo,key)=source()?;
    if !supported() {return Err("此平台需手动更新".into());}
    idle(st)?;
    let bytes=latest(repo,&key,preview).await?;
    let r=Release::verify(&bytes,repo,&key)?;
    if r.version!=version || !newer(&r) {return Err("可用版本已变化，请重新检查".into());}
    let bin=crate::github::get(format!("https://github.com/{repo}/releases/download/v{version}/{EXE}"),MAX).await?;
    r.check(&bin,WINDOWS)?;
    idle(st)?;
    crate::bridge::async_runtime::spawn_blocking(move || {
        let _kit=crate::downloads::android::developer::lock()?;
        let _plugins=crate::plugin::install::lock()?;
        send(&bytes,&bin).map_err(|e|format!("无法启动更新：{e}"))
    }).await.map_err(|e|e.to_string())?
}

fn newer(r:&Release)->bool {parse(&r.version).is_some_and(|v|v>Version::parse(CURRENT).unwrap())}

// No filenames, URLs or commands are accepted by the privileged side.
fn transmit(mut out:impl Write,manifest:&[u8],bin:&[u8])->io::Result<()>{
    for data in [manifest,bin] {
        out.write_all(&(data.len() as u32).to_be_bytes())?;
        out.write_all(data)?;
    }
    out.flush()
}

fn receive(mut input:impl Read,repo:&str,key:&[u8])->Result<Vec<u8>,String>{
    let mut part=|limit|->io::Result<Vec<u8>>{
        let mut len=[0;4];
        input.read_exact(&mut len)?;
        let n=u32::from_be_bytes(len) as usize;
        if n==0||n>limit{return Err(io::Error::other("更新文件大小异常"));}
        let mut data=vec![0;n];
        input.read_exact(&mut data)?;
        Ok(data)
    };
    let r=Release::verify(&part(MANIFEST).map_err(|e|e.to_string())?,repo,key)?;
    if !newer(&r){return Err("拒绝重复安装或降级".into());}
    let bin=part(MAX).map_err(|e|e.to_string())?;
    r.check(&bin,WINDOWS)?;
    Ok(bin)
}

fn swap(target:&Path,stage:&Path,launch:impl Fn(bool)->io::Result<()>)->io::Result<()>{
    let backup=target.with_extension("qgenie-previous");
    let save=||->io::Result<()>{
        if backup.exists(){fs::remove_file(&backup)?;}
        fs::hard_link(target,&backup)
    };
    if let Err(e)=save(){if WINDOWS {let _=launch(true);} return Err(e);}
    // Windows still holds the running image until the desktop finishes shutting down.
    let mut attempts=if WINDOWS {120} else {0};
    loop {
        match fs::rename(stage,target) {
            Ok(())=>break,
            Err(_) if attempts>0=>{attempts-=1;std::thread::sleep(Duration::from_millis(250));}
            Err(e)=>{if WINDOWS {let _=launch(true);} return Err(e)},
        }
    }
    if let Err(e)=launch(false){
        fs::rename(&backup,target)?;
        launch(true)?;
        return Err(io::Error::other(format!("新版启动失败，已回滚：{e}")));
    }
    Ok(())
}

#[cfg(all(unix,not(feature="desktop")))]
fn send(manifest:&[u8],bin:&[u8])->io::Result<()> {
    let mut stream=std::os::unix::net::UnixStream::connect(SOCKET)?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    transmit(&stream,manifest,bin)?;
    let mut ack=[0;1];
    stream.read_exact(&mut ack)?;
    if ack!=[1]{return Err(io::Error::other("服务拒绝更新"));}
    Ok(())
}

#[cfg(all(windows,feature="desktop"))]
fn send(manifest:&[u8],bin:&[u8])->io::Result<()> {
    use std::process::Stdio;
    let exe=std::env::current_exe()?;
    if !exe.file_name().unwrap().to_string_lossy().eq_ignore_ascii_case(EXE) {
        return Err(io::Error::other("请使用正式版 Qgenie.exe"));
    }
    let helper=exe.with_file_name(format!("Qgenie-update-{}.exe",std::process::id()));
    let mut copy=fs::File::create_new(&helper)?;
    io::copy(&mut fs::File::open(&exe)?,&mut copy)?;
    drop(copy);
    let mut child=crate::platform::background(&helper).arg("--apply-update")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut input=child.stdin.take().unwrap();
    let mut output=child.stdout.take().unwrap();
    std::thread::scope(|scope|{
        let (tx,rx)=std::sync::mpsc::channel();
        scope.spawn(move || {
            let mut ack=[0;1];
            let result=transmit(&mut input,manifest,bin).and_then(|_|output.read_exact(&mut ack));
            let _=tx.send(result.is_ok() && ack==[1]);
        });
        if rx.recv_timeout(Duration::from_secs(45))!=Ok(true) {
            let _=child.kill();
            let _=child.wait();
            let _=fs::remove_file(helper);
            return Err(io::Error::other("更新程序未就绪"));
        }
        Ok(())
    })
}

#[cfg(not(any(all(windows,feature="desktop"),all(unix,not(feature="desktop")))))]
fn send(_: &[u8],_: &[u8])->io::Result<()> { Err(io::Error::other("请手动安装")) }

#[cfg(all(windows,feature="desktop"))]
fn launch(target:&Path,rollback:bool)->io::Result<()>{
    let mut cmd=crate::platform::background(target);
    let helper=std::env::current_exe()?;
    cmd.env("QGENIE_UPDATE_CLEAN",helper.file_name().unwrap());
    if rollback {cmd.spawn()?;return Ok(());}
    let mut child=cmd.env("QGENIE_UPDATE_BOOT","1").spawn()?;
    let marker=target.with_extension(format!("{}.ready",child.id()));
    for _ in 0..240 {
        if child.try_wait()?.is_some(){return Err(io::Error::other("程序意外退出"));}
        if fs::read_to_string(&marker).ok()==Some(child.id().to_string()) {
            let _=fs::remove_file(marker);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    child.kill()?;
    child.wait()?;
    Err(io::Error::other("界面启动超时"))
}

#[cfg(all(target_os="linux",not(feature="desktop")))]
fn launch(_: &Path,rollback:bool)->io::Result<()>{
    let systemctl=|action|std::process::Command::new("/usr/bin/systemctl")
        .args([action,"qgenie-server.service"]).status();
    if rollback {let _=systemctl("reset-failed");}
    if systemctl("restart")?.success(){Ok(())}else{Err(io::Error::other("服务未能就绪"))}
}

#[cfg(any(all(windows,feature="desktop"),all(target_os="linux",not(feature="desktop"))))]
pub(crate) fn helper()->Result<(),String>{
    let current=std::env::current_exe().map_err(|e|e.to_string())?;
    if WINDOWS && !current.file_name().unwrap().to_string_lossy().starts_with("Qgenie-update-") ||
        LINUX && current!=Path::new("/opt/qgenie/qgenie-server") {
        return Err("更新入口位置不正确".into());
    }
    let (repo,key)=source()?;
    let bytes=receive(io::stdin().lock(),repo,&key)?;
    let target=current.with_file_name(EXE);
    let stage=target.with_extension(format!("{}.next",std::process::id()));
    let file=fs::File::create_new(&stage).map_err(|e|e.to_string())?;
    let prepare=||->io::Result<()>{
        let mut file=file;
        file.write_all(&bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        file.sync_all()?;
        io::stdout().write_all(&[1])?;
        io::stdout().flush()
    };
    let result=prepare().and_then(|_|{
        std::thread::sleep(Duration::from_secs(2));
        swap(&target,&stage,|rollback|launch(&target,rollback))
    });
    if result.is_err(){let _=fs::remove_file(stage);}
    result.map_err(|e|e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair,KeyPair};

    #[test]
    fn signed_platform_and_version(){
        let key=Ed25519KeyPair::from_seed_unchecked(&[17;32]).unwrap();
        let repo="org/test";
        let hash:String=Sha256::digest(b"test").iter().map(|v|format!("{v:02x}")).collect();
        let mut raw=json!({"repository":repo,"version":"9999.0.0","windows":hash,"linux":hash,"zip":hash,"tar":hash,"signature":""});
        let mut r:Release=serde_json::from_value(raw.clone()).unwrap();
        raw["signature"]=json!(STANDARD.encode(key.sign(r.message().as_bytes())));
        let mut frame=vec![];
        transmit(&mut frame,raw.to_string().as_bytes(),b"test").unwrap();
        let pk=key.public_key().as_ref();
        assert_eq!(receive(frame.as_slice(),repo,pk).unwrap(),b"test");
        assert!(receive(frame.as_slice(),"org/other",pk).is_err());
        assert!(receive(frame.as_slice(),repo,&[0;32]).is_err());
        *frame.last_mut().unwrap()^=1;
        assert!(receive(frame.as_slice(),repo,pk).is_err());
        assert!(receive(&[255u8;4][..],repo,pk).is_err());
        r.windows="0".repeat(64);
        assert!(r.check(b"test",true).is_err() && r.check(b"test",false).is_ok());
        r.version=CURRENT.into();
        assert!(!newer(&r));
    }

    #[test]
    fn channels(){
        let list=json!([{"draft":false,"prerelease":true,"tag_name":"v2.0.0-beta.2"},
            {"draft":false,"prerelease":false,"tag_name":"v1.10.0"},
            {"draft":false,"prerelease":false,"tag_name":"v1.9.0"},
            {"draft":true,"prerelease":false,"tag_name":"v3.0.0"}]);
        assert_eq!(select(&list,false),parse("1.10.0"));
        assert_eq!(select(&list,true),parse("2.0.0-beta.2"));
        assert!(parse("../../other").is_none());
    }

    #[test]
    fn rollback_on_start_failure(){
        let dir=std::env::temp_dir().join(format!("qg-swap-{}",std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target=dir.join("app");
        let stage=dir.join("app.next");
        fs::write(&target,b"old").unwrap();
        fs::write(&stage,b"new").unwrap();
        assert!(swap(&target,&stage,|rollback|{
            if rollback {assert_eq!(fs::read(&target)?,b"old");Ok(())}
            else {assert_eq!(fs::read(&target)?,b"new");Err(io::Error::other("failed"))}
        }).is_err());
        assert_eq!(fs::read(&target).unwrap(),b"old");
        fs::write(&stage,b"new").unwrap();
        swap(&target,&stage,|_|Ok(())).unwrap();
        assert_eq!(fs::read(target.with_extension("qgenie-previous")).unwrap(),b"old");
        fs::remove_dir_all(dir).unwrap();
    }
}
