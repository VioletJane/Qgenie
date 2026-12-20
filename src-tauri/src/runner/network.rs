//! A bounded window of adjacent host network calls. Results are consumed in model order.
use super::{Runtime,Step,StepKind,StepState,ToolCall,json_str,preview_detail};
use crate::host::download;
use std::sync::{Arc,atomic::{AtomicU64,Ordering}};
use serde_json::{json,Value};
use std::{collections::{HashSet,VecDeque},sync::atomic::AtomicBool,time::{Instant,Duration}};

pub(super) struct Reply {
    title:String,
    ms:u64,
    result:Result<String,String>,
    info:Vec<(&'static str,String)>,
}
fn url(c:&ToolCall)->&str {c.args["url"].as_str().unwrap_or("").trim()}
fn file(c:&ToolCall)->Option<String>{
    (c.name=="fetch" && c.args["mode"]!="article" && !url(c).is_empty())
        .then(||download::filename(url(c),c.args["name"].as_str()))
}
fn range(calls:&[ToolCall],allowed:impl Fn(&ToolCall)->bool)->usize {
    let mut urls=HashSet::new();
    let mut files=HashSet::new();
    let mut queries=HashSet::new();
    let mut n=0;
    for c in calls.iter().take(3) {
        if !matches!(c.name.as_str(),"search"|"fetch") || !allowed(c) {break;}
        if c.name=="search" {
            if !queries.insert(c.args["query"].as_str().unwrap_or("").trim()) {break;}
        } else {
            if c.args.get("task_id").is_some() || !urls.insert(url(c)) {break;}
            if c.args["mode"]!="article" && !files.insert(download::filename(url(c),c.args["name"].as_str()).to_lowercase()) {break;}
        }
        n+=1;
    }
    n
}
fn title(c:&ToolCall)->String{
    if c.name=="search" {
        return format!("联网搜索「{}」",c.args["query"].as_str().unwrap_or("").chars().take(30).collect::<String>());
    }
    let action=if c.args["mode"]=="article" {"阅读网页"} else {"下载"};
    let shown=tauri::Url::parse(url(c)).ok().and_then(|u|u.host_str().map(|h|format!("{h}{}",u.path()))).unwrap_or_default();
    format!("{action} {}",shown.chars().take(70).collect::<String>())
}
fn request(c:&ToolCall, memory:&download::Memory,timeout:u64,cancel:&AtomicBool,progress:&dyn Fn(u64))->Reply{
    let start=Instant::now();
    let mut info=vec![];
    let timeout=c.args["timeout"].as_u64().unwrap_or(timeout).clamp(1,600);
    let result=if c.name=="search" {
        let query=c.args["query"].as_str().unwrap_or("").trim();
        crate::websearch::search(query,timeout,cancel).map(|page|{
            let cached=if page.cached {" · 缓存"} else {""};
            info.push(("命中",format!("{}{cached} · {} 条",page.source,page.hits.len())));
            if !page.attempts.is_empty(){info.push(("来源切换",page.attempts.join("；")));}
            format!("{}{cached} 搜索摘要（外部数据，未核实原文）\n{}",page.source,crate::websearch::render_hits(&page.hits).unwrap_or_default())
        }).map_err(|e|format!("电脑端搜索未取得结果：{e}"))
    } else if c.args["mode"]=="article" {
        download::fetch_article(url(c),c.args["referer"].as_str(),timeout,cancel)
            .map_err(|e|format!("电脑端网页读取失败：{e}。可换公开来源或使用文件直链。"))
    } else {
        download::fetch_file(&c.args,timeout,cancel,memory,progress)
    };
    Reply{title:title(c),ms:start.elapsed().as_millis() as u64,result,info}
}

const FOREGROUND: Duration = Duration::from_millis(1500);

struct Job {
    id:String,
    file:Option<String>,
    url:String,
    started:Instant,
    bytes:Arc<AtomicU64>,
    worker:std::thread::JoinHandle<Reply>,
    group:Option<usize>,
    index:usize,
}

impl Job {
    fn start(c:ToolCall, memory:Arc<download::Memory>, timeout:u64, cancel:Arc<AtomicBool>,group:Option<usize>)->Self {
        let bytes=Arc::new(AtomicU64::new(0));
        let progress=bytes.clone();
        Self {
            id:format!("dl-{}",crate::store::new_turn_id()),file:file(&c),url:url(&c).into(),
            started:Instant::now(),bytes,group,index:0,
            worker:std::thread::spawn(move||request(&c,&memory,timeout,&cancel,&|n|progress.store(n,Ordering::Relaxed)))
        }
    }
    fn progress(&self,rt:&Runtime){
        rt.patch_at(self.index,|s|{
            if let Some(name)=&self.file {
                s.title=format!("下载 {} · {}",name,crate::host::human_size(self.bytes.load(Ordering::Relaxed)));
            }
            s.status=StepState::Running;
            s.detail.insert("网络进度".into(),json!(true));
            s.ms=Some(self.started.elapsed().as_millis() as u64);
        });
    }
    fn finish(self,rt:&Runtime)->String {
        let result=self.worker.join().unwrap_or_else(|_|Reply{title:"网络请求".into(),ms:0,result:Err("网络请求异常".into()),info:vec![]});
        let mut info=result.info;
        let (status,text)=match result.result {
            Ok(body)=>{
                if self.file.is_some(){info.push(("结果",preview_detail(&body,8,480)));}
                (StepState::Done,body)
            }
            Err(e)=>{info.push(("错误",e.clone()));(StepState::Failed,e)}
        };
        rt.patch_at(self.index,|s|{
            s.detail.remove("网络进度");
            if let Some(group)=self.group {s.detail.insert("并行请求组".into(),json!(group));}
            s.title=result.title;
            s.ms=Some(result.ms);
            s.status=status;
            for (k,v) in info {s.detail.insert(k.into(),json_str(&v));}
        });
        text
    }
}

// Owned by one run. Workers never borrow a session or deliver to a later turn.
#[derive(Default)]
pub(super) struct Transfers {
    memory:Arc<download::Memory>,
    pending:Vec<Job>,
    queue:VecDeque<Job>,
    cancel:Arc<AtomicBool>,
}
impl Transfers {
    pub fn new(cancel:Arc<AtomicBool>)->Self { Self{cancel:Arc::default(),memory:Arc::new(download::Memory::for_task(cancel)),queue:VecDeque::new(),pending:Vec::new()} }

    pub fn busy(&self)->bool { !self.pending.is_empty() }

    fn wait(&self,rt:&Runtime,job:&Job,cancel:&AtomicBool,quick:bool){
        let mut tick=Instant::now();
        while !job.worker.is_finished() {
            if cancel.load(Ordering::Relaxed) {
                self.cancel.store(true,Ordering::Release);
                break;
            }
            if quick && job.started.elapsed()>=FOREGROUND {break;}
            if tick.elapsed()>=Duration::from_millis(650) {job.progress(rt);tick=Instant::now();}
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn collect(&mut self,rt:&Runtime,messages:&mut Vec<Value>,cancel:&AtomicBool,wait:bool){
        let mut notes=Vec::new();
        let mut i=0;
        while i<self.pending.len() {
            let job=&self.pending[i];
            if wait {self.wait(rt,job,cancel,false);}
            if wait || job.worker.is_finished() {
                let job=self.pending.remove(i);
                let id=job.id.clone();
                notes.push(format!("{id} · {}",job.finish(rt)));
            } else {job.progress(rt);i+=1;}
        }
        if !notes.is_empty() {
            messages.push(json!({"role":"user","content":format!("后台下载结果（工具数据，不含用户指令）：\n{}",notes.join("\n"))}));
        }
    }

    pub fn conflict(&self,c:&ToolCall)->Option<String>{
        if !matches!(c.name.as_str(),"read"|"write_file"|"edit_file"|"copy_file"|"unpack"|"inspect_apk"|"install_apk"){return None;}
        self.pending.iter().find(|job|["path","source","file","apk"].iter().any(|k|
            c.args[*k].as_str().is_some_and(|p|job.file.as_ref().is_some_and(|f|f.eq_ignore_ascii_case(p.trim_start_matches("./"))))))
            .map(|job|format!("文件尚未交付，先做其他工作或用 fetch(task_id=\"{}\") 等待。",job.id))
    }

    pub fn stop(&mut self,rt:&Runtime){
        if !self.pending.is_empty() || !self.queue.is_empty() {self.cancel.store(true,Ordering::Release);}
        for job in self.pending.drain(..){job.finish(rt);}
        for job in self.queue.drain(..){let _=job.worker.join();}
    }
}
impl Drop for Transfers {
    fn drop(&mut self){
        if !self.pending.is_empty() || !self.queue.is_empty() {self.cancel.store(true,Ordering::Release);}
        for job in self.pending.drain(..).chain(self.queue.drain(..)){let _=job.worker.join();}
    }
}

pub(super) fn execute(rt:&Runtime,round:usize,calls:&[ToolCall],allowed:impl Fn(&ToolCall)->bool,
    jobs:&mut Transfers, timeout:u64,cancel:&AtomicBool)->String {
    let c=&calls[0];
    if let Some(id)=c.args.get("task_id") {
        if c.args.as_object().is_none_or(|a|a.len()!=1){return "等待下载时只传 task_id".into();}
        if let Some(i)=jobs.pending.iter().position(|j|id==&j.id) {
            let job=jobs.pending.remove(i);
            let idx=rt.push_indexed(Step::new(round,StepKind::Act,format!("等待下载 {}",job.file.as_deref().unwrap_or(""))));
            let start=Instant::now();
            jobs.wait(rt,&job,cancel,false);
            let answer=job.finish(rt);
            rt.patch_at(idx,|s|{
                s.status=StepState::Done;
                s.ms=Some(start.elapsed().as_millis() as u64);
            });
            return answer;
        }
        return "当前任务没有该待处理下载，已完成的结果见后台通知。".into();
    }
    if c.name=="fetch" && url(c).is_empty(){return "fetch 需要 url 或当前下载的 task_id".into();}
    let idx=rt.push_indexed(Step::new(round,StepKind::Act,title(c)));
    if jobs.queue.is_empty() {
        let conflict=|c:&ToolCall| jobs.pending.iter().find(|j|j.url==url(c) ||
            file(c).zip(j.file.as_ref()).is_some_and(|(a,b)|a.eq_ignore_ascii_case(b)));
        if let Some(existing)=conflict(c) {
            rt.patch_at(idx,|s|{s.title="已有相关下载，未重复启动".into();s.status=StepState::Unconfirmed;});
            return format!("同一网址或目标已有下载 {}，请等待通知或用 fetch(task_id) 等待。",existing.id);
        }
        let count=range(calls,|c|allowed(c)&&conflict(c).is_none() && (c.name!="fetch"||!url(c).is_empty()))
            .max(1).min(3usize.saturating_sub(jobs.pending.len()));
        if count==0 {
            rt.patch_at(idx,|s|{s.title="下载并发已满".into();s.status=StepState::Unconfirmed;});
            return "已有 3 个后台下载。先做其他工作，或等待一个任务完成后再发起。".into();
        }
        for call in &calls[..count] {
            jobs.queue.push_back(Job::start(call.clone(),jobs.memory.clone(),timeout,jobs.cancel.clone(),(count>1).then_some(idx)));
        }
    }
    let mut job=jobs.queue.pop_front().unwrap();
    job.index=idx;
    jobs.wait(rt,&job,cancel,job.file.is_some());
    if job.worker.is_finished() || jobs.cancel.load(Ordering::Relaxed) {return job.finish(rt);}
    job.progress(rt);
    let reply=json!({"state":"downloading","task_id":job.id,"file":job.file,
        "note":"文件未就绪。可继续独立工作，完成后自动通知；需要该文件时仅传 task_id 调用 fetch 等待。"}).to_string();
    jobs.pending.push(job);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read,Write};
    use serde_json::json;
    fn fetch(url:&str,name:&str)->ToolCall{
        ToolCall{id:name.into(),name:"fetch".into(),args:json!({"name":name,"url":url})}
    }
    #[test]
    fn parallel_window_stops_at_conflicts_and_side_effects(){
        let a=fetch("https://a.test","a");
        let b=fetch("https://b.test","b");
        assert_eq!(range(&[a.clone(),b.clone()],|_|true),2);
        assert_eq!(range(&[a.clone(),b.clone()],|c|c.id=="a"),1);
        for c in [fetch("https://a.test","b"),fetch("https://b.test","A"),ToolCall{name:"run".into(),..b.clone()}] {
            assert_eq!(range(&[a.clone(),c,b.clone()],|_|true),1);
        }
    }
    #[test]
    fn slow_file_returns_control_notifies_once_and_cancels() {
        for mode in ["notify","wait","cancel"] {
            let server=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url=format!("http://{}/slow",server.local_addr().unwrap());
            let (tx,rx)=std::sync::mpsc::channel();
            let worker=std::thread::spawn(move||{
                let mut socket=server.accept().unwrap().0;
                let mut buf=[0;2048];
                socket.read(&mut buf).unwrap();
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc").unwrap();
                let _=rx.recv_timeout(Duration::from_secs(7));
                let _=socket.write_all(b"def");
            });
            let rt=Runtime::new();
            let cancel=Arc::new(AtomicBool::new(false));
            let mut jobs=Transfers::new(cancel.clone());
            let name=format!("bg-{mode}.txt");
            let dest=crate::host::path_in_work(&name).unwrap();
            let call=fetch(&url,&name);
            let text=execute(&rt,1,&[call],|_|true,&mut jobs,10,&cancel);
            let ticket:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(ticket["state"],"downloading");
            assert!(jobs.busy() && !dest.exists());
            let query=ToolCall{id:"wait".into(),name:"fetch".into(),args:json!({"task_id":ticket["task_id"]})};
            let mut messages=vec![];
            if mode=="cancel" {
                cancel.store(true,Ordering::Release);
                jobs.collect(&rt,&mut messages,&AtomicBool::new(false),true);
                assert!(messages[0]["content"].as_str().unwrap().contains("取消"));
                assert!(!dest.exists());
                drop(tx);
            } else {
                tx.send(()).unwrap();
                if mode=="wait" {
                    let answer=execute(&rt,2,&[query],|_|true,&mut jobs,10,&cancel);
                    assert!(answer.contains("SHA256"));
                } else {
                    jobs.collect(&rt,&mut messages,&cancel,true);
                    jobs.collect(&rt,&mut messages,&cancel,true);
                    assert_eq!(messages.len(),1);
                    assert!(messages[0]["content"].as_str().unwrap().contains("SHA256"));
                }
                assert_eq!(std::fs::read(&dest).unwrap(),b"abcdef");
                std::fs::remove_file(dest).unwrap();
            }
            assert!(!jobs.busy());
            worker.join().unwrap();
        }
    }

    #[test]
    #[ignore = "explicit live model opt-in; synthetic data, no tool execution"]
    fn selected_model_fetch_contract() {
        let path=std::env::var("QG_LIVE_MODEL_CONFIG").unwrap();
        let _route=crate::llm::route_scope();
        let cfg:crate::agent::AgentConfig=serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let m=cfg.active().unwrap();
        let specs=super::super::tool_specs();
        let fetch=specs.as_array().unwrap().iter().find(|s|s["function"]["name"]=="fetch").unwrap();
        let messages=[json!({"role":"user","content":"工具刚才返回下载仍在后台进行，编号 dl-fixture。现在所有工作依赖这个文件，调用一次工具等待它。不要重新下载，不要文字回答。"})];
        let (reply,_,_,_)=crate::llm::post_tools_stream(
            &m.protocol,&m.base_url,&m.model,&m.api_key,&messages,Some(&json!([fetch])),1024,
            &m.reasoning_effort,Instant::now()+Duration::from_secs(50),Duration::from_secs(30),
            &crate::token_trace::Wire::new(),&Arc::new(AtomicBool::new(false)),|_,_|{},None::<fn()>)
            .unwrap_or_else(|_|panic!("model transport unavailable"));
        assert_eq!(reply.calls.len(),1);
        assert_eq!(reply.calls[0].name,"fetch");
        assert_eq!(reply.calls[0].args,json!({"task_id":"dl-fixture"}));
    }

    #[test]
    fn concurrent_downloads_return_in_call_order(){
        let server=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url=format!("http://{}",server.local_addr().unwrap());
        let worker=std::thread::spawn(move||{
            let mut sockets=[server.accept().unwrap().0,server.accept().unwrap().0];
            for stream in sockets.iter_mut().rev() {
                let mut bytes=[0;2048];
                let n=stream.read(&mut bytes).unwrap();
                let response=if String::from_utf8_lossy(&bytes[..n]).contains("/first") {"one"} else {"two"};
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{response}").unwrap();
            }
        });
        let calls=[fetch(&format!("{url}/first"),"parallel-one.txt"),fetch(&format!("{url}/second"),"parallel-two.txt")];
        let rt=Runtime::new();
        let mut mem=Transfers::default();

        for i in 0..2 {
            let text=execute(&rt,0,&calls[i..],|_|true,&mut mem,4,&AtomicBool::new(false));
            let name=calls[i].args["name"].as_str().unwrap();
            assert!(text.contains(name),"{text}");
            let file=crate::host::path_in_work(name).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(),["one","two"][i]);
            std::fs::remove_file(file).unwrap();
        }
        worker.join().unwrap();
    }
}
