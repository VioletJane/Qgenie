//! Only host-generated build state survives between builds. Published versions are independent.
use super::*;

pub(super) struct Workspace {
    pub path: PathBuf,
    pub reused: bool,
    _lock: File,
}
fn key(name:&str)->bool {
    name.strip_prefix("dev.qgenie.a").is_some_and(|s|
        (2..=32).contains(&s.len()) && s.bytes().all(|b|b.is_ascii_hexdigit()))
}
fn folder(p:&Path)->Result<(),String>{
    if !p.try_exists().map_err(io)? {fs::create_dir(p).map_err(io)?;}
    let m=fs::symlink_metadata(p).map_err(io)?;
    if !m.is_dir() || m.is_symlink(){return Err("构建目录不可用".into());}
    #[cfg(windows)]
    if std::os::windows::fs::MetadataExt::file_attributes(&m)&0x400!=0{return Err("构建目录不可使用链接".into());}
    Ok(())
}
impl Workspace {
    pub fn open(parent:&Path,package:&str)->Result<Self,String>{
        if !key(package){return Err("工程包名无效".into());}
        folder(parent)?;
        let mut opts=File::options();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut opts,0);
        let file=opts.open(parent.join("build.lock")).map_err(|_|"无法独占构建目录，请检查权限或其他窗口")?;
        #[cfg(unix)]
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("构建目录正被使用，请稍后重试".into());
        }
        let path=parent.join(package);
        folder(&path)?;
        let marker=path.join(".qgenie-cache");
        let entries = fs::read_dir(&path).map_err(io)?
            .collect::<Result<Vec<_>, _>>().map_err(io)?;
        let reused = if entries.is_empty() {
            fs::File::create_new(&marker).map_err(io)?;
            false
        } else {
            if !fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()) {
                return Err("构建目录含未识别的文件，已保留原目录。请勿用脚本删除，需由用户核对。".into());
            }
            match fs::read(&marker).map_err(io)?.as_slice() {
                b"v1" => true,
                b"busy" => false,
                _ => return Err("缓存标记异常，已保留原目录，请勿手动清空".into()),
            }
        };
        // Mark before removing inputs. Interrupted cleanup must never lose ownership.
        fs::write(&marker, "busy").map_err(io)?;
        for entry in entries {
            let name = entry.file_name();
            if name == ".qgenie-cache" { continue; }
            let p = entry.path();
            let dir = entry.file_type().map_err(io)?.is_dir();
            if dir {
                folder(&p)?;
                if reused && matches!(name.to_str(), Some("build"|".gradle"|".kotlin")) { continue; }
                // JVM temp files are not source inputs. A mapped DLL can even block
                // renaming its parent. Retry disposal on the next build after release.
                if name == "tmp" {
                    let _ = fs::remove_dir_all(&p);
                    continue;
                }
            }
            let remove = || if dir { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
            if let Err(first) = remove() {
                if first.kind() == std::io::ErrorKind::NotFound { continue; }
                std::thread::sleep(std::time::Duration::from_millis(250));
                if let Err(e) = remove() {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("宿主清理构建缓存 {} 失败（{e}）。请等待文件释放再构建，不要用脚本清理或结束进程。",name.to_string_lossy()));
                    }
                }
            }
        }
        // Keep the current project and the three most recently used siblings.
        let mut old=Vec::new();
        for e in fs::read_dir(parent).map_err(io)?.flatten(){
            let p=e.path();
            if p==path || !e.file_name().to_str().is_some_and(key) || !p.is_dir() || folder(&p).is_err(){continue;}
            if !fs::read(p.join(".qgenie-cache")).is_ok_and(|v|v==b"busy" || v==b"v1"){continue;}
            if let Ok(t)=p.join(".qgenie-cache").metadata().and_then(|m|m.modified()){old.push((t,p));}
        }
        old.sort_unstable_by(|a,b|b.0.cmp(&a.0));
        for (_,p) in old.into_iter().skip(3){let _=fs::remove_dir_all(p);}
        Ok(Self{path,reused,_lock:file})
    }
    pub fn clean(&self)->Result<(),String>{
        for n in ["build",".gradle",".kotlin"]{
            let p=self.path.join(n);
            if p.try_exists().map_err(io)?{folder(&p)?;fs::remove_dir_all(p).map_err(io)?;}
        }
        Ok(())
    }
    pub fn complete(&self){let _=fs::write(self.path.join(".qgenie-cache"),"v1");}
}
#[cfg(all(test, unix))]
#[test]
fn build_lock_excludes_sibling_projects_until_drop() {
    let root = std::env::temp_dir().join(crate::store::new_turn_id());
    let work = Workspace::open(&root, "dev.qgenie.aaa").unwrap();
    assert!(Workspace::open(&root, "dev.qgenie.abb").is_err());
    work.complete();
    drop(work);
    assert!(Workspace::open(&root, "dev.qgenie.aaa").unwrap().reused);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, windows))]
#[test]
fn locked_input_is_recoverable_and_sqlite_does_not_break_incremental_builds() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = std::env::temp_dir().join(crate::store::new_turn_id());
    let id = "dev.qgenie.aaa";
    let work = Workspace::open(&root, id).unwrap();
    let dir = work.path.clone();
    fs::create_dir(dir.join("tmp")).unwrap();
    fs::create_dir(dir.join("build")).unwrap();
    let dll = File::options().write(true).create_new(true).share_mode(0)
        .open(dir.join("tmp/sqlitejdbc.dll")).unwrap();
    work.complete();
    drop(work);
    let next = Workspace::open(&root, id).unwrap();
    assert!(next.reused && dir.join("build").exists() && dir.join("tmp/sqlitejdbc.dll").exists());
    drop(dll);
    let lock = File::options().write(true).create_new(true).share_mode(0)
        .open(dir.join("build.gradle")).unwrap();
    drop(next);
    assert!(Workspace::open(&root,id).is_err());
    assert_eq!(fs::read(dir.join(".qgenie-cache")).unwrap(), b"busy");
    drop(lock);
    let recovered = Workspace::open(&root,id).unwrap();
    assert!(!recovered.reused && fs::read_dir(&dir).unwrap().count()==1);
    drop(recovered);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn isolated_cache_never_reuses_inputs_or_interrupted_outputs(){
    let dir=std::env::temp_dir().join(format!("cache-test-{}",crate::store::new_turn_id()));
    let id="dev.qgenie.aa11";
    assert!(Workspace::open(&dir,"../outside").is_err());
    {
        let first=Workspace::open(&dir,id).unwrap();
        assert!(!first.reused);
        fs::create_dir_all(first.path.join("src")).unwrap();
        fs::create_dir_all(first.path.join("build")).unwrap();
        fs::write(first.path.join("src/Old.kt"),"obsolete").unwrap();
        fs::write(first.path.join("build.gradle"),"obsolete").unwrap();
        fs::write(first.path.join("build/outputs"),"old").unwrap();
        first.complete();
    }
    {
        let next=Workspace::open(&dir,id).unwrap();
        assert!(next.reused && next.path.join("build/outputs").exists());
        assert!(!next.path.join("build.gradle").exists()&&!next.path.join("src").exists());
        let log=next.path.join("build.log");
        fs::write(&log,"e: unresolved reference").unwrap();
        assert!(!damaged(&log));
        fs::write(&log,"Corrupted cache").unwrap();
        assert!(damaged(&log));
    }
    {
        let interrupted=Workspace::open(&dir,id).unwrap();
        assert!(!interrupted.reused && !interrupted.path.join("build").exists());
        interrupted.complete();
    }
    let foreign=dir.join("dev.qgenie.aeeee");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("other"),"keep").unwrap();
    assert!(Workspace::open(&dir,"dev.qgenie.aeeee").is_err());
    for n in 10..16 {Workspace::open(&dir,&format!("dev.qgenie.a{n}")).unwrap().complete();}
    assert!(foreign.join("other").is_file());
    assert_eq!(fs::read_dir(&dir).unwrap().flatten().filter(|e|e.path().join(".qgenie-cache").is_file()).count(),4);
    fs::remove_dir_all(dir).unwrap();
}
pub(super) fn damaged(log:&Path)->bool{
    let text=fs::read_to_string(log).unwrap_or_default().to_lowercase();
    ["corrupt cache","corrupted cache","could not read workspace metadata","could not load the value of field",
     "could not read execution history","could not load module mapping","incremental compilation failed",
     "cannot read cache","failed to read cache"].iter().any(|s|text.contains(s))
}

