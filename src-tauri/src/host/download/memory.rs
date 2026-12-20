//! File cache is task-local. Only hashed route keys and transport outcomes span tasks.
use super::*;
use sha2::{Digest,Sha256};
use std::{collections::VecDeque,sync::Mutex};

pub(super) type Key = [u8;32];
pub(super) fn key(data: impl AsRef<[u8]>) -> Key { Sha256::digest(data).into() }
#[derive(Clone)]
pub(super) struct Saved {
    pub key:Key, pub file:String, pub digest:String, pub mime:String, pub at:Instant,
}
struct Attempt {origin:Key, source:String, at:Instant, ok:bool, node:bool}

#[derive(Default)]
pub struct Memory {
    files:Mutex<VecDeque<Saved>>,
    parent:Option<std::sync::Arc<AtomicBool>>,
}
fn routes() -> &'static Mutex<VecDeque<Attempt>> {
    static ROUTES: Mutex<VecDeque<Attempt>> = Mutex::new(VecDeque::new());
    &ROUTES
}
impl Memory {
    pub fn for_task(parent:std::sync::Arc<AtomicBool>)->Self {
        Self { parent:Some(parent), ..Self::default() }
    }
    pub(super) fn cancelled(&self)->bool {
        self.parent.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire))
    }
    pub(super) fn get(&self,id:Key)->Option<Saved>{
        self.files.lock().unwrap().iter().rev().find(|v|v.key==id && v.at.elapsed()<Duration::from_secs(300)).cloned()
    }
    pub(super) fn save(&self,s:Saved)->Option<String>{
        let mut files=self.files.lock().unwrap();
        files.retain(|v| !v.file.eq_ignore_ascii_case(&s.file));
        let same=files.iter().rev().find(|v|v.digest==s.digest).map(|v|v.file.clone());
        if files.len()>=64 {files.pop_front();}
        files.push_back(s);
        same
    }
    pub(super) fn record(&self,origin:Key,source:&str,ok:bool,node:bool){
        let mut routes=routes().lock().unwrap();
        routes.retain(|v|v.origin!=origin || v.source!=source);
        if routes.len()>=64 {routes.pop_front();}
        routes.push_back(Attempt{origin,source:source.into(),at:Instant::now(),ok,node});
    }
    pub(super) fn order(&self,origin:Key,url:&str)->Vec<(String,String,bool)>{
        let mut list=fetch_candidates(url);
        let routes=routes().lock().unwrap();
        let state=|source:&str|routes.iter().rev().find(|v|v.origin==origin && v.source==source
            && v.at.elapsed()<Duration::from_secs(if v.ok {300}else{60}));
        list.sort_by_key(|(label,_)|match state(label) {Some(a) if a.ok=>0,None=>1,_=>2});
        list.into_iter().map(|(label,url)| {
            let node=state(&label).is_some_and(|a|a.ok && a.node);
            (label,url,node)
        }).collect()
    }
}

// Hash the bytes actually being published, including on cache hits.
pub(super) fn digest(path:&Path,mut dest:Option<&mut fs::File>,cancel:&AtomicBool,end:Instant)->Result<String,String>{
    let mut input=fs::File::open(path).map_err(|e|e.to_string())?;
    let mut sha=Sha256::new();
    let mut buf=vec![0;128*1024];
    let mut total=0;
    loop {
        if cancel.load(Ordering::Relaxed){return Err("下载已取消".into());}
        if Instant::now()>=end {return Err("下载校验超时".into());}
        let n=input.read(&mut buf).map_err(|e|e.to_string())?;
        if n==0 {break;}
        total+=n as u64;
        if total>MAX_FETCH_BYTES {return Err("文件过大".into());}
        sha.update(&buf[..n]);
        if let Some(out)=dest.as_mut(){out.write_all(&buf[..n]).map_err(|e|e.to_string())?;}
    }
    Ok(sha.finalize().iter().map(|b|format!("{b:02x}")).collect())
}
