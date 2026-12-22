use super::*;
use serde_json::json;
use std::{collections::VecDeque, sync::Mutex};

const VIA: &str = "mark.via/.Shell";
fn via(seq: u64) -> Screen {
    Screen {
        seq,
        epoch: 0,
        stale: false,
        cache_age_ms: None, truncated: false,
        nodes: vec![
            json!({"b":[240,293,480,533],"c":"ImageView","d":"Via"}),
            json!({"b":[316,779,404,838],"c":"TextView","t":"欢迎"}),
            json!({"b":[100,870,620,956],"c":"TextView","t":"使用协议和隐私政策"}),
            json!({"b":[245,916,357,956],"c":"View","clk":true,"d":"使用协议"}),
            json!({"b":[399,916,511,956],"c":"View","clk":true,"d":"隐私政策"}),
            json!({"b":[144,988,576,1074],"c":"TextView","clk":true,"id":"mark.via:id/eo","t":"同意并继续"}),
            json!({"b":[280,1082,440,1152],"c":"TextView","clk":true,"t":"不同意"}),
        ],
    }
}
#[test]
fn state_changes_require_a_comparable_control() {
    let mut old = via(1);
    old.nodes[1]["t"] = json!("0");
    let mut next = old.clone();
    next.nodes[1]["t"] = json!("1");
    assert_eq!(change(&old,&next,5).unwrap(),"页面数值 0 → 1");
    old.nodes[5]["t"] = json!("1");
    let mut new = old.clone();
    new.nodes[5]["t"] = json!("2");
    assert_eq!(change(&old,&new,5).unwrap(),"控件数值 1 → 2");
    old.nodes[5]["chk"] = json!(false);
    new.nodes[5]["chk"] = json!(true);
    assert_eq!(change(&old,&new,5).unwrap(),"已选中");
    new.nodes[5]["id"] = json!("other");
    assert!(change(&old,&new,5).is_none());
}

fn button(sc: &Screen) -> ScreenItem {
    format_screen(&sc.nodes)
        .items
        .into_iter()
        .find(|item| item.label == "同意并继续")
        .unwrap()
}
struct Fake {
    screens: Mutex<VecDeque<Screen>>,
    acts: Mutex<Vec<(u64, usize)>>,
    taps: Mutex<Vec<Point>>,
    response: Result<(bool, String), String>,
}
impl Fake {
    fn new(screens: Vec<Screen>) -> Self {
        Self {
            screens: Mutex::new(screens.into()),
            acts: Mutex::default(),
            taps: Mutex::default(),
            response: Ok((false, "stale-snapshot".into())),
        }
    }
    fn run(&self, rt: &Runtime, input: Input<'_>, accept: bool) -> (String, Option<String>) {
        *rt.approval_result.lock().unwrap() = Some(accept);
        execute(
            rt,
            self,
            0,
            input,
            Some(&via(1)),
            "打开 Via",
            risk_level("all"),
            2,
            &Arc::new(AtomicBool::new(false)),
            &mut VIA.to_string(),
            &mut None,
        )
    }
}
impl Device for Fake {
    fn screen(&self, _: bool, _: crate::ui::Budget) -> Result<Screen, String> {
        self.screens
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no tree".into())
    }
    fn activity_within(&self, _: crate::ui::Budget) -> Result<String, String> {
        Ok(VIA.into())
    }
    fn act(&self, seq: u64, op: &str, ix: usize, _: Value) -> Result<(bool, String), String> {
        assert_eq!(op, "click");
        self.acts.lock().unwrap().push((seq, ix));
        self.response.clone()
    }
    fn tap(&self, x: i32, y: i32) -> Result<(), String> {
        self.taps.lock().unwrap().push((x, y));
        Ok(())
    }
    fn screenshot(&self, _: crate::ui::Budget) -> Result<Vec<u8>, String> {
        unreachable!()
    }
    fn open_app(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn open_settings(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn scroll(&self, _: i16) -> Result<(), String> {
        unreachable!()
    }
    fn key(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn query(&self, _: &str, _: &str) -> Result<String, String> {
        unreachable!()
    }
}

#[test]
fn 授权按钮矩形按宽高计算且排除右下边界() {
    let sc = via(1);
    for p in [(144, 988), (360, 1030), (575, 1073)] {
        assert_eq!(consent_at(&sc.nodes, p).as_deref(), Some("同意并继续"));
    }
    for p in [
        (360, 913),
        (143, 988),
        (576, 1000),
        (360, 1074),
        (360, 1117),
    ] {
        assert_eq!(consent_at(&sc.nodes, p), None);
    }
}
#[test]
fn 点按复现协议按钮坐标兜底不再移到说明文字() {
    let mut after = via(5);
    after.nodes = vec![json!({"t":"搜索","b":[1,2,3,4]})];
    let dev = Fake::new(vec![via(2), via(3), via(4), after]);
    let rt = Runtime::new();
    let key = format!("_tap_test_{}", crate::store::new_turn_id());
    let dir = crate::store::dir_for(&key);
    std::fs::create_dir_all(crate::store::sessions_root()).unwrap();
    std::fs::create_dir(&dir).unwrap();
    *rt.log.lock().unwrap() =
        Some(crate::store::SessionLog::open(&key, "test", "Via 点击回归").unwrap());
    let (msg, stop) = dev.run(&rt, Input::Node(&button(&via(1)), "同意"), true);
    assert!(stop.is_none() && msg.contains("界面变了"), "{msg}");
    assert_eq!(*dev.acts.lock().unwrap(), vec![(3, 5)]);
    assert_eq!(*dev.taps.lock().unwrap(), vec![(360, 1031)]);
    let state = rt.snapshot();
    let steps = &state.steps;
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0].status, StepState::Done);
    assert_eq!(steps[0].detail["节点点击失败"], "stale-snapshot");
    for key in ["原始坐标", "修正坐标", "最终落点"] {
        assert_eq!(steps[0].detail[key], "(360, 1031)");
    }
    assert!(steps[1].title.contains("审批") && !steps[1].detail.contains_key("最终落点"));
    assert_eq!(steps[2].status, StepState::Done);
    drop(rt.log.lock().unwrap().take());
    let history = crate::store::load(&key).unwrap();
    std::fs::remove_file(dir.join("current.jsonl")).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert_eq!(history.steps.len(), 3);
    assert!(history.steps[0].title.contains("审批"));
    assert_eq!(history.steps[1].detail["最终落点"], "(360, 1031)");
    assert!(matches!(history.steps[2].kind, StepKind::Verify));
}
fn ticket() -> Option<Shot> {
    Some(Shot {
        visual: None,
        w: 720,
        h: 1280,
        used: false,
        at: Instant::now(),
    })
}

#[test]
fn 审批后截图过期不发送坐标() {
    let mut expired = ticket();
    expired.as_mut().unwrap().at = Instant::now() - std::time::Duration::from_secs(31);
    let dev = Fake::new(vec![via(2), via(3)]);
    let (msg, _) = dev.run(&Runtime::new(), Input::Point(360, 1030, &expired), true);
    assert!(msg.contains("30 秒"));
    assert!(dev.taps.lock().unwrap().is_empty());
}

#[test]
fn 审批后原坐标换成同名新按钮也拒绝() {
    let mut changed = via(3);
    changed.nodes[5]["id"] = json!("other:id/accept");
    let dev = Fake::new(vec![via(2), changed]);
    let (msg, _) = dev.run(&Runtime::new(), Input::Point(360, 1030, &ticket()), true);
    assert!(msg.contains("重新截图"));
    assert!(dev.taps.lock().unwrap().is_empty());
}

#[test]
fn 坐标点击同意必须独立审批拒绝后不下发() {
    let dev = Fake::new(vec![via(2)]);
    let rt = Runtime::new();
    let (_, stop) = dev.run(&rt, Input::Point(360, 1030, &ticket()), false);
    assert!(stop.is_some());
    let steps = rt.snapshot().steps;
    assert_eq!(steps[0].status, StepState::Rejected);
    assert_eq!(steps[1].status, StepState::Rejected);
    assert!(dev.taps.lock().unwrap().is_empty());
}

#[test]
fn 审批期间控件移动编号重新定位而坐标票作废() {
    let mut moved = via(3);
    moved.nodes[5]["b"] = json!([144, 980, 576, 1066]);
    moved.nodes.swap(2, 5);
    let coord = Fake::new(vec![via(2), moved.clone()]);
    let (msg, _) = coord.run(&Runtime::new(), Input::Point(360, 1030, &ticket()), true);
    assert!(msg.contains("重新截图"), "{msg}");
    assert!(coord.taps.lock().unwrap().is_empty());
    let dev = Fake::new(vec![via(2), moved.clone(), moved.clone(), via(5)]);
    let rt = Runtime::new();
    dev.run(&rt, Input::Node(&button(&via(1)), "同意"), true);
    assert_eq!(*dev.acts.lock().unwrap(), vec![(3, 2)]);
    assert_eq!(*dev.taps.lock().unwrap(), vec![(360, 1023)]);
    let steps = rt.snapshot().steps;
    assert_eq!(steps[0].detail["原始坐标"], "(360, 1031)");
    assert_eq!(steps[0].detail["最终落点"], "(360, 1023)");
}

#[test]
fn 审批后同名不同控件或过期树不得点击() {
    let mut other = via(3);
    other.nodes[5]["id"] = json!("other:id/btn");
    let mut stale = via(4);
    stale.stale = true;
    for sc in [other, stale] {
        let dev = Fake::new(vec![via(2), sc]);
        let rt = Runtime::new();
        dev.run(&rt, Input::Node(&button(&via(1)), "同意"), true);
        assert!(dev.acts.lock().unwrap().is_empty());
        assert!(dev.taps.lock().unwrap().is_empty());
        assert_eq!(rt.snapshot().steps[0].status, StepState::Failed);
    }
}

#[test]
fn 点击无变化只复查一次且不重放点击() {
    let dev = Fake::new(vec![via(2), via(3), via(4), via(5)]);
    let rt = Runtime::new();
    let (msg, _) = dev.run(&rt, Input::Point(360, 1030, &ticket()), true);
    assert!(msg.contains("未观察到界面变化，效果未确认"), "{msg}");
    assert_eq!(*dev.taps.lock().unwrap(), vec![(360, 1030)]);
    let steps = rt.snapshot().steps;
    assert_eq!(steps[0].status, StepState::Done);
    assert_eq!(steps[1].status, StepState::Done);
    assert_eq!(steps[2].status, StepState::Unconfirmed);
}

#[test]
fn 点击后读屏不可用仍保留已发送事实() {
    let dev = Fake::new(vec![via(2), via(3)]);
    let rt = Runtime::new();
    let (msg, _) = dev.run(&rt, Input::Point(360, 1030, &ticket()), true);
    assert!(
        msg.contains("缺少可比较的控件树") && msg.contains("效果未确认"),
        "{msg}"
    );
    assert_eq!(dev.taps.lock().unwrap().len(), 1);
    let steps = rt.snapshot().steps;
    assert_eq!(steps[0].status, StepState::Done);
    assert_eq!(steps[2].status, StepState::Unconfirmed);
}

#[test]
fn 仅启动器未绑定点击的独立标签能校正到图标() {
    let home = "com.android.launcher3/.QuickstepLauncher";
    let mut sc = via(2);
    sc.nodes = vec![
        json!({"c":"ImageView","b":[20,10,100,90]}),
        json!({"c":"TextView","t":"设置","b":[10,100,110,136]}),
    ];
    for clickable in [false, true] {
        sc.nodes[1]["clk"] = json!(clickable);
        let item = format_screen(&sc.nodes)
            .items
            .into_iter()
            .find(|i| i.label == "设置")
            .unwrap();
        let r = resolve_control(&item, &sc, &sc).unwrap();
        assert_eq!(fallback_point(VIA, &sc.nodes, &r), (60, 118));
        assert_eq!(
            fallback_point(home, &sc.nodes, &r),
            if clickable { (60, 118) } else { (60, 50) }
        );
    }
}
#[test]
fn 授权节点返回超时不重复发送() {
    let mut dev = Fake::new(vec![via(2), via(3)]);
    dev.response = Ok((false, "timeout".into()));
    let rt = Runtime::new();
    dev.run(&rt, Input::Node(&button(&via(1)), "同意"), true);
    assert_eq!(dev.acts.lock().unwrap().len(), 1);
    assert!(dev.taps.lock().unwrap().is_empty());
    let steps = rt.snapshot().steps;
    assert_eq!(steps[0].detail["节点点击失败"], "timeout");
    assert_eq!(steps[0].status, StepState::Failed);
}

#[test]
fn 协议授权需要用户确认() {
    for text in [
        "同意",
        "允许",
        "我已阅读并同意用户协议",
        "仅此次允许",
        "I agree",
    ] {
        assert!(consent(text));
    }
    for text in ["不同意", "拒绝", "暂不授权", "打开", "下载", "Disagree"] {
        assert!(!consent(text));
    }
}
