use super::*;
use serde_json::{json, Value};

pub fn spec() -> Value {
    json!({"type":"function","function":{"name":"gesture","description":"长按、按住拖动、直接滑动、滑块或缩放。起点用控件或 from，终点用 to 或 offset。绝对坐标需紧跟 screen(image=true)，单位为原图像素。","parameters":{"type":"object","additionalProperties":false,"required":["action"],"properties":{
    "action":{"type":"string","enum":["long_press","drag","swipe","set_progress","pinch"]},
    "id":{"type":"integer"},"to":{"anyOf":[{"type":"integer","minimum":1},{"type":"array","items":{"type":"integer"},"minItems":2,"maxItems":2}],"description":"目标控件编号或屏幕坐标 [x,y]"},"from":{"type":"array","items":{"type":"integer"},"minItems":2,"maxItems":2,"description":"自由手势起点 [x,y]，省略则使用控件中心"},
    "offset":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"integer"},"description":"相对起点位移 [dx,dy]"},
    "path":{"type":"array","minItems":1,"maxItems":12,"items":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"integer"}},"description":"中间点，需投屏控制"},
    "hold_ms":{"type":"integer","minimum":100,"maximum":2000,"description":"拖前按住或长按时长"},
    "image":{"type":"boolean","description":"附操作后局部图，仅用于观察"},
    "direction":{"type":"string","enum":["up","down","left","right"]},
    "value":{"type":"integer","description":"滑块 0–100，缩放 25–400（100 为原大小），滑动距离 10–90% 默认 60"},
    "duration_ms":{"type":"integer","minimum":100,"maximum":2000,"description":"拖动或滑动时长"}
    }}}})
}
pub fn validate(a: &Value) -> Result<(), String> {
    let op = a["action"].as_str().unwrap_or("");
    for field in ["duration_ms","hold_ms"] {
        if a.get(field).is_some() && !a[field].as_u64().is_some_and(|v|(100..=2000).contains(&v)){
            return Err("手势时长限 100–2000 毫秒".into());
        }
    }
    let v = a["value"].as_i64().unwrap_or(-1);
    let has=|k:&str|a.get(k).is_some();
    let motion=matches!(op,"swipe"|"drag");
    if has("from") && (["id","label","description","resource_id","near"].iter().any(|k|has(k)) || !motion&&op!="long_press"){
        return Err("from 不能和控件定位混用，仅限滑动、拖动、长按".into());
    }
    for key in ["from","to","offset"] {
        if has(key) && !(key=="to" && a[key].as_u64().is_some_and(|id|id>0)){point(&a[key])?;}
    }
    if let Some(points)=a["path"].as_array(){
        if !(1..=12).contains(&points.len()){return Err("中间点限 1–12 个".into());}
        for p in points{point(p)?;}
    }
    if (has("to") as u8+has("direction") as u8+has("offset") as u8)!=motion as u8 ||
       has("direction")&&(op!="swipe"||has("from")) || !motion&&(has("path")||has("duration_ms")) ||
       has("hold_ms")&&!matches!(op,"drag"|"long_press") || op=="swipe"&&has("value")&&!has("direction"){
        return Err("拖动或滑动请选择 to、offset 或控件滑动 direction 之一，检查时长与距离".into());
    }
    if has("image")&&matches!(op,"pinch"|"set_progress"){return Err("缩放或设值后请用 screen 查看".into());}
    match op {
        "set_progress" if !(0..=100).contains(&v) => Err("滑块需要 value 0–100".into()),
        "pinch" if !(25..=400).contains(&v) || v == 100 => {
            Err("缩放需要 value 25–400 且不能等于 100".into())
        }
        "swipe" if a.get("value").is_some() && !(10..=90).contains(&v) => {
            Err("滑动距离为 10–90%".into())
        }
        "drag" | "long_press" if a.get("value").is_some() => Err("此手势不需要 value".into()),
        _ => Ok(()),
    }
}

fn swipe_path(rect: (i64, i64, i64, i64), dir: &str, pct: i64) -> Result<[i64;4], String> {
    let (l, t, r, b) = rect;
    let x = (l + r) / 2;
    let y = (t + b) / 2;
    let dx = (r - l) * pct / 200;
    let dy = (b - t) * pct / 200;
    let (u, v) = match dir {
        "left" => (-dx, 0),
        "right" => (dx, 0),
        "up" => (0, -dy),
        "down" => (0, dy),
        _ => return Err("无效方向".into()),
    };
    if (u == 0 && v == 0) || l < 0 || t < 0 {
        return Err("控件未完整显示或太小".into());
    }
    Ok([x-u, y-v, x+u, y+v])
}
pub(crate) fn line(dev: &dyn Device, [x,y,u,v]: [i64;4], ms: u64) -> Result<(), String> {
    shell(dev,format!("input swipe {x} {y} {u} {v} {ms}"))
}

fn shell(dev: &dyn Device, cmd: String) -> Result<(), String> {
    let (code, text) = dev.device_shell(&cmd, false)?;
    if code != 0 {
        return Err(format!(
            "手势执行失败（{code}）{}",
            text.chars().take(160).collect::<String>()
        ));
    }
    Ok(())
}

pub fn absolute(a:&Value)->bool{
    a.get("from").is_some() || a["to"].is_array() || a.get("path").is_some()
}
fn point(v:&Value)->Result<[i64;2],String>{
    let p:[i64;2]=serde_json::from_value(v.clone()).map_err(|_|"坐标需要两个整数 [x,y]")?;
    if p.iter().any(|x|x.unsigned_abs()>65535){return Err("坐标超出范围".into());}
    Ok(p)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn motion(
    rt:&Runtime,dev:&dyn Device,round:usize,a:&Value,item:Option<&ScreenItem>,before:Option<&Screen>,
    items:&[ScreenItem],shot:Option<Shot>,goal:&str,auto:usize,timeout:u64,cancel:&Arc<AtomicBool>,
    activity:&mut String,after:&mut Option<Screen>,vision:bool,image:&mut Option<Vec<u8>>
)->(String,Option<String>){
    let op=a["action"].as_str().unwrap_or("");
    let action=match op{"drag"=>"拖动","swipe"=>"滑动",_=>"长按"};
    let index=rt.push_indexed(Step::new(round,StepKind::Act,action));
    let started=std::time::Instant::now();
    let mut stop=None;
    let mut mark=None;
    let sent=(||->Result<_,String>{
        validate(a)?;
        let abs=absolute(a);
        if abs{shot_ticket_check(&shot,0,0).map_err(|e|format!("{e}，请先 screen(image=true)"))?;}
        let current=dev.current_activity()?;
        if current.is_empty()||!activity.is_empty()&&*activity!=current{return Err("手势页面变化，请重新读屏".into());}
        let fresh=perception::fresh(dev,Budget::new(cancel)).ok();
        let nodes=fresh.as_ref().map(|s|s.nodes.as_slice()).unwrap_or_default();
        let resolve=|it:&ScreenItem|{
            if it.password{return Err("不能在密码框执行手势".into());}
            click::resolve_control(it,before.ok_or("需要新屏幕")?,fresh.as_ref().ok_or("无法复核控件")?)
        };
        let control=item.map(resolve).transpose()?;
        let mut start=if let Some(ref c)=control{[c.x as i64,c.y as i64]}else{point(&a["from"])?};
        let dest=a["to"].as_u64().map(|id|items.iter().find(|it|it.id as u64==id).ok_or("目标编号已失效")).transpose()?;
        let end=if op=="long_press"{start}
            else if let Some(it)=dest{let d=resolve(it)?;[d.x as i64,d.y as i64]}
            else if let Some(dir)=a["direction"].as_str(){
                let rect=click::raw_bounds(&nodes[control.as_ref().ok_or("需要滑动控件")?.ix]).ok_or("缺少控件边界")?;
                let [x,y,u,v]=swipe_path(rect,dir,a["value"].as_i64().unwrap_or(60))?;
                start=[x,y];[u,v]
            }else if a["offset"].is_array(){
                let [dx,dy]=point(&a["offset"])?;[start[0]+dx,start[1]+dy]
            }else{point(&a["to"])?};
        if start==end&&op!="long_press"&&a.get("path").is_none(){return Err("手势起止点重合".into());}
        let mut points=vec![start];
        if let Some(path)=a["path"].as_array(){for p in path{points.push(point(p)?);}}
        points.push(end);
        let mut title=format!("{action} {start:?} → {end:?}");
        for it in item.into_iter().chain(dest){title.push_str(&format!("「{}」",it.label));}
        for &[x,y] in &points{
            if abs{shot_ticket_check(&shot,x,y)?;}
            if let Some(label)=click::consent_at(nodes,(x as i32,y as i32)){title.push_str(&label);}
            if nodes.iter().any(|n|n.get("pwd").is_some()&&click::raw_bounds(n).is_some_and(|(l,t,r,b)|(l..r).contains(&x)&&(t..b).contains(&y))){
                return Err("不能在密码框执行手势".into());
            }
        }
        rt.patch_at(index,|s|s.title=title.clone());
        let mut model=ModelAction::act("gesture");model.reason=title.clone();
        let target=Target{label:title.clone(),checkable:true,password:false};
        if let Err(e)=gate(rt,dev,round,&model,Some(&target),goal,auto,timeout,cancel){stop=Some(e.clone());return Err(e);}
        let pre=dev.screenshot(Budget::new(cancel))?;
        let size=png_size(&pre).ok_or("无法确认屏幕尺寸")?;
        if points.iter().any(|&[x,y]|x<0||y<0||x>=size.0 as i64||y>=size.1 as i64){return Err("手势超出屏幕".into());}
        if abs{
            shot_ticket_check(&shot,0,0)?;
            let ticket=shot.as_ref().unwrap();
            if size!=(ticket.w,ticket.h){return Err("尺寸变化，请重新截图".into());}
            if let (Some(old),Some(_))=(before,&fresh){
                if points.iter().any(|&[x,y]|{
                    let p=(x as i32,y as i32);
                    click::point_targets(&old.nodes,p)!=click::point_targets(nodes,p)
                }){return Err("目标位置发生变化，请重新截图".into());}
            }else if ticket.visual!=Some(click::image_id(&pre)){return Err("画面已变化，请重新截图".into());}
        }
        if approval_required(&model,Some(&target),goal,auto)&&fresh.is_some(){
            let check=perception::fresh(dev,Budget::new(cancel))?;
            if tree_fingerprint(&check.nodes)!=tree_fingerprint(nodes){return Err("审批后界面变化，请重新定位".into());}
        }
        click::ensure_activity(dev,&current)?;
        flow::check_device(rt)?;
        if cancel.load(Ordering::Relaxed){return Err("已取消".into());}
        let duration=a["duration_ms"].as_u64().unwrap_or(if op=="drag"{650}else{320});
        let hold=a["hold_ms"].as_u64().unwrap_or(match op{"drag"=>550,"long_press"=>700,_=>0});
        let path=[start[0],start[1],end[0],end[1]];
        let mut event=ActEvent::at("gesture",start[0] as i32,start[1] as i32,None,&title);
        event.action=Some(op.into());event.path=Some(path);
        event.duration=Some(if op=="long_press"{hold}else{hold+duration});
        event.phase=Some("prepare");emit_act(rt,&event);mark=Some(event);
        let mut done=false;
        if op=="long_press"&&a.get("hold_ms").is_none(){
            if let Some(ctrl)=control.filter(|c|c.seq!=0){
                let (ok,why)=dev.act(ctrl.seq,"click",ctrl.ix,json!({"long":true}))?;
                if !ok&&why!="no-node-action"{return Err(why);}
                done=ok;
            }
        }
        if !done&&!dev.trace_touch(&points,size,hold,if op=="long_press"{0}else{duration},cancel)?{
            if points.len()>2||op=="drag"&&a.get("hold_ms").is_some(){return Err("自定义路径或拖前按住时长需要投屏控制通道".into());}
            let verb=if op=="drag"{"draganddrop"}else{"swipe"};
            let ms=if op=="long_press"{hold}else{duration};
            let [x,y,u,v]=path;
            shell(dev,format!("input {verb} {x} {y} {u} {v} {ms}"))?;
        }
        Ok((tree_fingerprint(nodes),title,pre,path,current))
    })();
    rt.patch_at(index,|s|{
        s.ms=Some(started.elapsed().as_millis() as u64);
        s.status=if sent.is_ok(){StepState::Done}else if stop.is_some(){StepState::Rejected}else{StepState::Failed};
        if let Err(e)=&sent{s.detail.insert("原因".into(),json_str(e));}
    });
    if let Some(mut event)=mark{
        event.phase=if sent.is_ok(){None}else{Some("cancel")};emit_act(rt,&event);
    }
    let (fp,title,pre,path,current)=match sent{Ok(v)=>v,Err(e)=>return(e,stop)};
    let early=dev.screenshot(Budget::new(cancel)).ok().filter(|_|dev.current_activity().as_deref()==Ok(current.as_str()));
    let (changed,msg)=settle_action_obs(rt,dev,round,activity,fp,&title,after);
    let visual=early.and_then(|png|marks::difference(&pre,&png,path,vision&&a["image"]==true));
    let Some((percent,crop,hint))=visual else{return(format!("{msg} 局部画面无法比较。"),None)};
    let mut note=format!("松手后路径区域约 {percent}% 像素变化");
    if hint {note.push_str("，屏幕下部有局部变化，可能是短时提示，需核实");}
    if let Some(png)=crop.filter(|_|*activity==current){
        *image=Some(png);note.push_str("，附即时局部图（仅观察）");
    }
    let mut msg=msg;
    rt.patch_last(|s|{
        if !changed&&percent>0{
            s.title="画面局部变化，效果未确认".into();
            msg=msg.replace("未观察到界面变化","控件树未确认变化");
        }
        s.detail.insert("局部画面".into(),json_str(&note));
    });
    (format!("{msg} {note}。{}",if !changed{"画面差异可能来自动画，未确认操作效果。"}else{""}),None)
}

pub fn horizontal(dev: &dyn Device, dir: &str, cancel: &AtomicBool) -> Result<(), String> {
    screen_swipe(dev, if dir=="left" {"right"} else {"left"}, 45, cancel, || Ok(())).map(|_| ())
}

pub(crate) fn screen_swipe(dev:&dyn Device, dir:&str, pct:i64, cancel:&AtomicBool,
    check:impl FnOnce()->Result<(),String>) -> Result<[i64;4],String> {
    if !(10..=90).contains(&pct) {return Err("滑动距离为 10–90%".into());}
    let png = dev.screenshot(Budget::new(cancel))?;
    let (w,h) = png_size(&png).ok_or("无法确定当前屏幕尺寸")?;
    let path = swipe_path((0,0,w.into(),h.into()),dir,pct)?;
    check()?;
    if cancel.load(Ordering::Relaxed) {return Err("已取消".into());}
    line(dev,path,300)?;
    Ok(path)
}
#[allow(clippy::too_many_arguments)]
pub fn execute(
    rt: &Runtime,
    dev: &dyn Device,
    round: usize,
    item: &ScreenItem,
    before: &Screen,
    a: &Value,
    goal: &str,
    auto: usize,
    timeout: u64,
    cancel: &Arc<AtomicBool>,
    activity: &mut String,
    after: &mut Option<Screen>,
) -> (String, Option<String>) {
    let op = a["action"].as_str().unwrap_or("");
    let value = a["value"].as_i64().unwrap_or(60);
    let text = match op {
        "pinch" => format!("缩放至 {value}%"),
        _ => format!("调整至 {value}%"),
    };
    let title = format!("「{}」{text}", item.label);
    let index = rt.push_indexed(Step::new(round, StepKind::Act, &title));
    let started = std::time::Instant::now();
    let mut stop = None;
    let mut mark = None;
    let sent = (|| -> Result<u64, String> {
        if item.password{return Err("不能在密码框执行手势".into());}
        let mut action = ModelAction::act("gesture");
        action.reason = title.clone();
        let target = Target {
            label: title.clone(),
            checkable: true,
            password: false,
        };
        let current = dev.current_activity()?;
        if current.is_empty() {
            return Err("无法确认手势所在页面".into());
        }
        if !activity.is_empty() && *activity != current {
            return Err("前台已改变，请重新读屏".into());
        }
        if let Err(e) = gate(
            rt,
            dev,
            round,
            &action,
            Some(&target),
            goal,
            auto,
            timeout,
            cancel,
        ) {
            stop = Some(e.clone());
            return Err(e);
        }
        click::ensure_activity(dev, &current)?;
        let fresh = perception::fresh(dev, Budget::new(cancel))?;
        let r = click::resolve_control(item, before, &fresh)?;
        let rect = click::raw_bounds(&fresh.nodes[r.ix]).ok_or("目标没有有效边界")?;
        let mut event = ActEvent::at("gesture", r.x, r.y, r.rect, &title);
        event.action=Some(op.to_string());

        let y = (rect.1 + rect.3) / 2;
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let cmd = match op {
            "set_progress" | "pinch" => {
                if r.seq == 0 {
                    return Err("请启用新版感知助手".into());
                }
                event.phase=Some("prepare");
                emit_act(rt,&event);
                mark=Some(event.clone());
                let (ok, why) = dev.act(
                    r.seq,
                    if op == "pinch" { "pinch" } else { "progress" },
                    r.ix,
                    json!({"value":value}),
                )?;
                if ok {
                    return Ok(tree_fingerprint(&fresh.nodes));
                }
                if op == "pinch"
                    || !matches!(why.as_str(), "bad-op" | "progress-refused" | "not-range")
                    || !fresh.nodes[r.ix]["c"]
                        .as_str()
                        .is_some_and(|c| c.ends_with("SeekBar"))
                    || rect.2 - rect.0 <= rect.3 - rect.1
                {
                    return Err(format!("手势未执行：{why}，请检查控件及感知助手版本"));
                }
                let dest = rect.0 + (rect.2 - rect.0 - 1) * value / 100;
                event.x=Some(dest as i32);
                event.y=Some(y as i32);
                mark=Some(event.clone());
                format!("input tap {dest} {y}")
            }
            _ => return Err("未知手势".into()),
        };
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        if mark.is_none() {
            event.phase=Some("prepare");
            emit_act(rt,&event);
            mark=Some(event);
        }
        shell(dev, cmd)?;
        Ok(tree_fingerprint(&fresh.nodes))
    })();
    rt.patch_at(index, |s| {
        s.ms = Some(started.elapsed().as_millis() as u64);
        s.status = if sent.is_ok() {
            StepState::Done
        } else if stop.is_some() {
            StepState::Rejected
        } else {
            StepState::Failed
        };
        if let Err(e) = &sent {
            s.detail.insert("原因".into(), json_str(e));
        }
    });
    if let Some(mut event)=mark {
        event.phase=if sent.is_ok(){None}else{Some("cancel")};
        emit_act(rt,&event);
    }
    match sent {
        Err(e) => (e, stop),
        Ok(fp) => {
            let message = settle_action_obs(rt, dev, round, activity, fp, &title, after).1;
            (message, None)
        }
    }
}
#[test]
fn feedback_uses_the_executed_path() {
    let path=swipe_path((20,10,220,110),"left",60).unwrap();
    let mut event=ActEvent::tap(120,60,None,"");
    event.path=Some(path);
    event.phase=Some("prepare");
    event.action=Some("swipe".into());
    let data=serde_json::to_value(event).unwrap();
    assert_eq!(data["path"],json!([180,60,60,60]));
    assert_eq!(data["phase"],"prepare");
    assert_eq!(data["action"],"swipe");
}

#[test]
fn free_coordinate_gesture_contract() {
    assert!(validate(&json!({"action":"swipe","from":[800,1477],"to":[150,1477],"duration_ms":300})).is_ok());
    assert!(validate(&json!({"action":"drag","from":[10,20],"to":[100,200]})).is_ok());
    assert!(validate(&json!({"action":"swipe","direction":"left","from":[1,2],"to":[3,4]})).is_err());
    assert!(validate(&json!({"action":"drag","from":[1,2]})).is_err());
}

#[test]
fn swipe_geometry() {
    assert_eq!(
        swipe_path((20, 10, 220, 110), "left", 60).unwrap(),
        [180,60,60,60]
    );
    assert!(validate(&json!({"action":"pinch","value":100})).is_err());
    assert!(validate(&json!({"action":"set_progress","value":0})).is_ok());
}
