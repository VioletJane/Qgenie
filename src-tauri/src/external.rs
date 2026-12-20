//! Narrow device-only entry shared by ctl and MCP. No model or chat state.
use super::*;
use runner::Device;
use serde_json::{json, Value};
use std::{sync::{LazyLock, atomic::AtomicU64, mpsc}, time::{Instant, Duration}};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target { key: String, serial: String }

fn select(online: &[(Target,String)], requested:&str, bound:Option<&Target>) -> Result<Target,String> {
    if requested.is_empty() {
        if let Some(t) = bound {
            return online.iter().any(|(v,_)|v==t).then(||t.clone())
                .ok_or_else(|| "原设备已断开或绑定已变化，请明确重新选择设备".into());
        }
    }
    let mut matches = online.iter().filter(|(v, name)| requested.is_empty()
        || v.serial==requested || v.key==requested || name==requested);
    match (matches.next(),matches.next()) {
        (Some((t,_)),None)=>Ok(t.clone()),
        (None,_)=>Err("未找到在线设备，请先列出设备".into()),
        _=>Err("有多台匹配设备，请用 -s 或 serial 指定唯一设备".into()),
    }
}

struct Session {
    target: Target,
    allowed_until: Option<Instant>,
    active: Option<Arc<AtomicBool>>,
    seen: Instant,
}
static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);
static ASK: Mutex<Option<(u64,mpsc::Sender<bool>)>> = Mutex::new(None);

pub fn takeover(serial:&str) {
    for s in SESSIONS.lock().unwrap().values_mut().filter(|s|s.target.serial==serial) {
        s.allowed_until=None;
        if let Some(flag)=&s.active { flag.store(true,Ordering::Release); }
    }
}

/// 撤销所有外部会话授权，保留主 Agent 和设备连接。
#[cfg_attr(feature="desktop", tauri::command)]
pub fn external_revoke_all() -> usize {
    let mut n = 0;
    let mut sessions = SESSIONS.lock().unwrap();
    for s in sessions.values_mut() {
        s.allowed_until = None;
        if let Some(flag) = &s.active {
            flag.store(true, Ordering::Release);
            n += 1;
        }
    }
    n
}

#[cfg_attr(feature="desktop", tauri::command)]
pub fn external_reply(id:u64, allow:bool) -> bool {
    let mut slot=ASK.lock().unwrap();
    if slot.as_ref().is_some_and(|(n,_)|*n==id) {
        return slot.take().unwrap().1.send(allow).is_ok();
    }
    false
}

struct Operation<'a> {
    app:&'a AppHandle,
    session:String,
    source:&'a str,
    peer:&'a str,
    target:Target,
    id:u64,
    cancel:Arc<AtomicBool>,
}
impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let remaining = {
            let mut sessions=SESSIONS.lock().unwrap();
            let s=sessions.get_mut(&self.session).unwrap();
            s.active=None;
            s.allowed_until.map(|t|t.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(0)
        };
        self.event("end",json!({"remaining":remaining}));
    }
}
impl Operation<'_> {
    fn event(&self, phase:&str, action:Value) {
        emit_both(self.app,"external-device",json!({"phase":phase,"id":self.id,
            "source":self.source,"serial":self.target.serial,"key":self.target.key,"action":action}));
    }
    fn check(&self)->Result<(),String>{
        if self.cancel.load(Ordering::Acquire) {Err("用户已接管设备".into())} else {Ok(())}
    }
    #[cfg(not(feature="desktop"))]
    fn approve(&self, _:Option<&str>)->Result<(),String>{
        Err("外部控制需要桌面确认，当前为无界面服务".into())
    }
    #[cfg(feature="desktop")]
    fn approve(&self, detail:Option<&str>)->Result<(),String>{
        self.check()?;
        if detail.is_none() && SESSIONS.lock().unwrap()[&self.session].allowed_until.is_some_and(|t| t>Instant::now()) {
            return Ok(());
        }
        let win=self.app.get_webview_window("main").filter(|w|w.is_visible().unwrap_or(false))
            .ok_or("需要在 Qgenie 桌面端确认，本次未执行")?;
        let (tx,rx)=mpsc::channel();
        {
            let mut ask=ASK.lock().unwrap();
            if ask.is_some(){return Err("其他外部操作正在等待确认".into());}
            *ask=Some((self.id,tx));
        }
        let payload=json!({"id":self.id,"peer":self.peer,"source":self.source,"device":self.target.key,
            "serial":self.target.serial,"detail":detail});
        let sent=win.emit("external-request",payload).is_ok();
        let deadline=Instant::now()+Duration::from_secs(30);
        let mut allowed=false;
        while sent && Instant::now()<deadline && self.check().is_ok(){
            if let Ok(ok)=rx.recv_timeout(Duration::from_millis(100)){allowed=ok;break;}
        }
        external_reply(self.id,false);
        self.check()?;
        if !allowed {return Err("外部操作未获确认或已超时，本次未执行".into());}
        checked_device(&self.app.state::<AppState>(),&self.target.key,&self.target.serial)?;
        if detail.is_none(){
            let mut sessions=SESSIONS.lock().unwrap();
            self.check()?;
            sessions.get_mut(&self.session).unwrap().allowed_until=Some(Instant::now()+Duration::from_secs(300));
        }
        Ok(())
    }
}

fn policy(cmd:&str)->Result<bool,String>{
    match cmd {
        "external_capabilities"|"list_devices"|"list_avds"|"debug_activity"|"debug_crash"|"debug_logs"|
        "ui_tree"|"ui_find"|"ctl_shot"|"ctl_wait"=>Ok(false),
        "ctl_tap"|"ctl_swipe"|"ctl_type"|"ctl_open"|"device_action"|"device_screen_power"|
        "ctl_shell"|"ctl_install"=>Ok(true),
        _=>Err("外部连接不支持该操作".into()),
    }
}

pub fn dispatch(app:&AppHandle,source:&str,peer:&str,cmd:&str,mut a:Value)->Result<Value,String>{
    let write=policy(cmd)?;
    if cmd=="external_capabilities" { let cfg=crate::webui::load_config(); return Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": ["ctl", "mcp"],
        "read": ["list_devices", "debug_activity", "ui_tree", "ui_find", "ctl_wait", "ctl_shot", "debug_logs", "debug_crash"],
        "write": ["ctl_tap", "ctl_swipe", "ctl_type", "ctl_open", "device_action", "device_screen_power", "ctl_shell", "ctl_install"],
        "requires_approval": ["ctl_tap", "ctl_swipe", "ctl_type", "ctl_open", "device_action", "device_screen_power", "ctl_shell", "ctl_install"],
        "session": "Use a stable session value and an explicit serial when multiple devices are online",
        "enabled": cfg.external_enabled,
        "allow_shell": cfg.external_allow_shell,
        "allow_install": cfg.external_allow_install
    })); }
    let access = crate::webui::load_config();
    if !access.external_enabled {
        return Err("外部 Agent 接入已关闭，请在「设置 → 网络与远程」中重新开启".into());
    }
    if cmd == "ctl_shell" && !access.external_allow_shell {
        return Err("外部 Shell 权限已关闭，请在设置中明确开启".into());
    }
    if cmd == "ctl_install" && !access.external_allow_install {
        return Err("外部安装 APK 权限已关闭，请在设置中明确开启".into());
    }
    if !a.is_object(){return Err("参数需要是对象".into());}
    if matches!(cmd,"list_devices"|"list_avds"){return dispatch_web_rpc(app,cmd,json!({}));}
    let tag=match &a["session"] {
        Value::Null=>"",
        Value::String(s) if s.len()<=64 && s.bytes().all(|c|c.is_ascii_alphanumeric()||b"._-".contains(&c))=>s,
        _=>return Err("会话标识无效".into()),
    };
    let named = !tag.is_empty();
    let session=format!("{source}/{peer}/{tag}");
    let requested=match &a["serial"] {
        Value::Null=>"",
        Value::String(s)=>s.trim(),
        _=>return Err("设备标识无效".into()),
    };
    let st=app.state::<AppState>();
    let sdk=st.sdk.lock().unwrap().clone().ok_or("未找到 Android SDK")?;
    let online:Vec<_>=avd::list_devices(&sdk)?.into_iter().filter(|d|d.state=="device").map(|d|{
        let key=if d.session_key.is_empty(){d.avd.clone()}else{d.session_key};
        (Target{key,serial:d.serial},d.avd)
    }).collect();
    let cancel=Arc::new(AtomicBool::new(false));
    let target={
        let mut sessions=SESSIONS.lock().unwrap();
        sessions.retain(|_,s|s.active.is_some() || s.seen.elapsed()<Duration::from_secs(1800));
        let prev=sessions.get(&session);
        if requested.is_empty() && !named && online.len()>1 {
            return Err("多台设备在线，请明确指定 -s 或 serial".into());
        }
        let t=match select(&online,requested,prev.map(|s|&s.target)){
            Ok(t)=>t,
            Err(e)=>{
                if let Some(s)=sessions.get_mut(&session){s.allowed_until=None;}
                return Err(e);
            }
        };
        if prev.is_some_and(|s|s.active.is_some()) {return Err("此会话的上一项操作尚未结束".into());}
        if prev.is_none() && sessions.len()>=128 {return Err("外部会话已满，请复用会话".into());}
        let s=sessions.entry(session.clone()).or_insert_with(||Session{target:t.clone(),allowed_until:None,active:None,seen:Instant::now()});
        s.seen=Instant::now();
        if s.target!=t {s.target=t.clone();s.allowed_until=None;}
        if write || cmd=="ctl_wait" { s.active=Some(cancel.clone()); }
        t
    };
    let serial=target.serial.clone();
    a["serial"]=json!(serial);
    let dev=RealDevice{adb:sdk.adb, sdk_root:sdk.root,serial:serial.clone(),streams:st.streams.clone()};
    if !write && cmd!="ctl_wait" {
        if cmd=="ctl_shot" {
            let path=a["path"].as_str().filter(|p|!p.is_empty());
            if path.is_some() && (peer!="local" || source!="CLI") {return Err("远程截图仅允许保存到 Qgenie 缓存，请省略 path".into());}
            return ctl_shot_impl(&st,&serial,path.map(str::to_owned));
        }
        return dispatch_web_rpc(app,cmd,a);
    }
    let op=Operation{app,session,source,peer,target,id:NEXT.fetch_add(1,Ordering::Relaxed),cancel};
    if cmd=="ctl_wait" {
        let text=a["text"].as_str().filter(|v|!v.trim().is_empty()).ok_or("需要等待的文本")?;
        op.event("start",json!({"action":"wait","phase":"begin"}));
        let out=runner::wait::poll(&dev,"text",text,None,Duration::from_secs(10),&op.cancel);
        op.check()?;
        return Ok(json!({"matched":matches!(out.status,runner::StepState::Done),"message":out.message}));
    }
    if scrcpy::is_readonly(){return Err("只读模式下禁止外部操作".into());}
    let arb=&plugin_agent::ARBITER;
    if arb.idle_status(&serial)["busy"]==true {return Err("用户或其他任务正在使用设备，请稍后重试".into());}
    let detail=match cmd {
        "ctl_shell"=>{
            let line=a["cmd"].as_str().ok_or("缺少命令")?;
            debug::check_shell_safety(line)?;
            Some(format!("执行设备 Shell\n{line}"))
        }
        "ctl_install"=>{
            let path=a["path"].as_str().ok_or("缺少 APK 路径")?;
            if !path.to_ascii_lowercase().ends_with(".apk") || !std::path::Path::new(path).is_absolute(){return Err("需要本机 APK 绝对路径".into());}
            Some(format!("安装 APK\n{path}"))
        }
        "device_action" if a["action"]!="key"=>return Err("仅支持按键".into()),
        _=>None,
    };
    op.approve(detail.as_deref())?;
    if scrcpy::is_readonly(){return Err("设备已切换到只读模式".into());}
    if arb.idle_status(&serial)["user_active"]==true {return Err("用户正在操作设备，本次未执行".into());}
    let lease=arb.reserve_external(&serial)?;
    let check=||{
        op.check()?;
        if !lease.current(){return Err("主任务已接管设备".into());}
        Ok(())
    };
    check()?;
    op.event("start",Value::Null);
    match cmd {
        "ctl_tap"|"ctl_swipe"=>pointer(&op,&dev,cmd,&a,check),
        "ctl_type"=>{
            let text=a["text"].as_str().filter(|t|!t.is_empty()).ok_or("缺少文本")?;
            if text.len()>16384 {return Err("输入内容过长".into());}
            check()?;
            ctl_type_impl(&st,&serial,text)
        }
        "ctl_open"=>{
            let t=a["target"].as_str().ok_or("需要应用或链接")?;
            if t.contains('/') && !t.contains("://") {
                if !t.bytes().all(|b|b.is_ascii_alphanumeric()||b"._/$".contains(&b)){return Err("组件名无效".into());}
                let (code,msg)=dev.device_shell(&format!("am start -n {}",debug::shell_quote(t)),false)?;
                if code!=0 || msg.contains("Error:"){return Err(msg);}
            } else {dev.open_app(t)?;}
            Ok(json!({"ok":true,"target":t}))
        }
        "device_action"=>{
            let key=a["arg"].as_str().ok_or("缺少按键")?;
            if key.is_empty() || !key.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'){return Err("按键无效".into());}
            dev.key(key)?;
            Ok(json!({"ok":true}))
        }
        "device_screen_power"=>{
            let id=st.streams.lock().unwrap().get(&serial).filter(|s|s.owner==op.target.key).map(|s|s.id).ok_or("请先连接投屏")?;
            crate::bridge::async_runtime::block_on(device_screen_power(st,serial,id,a["on"].as_bool().ok_or("缺少 on")?))?;
            Ok(json!({"ok":true}))
        }
        "ctl_install"=>ctl_install_impl(&st,&serial,a["path"].as_str().unwrap()),
        "ctl_shell"=>{
            let (code,text)=dev.shell_with_timeout(a["cmd"].as_str().unwrap(),false,25)?;
            if code!=0 {return Err(format!("设备命令退出码 {code}：{text}"));}
            Ok(json!(text))
        }
        _=>Err("不支持的操作".into()),
    }
}

fn target(s:&ui::UiSnapshot, text:&str)->Result<(i32,i32),String>{
    let needle=text.trim().to_lowercase();
    if s.stale || needle.is_empty(){return Err("需要有效页面和控件名称".into());}
    for exact in [true,false]{
        let count=s.nodes.iter().filter(|n|[&n.t,&n.d,&n.id].iter().any(|v|{
            let value=v.to_lowercase();
            if exact { value==needle }else{value.contains(&needle)}
        })).take(2).count();
        if count>1 {return Err("匹配多个控件，请指定唯一资源 ID 或重新读屏".into());}
        if count==1 {break;}
    }
    let hit=s.find_target(&needle).ok_or("没有匹配控件，请重新读屏")?;
    if hit.matched.dis || hit.target.dis {return Err("控件已禁用".into());}
    Ok(hit.target.center())
}

fn pointer(op:&Operation,dev:&RealDevice,cmd:&str,a:&Value,check:impl Fn()->Result<(),String>)->Result<Value,String>{
    use runner::click;
    let swipe=cmd=="ctl_swipe";
    let activity=dev.current_activity()?;
    let (w,h)=dev.screen_size()?;
    let valid=|(x,y):(i32,i32)|{
        if x<0 || y<0 || x>=i32::from(w) || y>=i32::from(h){Err("坐标超出屏幕范围")}else{Ok((x,y))}
    };
    let read=||{
        let budget=ui::Budget::new(&op.cancel);
        ui::fetch_within(&dev.adb,&dev.serial,true,budget)
            .or_else(|_|ui::dump_within(&dev.adb,&dev.serial,budget))
            .and_then(|s|if s.stale{Err("页面已失效，请重新读屏".into())}else{Ok(s)})
    };
    let first=read()?;
    if first.nodes.is_empty(){return Err("控件树为空，无法复核目标".into());}
    let text=a["text"].as_str();
    let (x,y)=valid(if swipe {
        (arg_req(a,"x1","")?,arg_req(a,"y1","")?)
    }else if let Some(t)=text{
        if !a["x"].is_null() || !a["y"].is_null(){return Err("请只提供文字或坐标".into());}
        target(&first,t)?
    }else{(arg_req(a,"x","")?,arg_req(a,"y","")?)})?;
    let before=into_screen(first)?;
    let end=if swipe{valid((arg_req(a,"x2","")?,arg_req(a,"y2","")?))?}else{(x,y)};
    let ms=a["ms"].as_u64().unwrap_or(300).clamp(40,5000);
    let action=if !swipe{"tap"}else if end==(x,y){"long_press"}else{"swipe"};
    if let Some(label)=click::consent_at(&before.nodes,(x,y)).or_else(|| click::consent_at(&before.nodes,end)){
        op.approve(Some(&format!("确认操作「{label}」")))?;
    }
    check()?;
    let fresh=read()?;
    if let Some(t)=text {
        if target(&fresh,t)?!=(x,y) {return Err("控件已移动，请重新读屏".into());}
    }
    let now=into_screen(fresh)?;
    for pt in [(x,y),end] {
        if click::point_targets(&before.nodes,pt)!=click::point_targets(&now.nodes,pt)
          || click::consent_at(&before.nodes,pt)!=click::consent_at(&now.nodes,pt){
            return Err("目标已变化，请重新读屏".into());
        }
    }
    click::ensure_activity(dev,&activity)?;
    check()?;
    let path=[x as i64,y as i64,end.0 as i64,end.1 as i64];
    let mut fx=json!({"action":action,"x":x,"y":y,"shape":"point","phase":"execute"});
    if swipe {fx["path"]=json!(path);fx["duration"]=json!(ms);}
    if swipe {fx["phase"]=json!("prepare");}
    op.event("action",fx);
    check()?;
    if swipe {runner::gesture::line(dev,path,ms)?;} else { dev.tap(x,y)?; }
    // The action is already sent. A failed observation must not trigger a replay.
    let mut result=json!({"executed":true,"ok":true,"x":x,"y":y,"target":text,"page_changed":null});
    if swipe {result["from"]=json!([x,y]);result["to"]=json!(end);result["ms"]=json!(ms);}
    std::thread::sleep(Duration::from_millis(180));
    if check().is_ok(){
        if let Ok(after)=dev.activity_within(ui::Budget::new(&op.cancel).cap(1200)){
            if !after.is_empty(){
                if activity!=after {result["page_changed"]=json!(true);}
                else if let Ok(sc)=dev.screen(true,ui::Budget::new(&op.cancel).cap(900)){
                    if !sc.stale && !sc.nodes.is_empty() {result["page_changed"]=json!(runner::content_fingerprint(&now.nodes)!=runner::content_fingerprint(&sc.nodes));}
                }
                result["activity"]=json!(after);
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binding_never_follows_another_device() {
        let one=Target{key:"one".into(),serial:"s1".into()};
        let two=Target{key:"two".into(),serial:"s2".into()};
        let all=vec![(one.clone(),"A".into()),(two.clone(),"B".into())];
        assert!(select(&all,"",None).is_err());
        assert_eq!(select(&all,"B",None).unwrap(),two);
        assert_eq!(select(&all,"",Some(&one)).unwrap(),one);
        assert!(select(&all[1..],"",Some(&one)).is_err());
        let reused=Target{key:"other".into(),serial:one.serial.clone()};
        assert!(select(&[(reused,"C".into())],"",Some(&one)).is_err());
    }
    #[test]
    fn user_takeover_revokes_only_the_selected_device() {
        let key = "external-test";
        let cancel = Arc::new(AtomicBool::new(false));
        SESSIONS.lock().unwrap().insert(key.into(),Session {
            target:Target{key:key.into(),serial:key.into()},
            allowed_until:Some(Instant::now()+Duration::from_secs(60)),
            active:Some(cancel.clone()),seen:Instant::now(),
        });
        takeover("other");
        assert!(!cancel.load(Ordering::Acquire));
        takeover(key);
        assert!(cancel.load(Ordering::Acquire));
        assert!(SESSIONS.lock().unwrap().remove(key).unwrap().allowed_until.is_none());
    }

    #[test]
    fn limited_surface_and_unique_target(){
        for cmd in ["agent_run","webui_save","skill_export_custom","adb_shell","plugin_rt_call","quit_app"]{
            assert!(policy(cmd).is_err());
        }
        assert!(policy("ctl_install").unwrap());
        assert!(!policy("ui_tree").unwrap());
        let s=ui::decode_snapshot("mock",1,0.,r#"{"ok":true,"nodes":[
            {"t":"打开","id":"a","clk":true,"b":[0,0,20,20]},
            {"t":"打开","id":"b","clk":true,"b":[20,0,40,20]}
        ]}"#).unwrap();
        assert!(target(&s,"打开").is_err());
        assert_eq!(target(&s,"b").unwrap(),(30,10));
    }
}

