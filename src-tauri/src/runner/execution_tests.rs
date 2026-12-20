use super::*;
use serde_json::{json, Value};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    time::Duration,
};

#[derive(Default)]
struct Fake {
    frames: RefCell<VecDeque<Screen>>,
    reads: Cell<u32>,
    read_delay: Duration,
    swipes: RefCell<Vec<i16>>,
    swipe_failure: bool,
    activities: Cell<u32>,
    probe_result: Option<&'static str>,
    inputs: RefCell<Vec<(u64, usize)>>,
    battery: Cell<u8>,
    sent: RefCell<Vec<String>>,
}
fn screen(seq: u64, text: &str) -> Screen {
    Screen {
        seq,
        epoch: 1,
        stale: false,
        cache_age_ms: None, truncated: false,
        nodes: vec![
            json!({"c":"EditText","id":"pkg:id/field","t":text,"edt":true,"b":[0,0,100,70]}),
        ],
    }
}
impl Fake {
    fn with(frames: Vec<Screen>) -> Self {
        Self {
            frames: RefCell::new(frames.into()),
            ..Self::default()
        }
    }
    fn wait(&self, kind: &str, arg: &str) -> wait::Outcome {
        wait::poll(
            self,
            kind,
            arg,
            None,
            Duration::from_millis(100),
            &AtomicBool::new(false),
        )
    }
    fn input(&self, rt: &Runtime, allow: bool) -> (String, Option<String>) {
        *rt.approval_result.lock().unwrap() = Some(allow);
        let original = screen(1, "查找");
        let item = &format_screen(&original.nodes).items[0];
        type_text(
            rt,
            self,
            0,
            item,
            &original,
            "测试文本",
            "输入",
            risk_level("read"),
            2,
            &Arc::new(AtomicBool::new(false)),
            &mut "pkg/.Main".to_string(),
            &mut None,
        )
    }
}
impl Device for Fake {
    fn screen(&self, _: bool, _: Budget) -> Result<Screen, String> {
        std::thread::sleep(self.read_delay);
        self.reads.set(self.reads.get() + 1);
        self.frames.borrow_mut().pop_front().ok_or("离线".into())
    }
    fn probe(&self, _: &str, _: &str, _: Budget) -> Result<String, String> {
        self.probe_result.map(String::from).ok_or("探针错误".into())
    }
    fn activity_within(&self, _: crate::ui::Budget) -> Result<String, String> {
        self.activities.set(self.activities.get() + 1);
        Ok("pkg/.Main".into())
    }
    fn act(&self, seq: u64, op: &str, ix: usize, extra: Value) -> Result<(bool, String), String> {
        if op=="progress" {
            assert_eq!(extra["value"],75);
            self.sent.borrow_mut().push("progress".into());
            return Ok((true,"progress".into()));
        }
        assert_eq!(op, "text");
        assert_eq!(extra["text"], "测试文本");
        self.inputs.borrow_mut().push((seq, ix));
        Ok((true, "node".into()))
    }
    fn emu_ctl(&self,cmd:&str)->Result<String,String>{
        if cmd=="power display"{return Ok(format!("AC: online\ncapacity: {}",self.battery.get()));}
        self.battery.set(cmd.strip_prefix("power capacity ").unwrap().parse().unwrap());
        self.sent.borrow_mut().push(cmd.to_owned());
        Ok("OK".into())
    }
    fn key(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn open_app(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn open_settings(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn screenshot(&self, _: crate::ui::Budget) -> Result<Vec<u8>, String> {
        unreachable!()
    }
    fn query(&self, _: &str, _: &str) -> Result<String, String> {
        unreachable!()
    }
    fn scroll(&self, v: i16) -> Result<(), String> {
        self.swipes.borrow_mut().push(v);
        if self.swipe_failure {
            Err("滑动被拒绝".into())
        } else {
            Ok(())
        }
    }
    fn tap(&self, _: i32, _: i32) -> Result<(), String> {
        unreachable!()
    }
}

#[test]
fn 翻页方向与手势相反且重复画面不宣称到底() {
    let dev = Fake::with(vec![
        screen(1, "第一条"),
        screen(2, "第一条"),
        screen(3, "第一条"),
    ]);
    let (status, msg, out) = perception::collect(&dev, "down", &AtomicBool::new(false));
    assert_eq!(status, StepState::Done);
    assert!(msg.contains("控件树未变") && msg.contains("读屏 3 次") && !msg.contains("翻到底"));
    assert_eq!(out.matches("第一条").count(), 1);
    perception::scroll_content(&dev, "up").unwrap();
    assert_eq!(*dev.swipes.borrow(), vec![2, -2]);
}

#[test]
fn 翻页失败保留已有条目且取消不触发滑动() {
    let dev = Fake {
        swipe_failure: true,
        ..Fake::with(vec![screen(1, "保留我")])
    };
    let (status, msg, out) = perception::collect(&dev, "up", &AtomicBool::new(false));
    assert_eq!(status, StepState::Partial);
    assert!(msg.contains("滑动失败") && out.contains("保留我"));
    let dev = Fake::with(vec![screen(1, "尚未开始")]);
    let (status, _, _) = perception::collect(&dev, "down", &AtomicBool::new(true));
    assert_eq!(status, StepState::Rejected);
    assert!(dev.swipes.borrow().is_empty());
    let (status, msg, out) = perception::collect(&dev, "down", &AtomicBool::new(false));
    assert_eq!(status, StepState::Partial);
    assert!(msg.contains("读屏失败") && out.contains("尚未开始"));
}

#[test]
fn 加载延迟原地复查可继续收集且不补滑() {
    let dev = Fake::with(
        ["甲", "甲", "乙", "乙", "乙"]
            .iter()
            .enumerate()
            .map(|(i, t)| screen(i as u64, t))
            .collect(),
    );
    let (status, _, out) = perception::collect(&dev, "down", &AtomicBool::new(false));
    assert_eq!(status, StepState::Done);
    assert!(out.contains("甲") && out.contains("乙"));
    assert_eq!(*dev.swipes.borrow(), vec![2, 2]);
}

#[test]
fn 收集没有任何有效结果才报告失败() {
    let dev = Fake::default();
    let (status, _, _) = perception::collect(&dev, "down", &AtomicBool::new(false));
    assert_eq!(status, StepState::Failed);
    assert!(dev.swipes.borrow().is_empty());
}

#[test]
fn 截断条目在摘要及模型结果中都标明() {
    let mut page = screen(1, "");
    page.nodes = (0..65)
        .map(|i| json!({"c":"TextView", "t":format!("项目{i:02}"), "b":[0,i*20,100,20]}))
        .collect();
    let dev = Fake::with(vec![page.clone(), page.clone(), page]);
    let (status, summary, out) = perception::collect(&dev, "down", &AtomicBool::new(false));
    assert_eq!(status, StepState::Partial);
    assert!(
        summary.contains("仅列前 60 条") && out.starts_with(&summary),
        "{summary}"
    );
    assert!(out.contains("项目59") && !out.contains("项目60"));
}

#[test]
fn 达到收集上限后不多滑一屏() {
    let dev = Fake::with((1..=8).map(|i| screen(i, &format!("第{i}条"))).collect());
    let (status, msg, _) = perception::collect(&dev, "down", &AtomicBool::new(false));
    assert_eq!(status, StepState::Partial);
    assert!(msg.contains("达到读取上限"));
    assert_eq!(dev.swipes.borrow().len(), 7);
}

#[test]
fn 超时后到达的文字不能判定等待成功() {
    let dev = Fake {
        read_delay: Duration::from_millis(130),
        ..Fake::with(vec![screen(1, "目标")])
    };
    let result = dev.wait("text", "目标");
    assert_eq!(result.status, StepState::Failed);
    assert!(result.message.contains("超时") && result.screen.is_none());
}

#[test]
fn 慢读屏不排队重试且取消时不再读屏() {
    let dev = Fake {
        read_delay: Duration::from_millis(620),
        ..Default::default()
    };
    let mut trace = vec![];
    assert!(read_screen(&dev, true, Budget::default(), &mut trace).is_err());
    assert_eq!(dev.reads.get(), 1);
    assert_eq!(trace.len(), 2);
    assert!(trace[1].contains("备用"));
    let cancel = AtomicBool::new(true);
    assert!(read_screen(&dev, true, Budget::new(&cancel), &mut trace).is_err());
    assert_eq!(dev.reads.get(), 1);
}

#[test]
fn 文字命中只读一次且状态探针命中不读屏() {
    let dev = Fake::with(vec![screen(1, "查找")]);
    let r = dev.wait("text", "查找");
    assert_eq!(r.status, StepState::Done);
    assert_eq!(r.screen.unwrap().seq, 1);
    assert_eq!((dev.reads.get(), dev.activities.get()), (1, 0));
    for (k, value) in [("activity", "pkg/.Main"), ("installed", "1"), ("gone", "1")] {
        let dev = Fake {
            probe_result: Some(value),
            ..Default::default()
        };
        assert_eq!(dev.wait(k, "pkg").status, StepState::Done);
        assert_eq!((dev.reads.get(), dev.activities.get()), (0, 0));
    }
}
#[test]
fn 空树与过期快照不代表文字消失() {
    let mut empty = screen(1, "");
    empty.nodes.clear();
    let mut stale = screen(2, "其他");
    stale.stale = true;
    for sc in [empty, stale] {
        let r = Fake::with(vec![sc]).wait("text_gone", "加载中");
        assert_eq!(r.status, StepState::Failed);
        assert!(r.screen.is_none());
    }
    assert!(parse_condition("text_gone: | ").is_none());
    let bad = Fake::default().wait("installed", "pkg");
    assert!(bad.message.contains("探针错误") && !bad.message.contains("超时"));
}
#[test]
fn 等待变化用既有基线并保留阻塞页() {
    let mut new = screen(2, "列表");
    new.nodes.extend([json!({"t":"A"}), json!({"t":"B"})]);
    let dev = Fake::with(vec![new]);
    let baseline = (
        content_fingerprint(&screen(1, "提示").nodes),
        "pkg/.Main".into(),
        1,
    );
    let r = wait::poll(
        &dev,
        "change",
        "",
        Some(&baseline),
        Duration::from_secs(1),
        &AtomicBool::new(false),
    );
    assert_eq!(r.status, StepState::Done);
    assert_eq!((dev.reads.get(), dev.activities.get()), (1, 1));
    let dev = Fake {
        probe_result: Some("0"),
        ..Fake::with(vec![screen(3, "要安装此应用吗")])
    };
    let r = dev.wait("installed", "app");
    assert!(r.message.contains("提前结束"));
    assert_eq!(r.status, StepState::Failed);
    assert_eq!(r.screen.unwrap().seq, 3);
}
#[test]
fn 加载稳定只用连续有效帧() {
    let dev = Fake::with(vec![screen(1, "查找"), screen(2, "查找")]);
    let result = wait::poll(
        &dev,
        "loaded",
        "",
        None,
        Duration::from_secs(2),
        &AtomicBool::new(false),
    );
    assert_eq!(result.status, StepState::Done);
    assert_eq!((dev.reads.get(), dev.activities.get()), (2, 0));
}
#[test]
fn 输入审批后使用新编号且状态分开记录() {
    let mut moved = screen(3, "查找");
    moved.nodes.insert(0, json!({"t":"其他"}));
    let dev = Fake::with(vec![screen(2, "查找"), moved, screen(4, "结果")]);
    let rt = Runtime::new();
    let (msg, stop) = dev.input(&rt, true);
    assert!(stop.is_none() && !msg.contains("KEYCODE_ENTER"), "{msg}");
    assert_eq!(*dev.inputs.borrow(), vec![(3, 1)]);
    let steps = rt.snapshot().steps;
    assert!(steps.iter().all(Step::is_settled));
    assert_eq!(steps[0].detail["字数"], "4 字");
    assert!(!steps[1].detail.contains_key("字数"));
}
#[test]
fn 输入审批拒绝或控件被替换时不下发() {
    let mut other = screen(3, "查找");
    other.nodes[0]["id"] = json!("pkg:id/other");
    for allow in [false, true] {
        let dev = Fake::with(vec![screen(2, "查找"), other.clone()]);
        let rt = Runtime::new();
        let (_, stop) = dev.input(&rt, allow);
        assert_eq!(stop.is_some(), !allow);
        assert!(dev.inputs.borrow().is_empty());
        let steps = rt.snapshot().steps;
        assert_eq!(
            steps[0].status,
            if allow {
                StepState::Failed
            } else {
                StepState::Rejected
            }
        );
        assert!(steps.iter().all(Step::is_settled));
    }
}
#[test]
fn 审批卡只消费一次() {
    let rt = Runtime::new();
    rt.session.lock().unwrap().approval = Some(Approval {
        nonce: "one".into(),
        title: String::new(),
        risk: String::new(),
        impact: String::new(),
        code: String::new(),
    });
    assert!(rt.submit_approval(1, "one", true).is_err());
    assert!(rt.submit_approval(0, "old", true).is_err());
    rt.submit_approval(0, "one", false).unwrap();
    assert!(rt.submit_approval(0, "one", true).is_err());
    assert_eq!(rt.wait_approval(1, &AtomicBool::new(false)), Some(false));
    assert!(rt.approval_result.lock().unwrap().is_none());
}

#[test]
fn 设备状态查询必须匹配完整包名() {
    assert_eq!(
        package_state("installed", "org.demo", "package:org.demo.alt").unwrap(),
        "0"
    );
    assert_eq!(
        package_state("installed", "org.demo", "package:org.demo\r\n").unwrap(),
        "1"
    );
    assert_eq!(package_state("gone", "org.demo", "").unwrap(), "1");
    assert!(package_state("gone", "org.demo", "Error: offline").is_err());
    assert!(!cond_satisfied("file", "Download/*.txt", "a:bad", "a:bad"));
}
#[test]
fn 取消等待不再探测或沿用旧屏幕() {
    let dev = Fake::with(vec![screen(1, "已出现")]);
    let result = wait::poll(
        &dev,
        "text",
        "已出现",
        None,
        Duration::from_secs(2),
        &AtomicBool::new(true),
    );
    assert_eq!(result.status, StepState::Rejected);
    assert!(result.screen.is_none());
    assert_eq!(dev.reads.get(), 0);
}

#[test]
fn targets_are_unique_and_rechecked() {
    let mut sc = screen(1, "第一行");
    sc.nodes.extend([
        json!({"c":"Button","t":"删除","d":"删除记录","id":"pkg:id/remove","b":[100,10,180,60],"clk":true}),
        json!({"c":"Button","t":"删除","id":"pkg:id/remove","b":[100,110,180,160],"clk":true}),
        json!({"c":"EditText","t":"私密值","pwd":true,"edt":true,"b":[20,200,180,260]}),
    ]);
    let dev = Fake::default();
    let mut snapshot = Some(sc.clone());
    let mut items = format_screen(&sc.nodes).items;
    let mut pick = |name:&str,args| targets::pick(&ToolCall{id:"1".into(),name:name.into(),args},&dev,&AtomicBool::new(false),&mut snapshot,&mut items);
    let err = pick("tap",json!({"text":"删除"})).err().unwrap();
    assert!(err.contains("[2]") && err.contains("[3]") && !err.contains("私密值"));
    assert!(pick("scroll",json!({"id":2})).is_err());
    assert!(pick("tap",json!({"id":2,"text":"删除"})).is_err());
    assert_eq!(pick("type",json!({"resource_id":"field","text":"test"})).unwrap().unwrap().id,1);
    assert_eq!(pick("tap",json!({"description":"删除记录"})).unwrap().unwrap().id,2);
    let item=pick("tap",json!({"resource_id":"remove","near":"第一行"})).unwrap().unwrap();
    assert_eq!(item.id,2);
    assert!(click::resolve_control(&item,&sc,&sc).is_ok());
    let mut moved=sc.clone();
    moved.nodes[0]["b"]=json!([0,100,80,160]);
    assert!(click::resolve_control(&item,&sc,&moved).is_err());
    assert!(screen_has_any_keyword(&sc.nodes,"私密值").is_none());
    assert_eq!(dev.reads.get(),0);
}

#[test]
fn structured_wait_and_bounded_collect(){
    let dev=Fake::with(vec![screen(1,"甲"),screen(2,"乙"),screen(3,"丙")]);
    assert_eq!(dev.wait("resource_id","field").status,StepState::Done);
    let (status,_,out)=perception::collect_limit(&dev,"down",&AtomicBool::new(false),2);
    assert_eq!(status,StepState::Partial);
    assert!(out.contains("第 1 屏新增") && out.contains("第 2 屏新增"));
    assert_eq!(dev.swipes.borrow().len(),1);
}

#[test]
fn rollback_checks_current_value_and_cancel() {
    for (current, cancelled, want) in [(20,false,80),(34,false,34),(20,true,20)]{
        let dev=Fake::default();
        dev.battery.set(80);
        let mut changes=environment::Changes::default();
        let cancel=AtomicBool::new(false);
        let cmd="power capacity 20";
        changes.run(&dev,cmd,true,true,&cancel,||dev.emu_ctl(cmd)).unwrap();
        dev.battery.set(current);
        cancel.store(cancelled,Ordering::Release);
        let msg=changes.finish(&Runtime::new(),&dev,&cancel);
        assert_eq!(dev.battery.get(),want);
        assert_eq!(msg.contains("已恢复"),want==80);
    }
}
#[test]
fn slider_uses_native_action_and_verified_snapshot() {
    let mut page=screen(1,"音量");
    page.nodes[0]=json!({"c":"SeekBar","progress":20,"b":[2,5,260,60]});
    let mut result=page.clone();
    result.nodes[0]["progress"]=json!(75);
    let dev=Fake::with(vec![page.clone(),result]);
    let items=format_screen(&page.nodes).items;
    let mut after=None;
    let (msg,stop)=gesture::execute(&Runtime::new(),&dev,0,&items[0],&page,
        &json!({"action":"set_progress","value":75}),"测试",usize::MAX,5,
        &Arc::new(AtomicBool::new(false)),&mut String::new(),&mut after);
    assert!(stop.is_none() && msg.contains("界面变了"),"{msg}");
    assert_eq!(&*dev.sent.borrow(),&["progress"]);
    assert!(format_screen(&after.unwrap().nodes).text.contains("75%"));
}
