use super::{Guard, Signal::*, ToolCall};
use crate::runner::{run, tests::FakeScreenDev, ModelOpts, RunOpts, Runtime};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: String::new(),
        name: name.into(),
        args,
    }
}

#[test]
fn 不读屏的不同查询和同一查询的新结果可以持续推进() {
    let mut guard = Guard::default();
    for i in 0..40 {
        let probe = call("device_shell", json!({"cmd":format!("query {i}")}));
        assert_eq!(guard.observe(&probe, "退出码 0", None), Continue);
    }
    let probe = call("device_shell", json!({"cmd":"query"}));
    for i in 0..40 {
        assert_eq!(guard.observe(&probe, &format!("状态 {i}"), None), Continue);
    }
    let tap = call("tap", json!({"id":1}));
    for page in 0..10 {
        assert_eq!(guard.observe(&tap, "已切换", Some(page)), Continue);
    }
}

#[test]
fn 忽略理由时间戳和等待耗时但保留实际数值() {
    let mut log = Guard::default();
    let mut wait = Guard::default();
    for i in 1..=5 {
        let probe = call(
            "device_shell",
            json!({"cmd":"query","reason":format!("验证{i}")}),
        );
        let expected = match i {
            3 => Warn,
            4 => Ongoing,
            5 => Finish,
            _ => Continue,
        };
        assert_eq!(
            log.observe(&probe, &format!("12-13 14:00:0{i}.210 同一行"), None),
            expected
        );
        assert_eq!(
            wait.observe(
                &call("wait_for", json!({"condition":"loaded"})),
                &format!("等待：超时（5 秒，{i} 次轮询）：未找到（{i} ms）"),
                None
            ),
            expected
        );
    }
    let probe = call("device_shell", json!({"cmd":"query"}));
    assert_eq!(
        log.observe(&probe, "12-13 14:01:23.001 另一行", None),
        Continue
    );
    for i in 0..5 {
        assert_eq!(log.observe(&probe, &format!("14:02:0{i}"), None), Continue);
    }
}

#[test]
fn 短循环按完整周期提醒并且新证据打破循环() {
    for period in 2..=4 {
        let mut guard = Guard::default();
        for i in 1..=5 * period {
            let op = call("check", json!({"pkg":i%period}));
            let expected = if i == 3 * period {
                Warn
            } else if i == 5 * period {
                Finish
            } else if i > 3 * period {
                Ongoing
            } else {
                Continue
            };
            assert_eq!(guard.observe(&op, "同一结果", None), expected);
        }
        assert_eq!(
            guard.observe(&call("check", json!({"pkg":1})), "新证据", None),
            Continue
        );
    }
}

// 真实执行 runner → 本机 HTTP → SSE，设备和响应均为合成数据，不读取模型配置。
fn simulate(max_steps: usize, replies: Vec<Value>, approve: Option<bool>) -> (Runtime, Vec<Value>) {
    simulate_goal(max_steps, replies, approve, "查状态", false)
}

fn simulate_goal(
    max_steps: usize,
    replies: Vec<Value>,
    approve: Option<bool>,
    goal: &'static str,
    dev_mode: bool,
) -> (Runtime, Vec<Value>) {
    simulate_linked(max_steps, replies, approve, goal, dev_mode, None)
}
fn simulate_linked(
    max_steps: usize,
    replies: Vec<Value>,
    approve: Option<bool>,
    goal: &'static str,
    dev_mode: bool,
    link: Option<crate::runner::extensions::Workspace>,
) -> (Runtime, Vec<Value>) {
    simulate_history(max_steps, replies, approve, goal, dev_mode, link, &[])
}
fn simulate_history(
    max_steps: usize,
    replies: Vec<Value>,
    approve: Option<bool>,
    goal: &'static str,
    dev_mode: bool,
    link: Option<crate::runner::extensions::Workspace>,
    prior: &[crate::runner::Turn],
) -> (Runtime, Vec<Value>) {
    simulate_device(max_steps,replies,approve,goal,dev_mode,link,prior,&FakeScreenDev::default(),"read",false)
}
fn simulate_debug(max_steps:usize,replies:Vec<Value>,approve:Option<bool>,goal:&'static str,dev_mode:bool)->(Runtime,Vec<Value>){
    simulate_device(max_steps,replies,approve,goal,dev_mode,None,&[],&FakeScreenDev::default(),"read",true)
}
fn simulate_device(
    max_steps:usize,replies:Vec<Value>,approve:Option<bool>,goal:&'static str,dev_mode:bool,
    link:Option<crate::runner::extensions::Workspace>,prior:&[crate::runner::Turn],dev:&FakeScreenDev,auto:&str,debug_mode:bool,
) -> (Runtime,Vec<Value>){
    let settings = RunOpts {
        max_steps,
        debug_mode,
        providers:crate::providers::fixtures(),
        context_note: "UNTRUSTED_PLUGIN_TEST_NOTE".into(),
        dev_mode,
        step_timeout_secs: 5,
        auto_approve_below: auto.into(),
        ..Default::default()
    };
    simulate_opts(settings, replies, approve, goal, link, prior, dev)
}
fn simulate_service(
    max_steps: usize,
    replies: Vec<Value>,
    approve: Option<bool>,
    goal: &'static str,
    providers: Vec<&'static crate::providers::Definition>,
    dev_mode: bool,
) -> (Runtime, Vec<Value>) {
    let settings = RunOpts {
        desktop: false,
        max_steps,
        providers,
        dev_mode,
        step_timeout_secs: 5,
        auto_approve_below: "read".into(),
        ..Default::default()
    };
    simulate_opts(settings, replies, approve, goal, None, &[], &FakeScreenDev::default())
}
fn simulate_opts(
    settings: RunOpts,
    replies: Vec<Value>,
    approve: Option<bool>,
    goal: &'static str,
    link: Option<crate::runner::extensions::Workspace>,
    prior: &[crate::runner::Turn],
    dev: &FakeScreenDev,
) -> (Runtime, Vec<Value>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let opts = ModelOpts {
        base_url: format!("http://{}", server.local_addr().unwrap()),
        model: "local-loop-test".into(),
        api_key: String::new(),
        protocol: "openai_chat".into(),
        reasoning_effort: String::new(),
    };
    server.set_nonblocking(true).unwrap();
    let wait_secs = if std::env::var_os("QG_APK_FIXTURE").is_some() { 300 } else { 8 };
    let worker = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for mut delta in replies {
            let start = Instant::now();
            let mut socket = loop {
                if let Ok((s, _)) = server.accept() {
                    break s;
                }
                assert!(
                    start.elapsed()
                        < Duration::from_secs(wait_secs),
                    "未收到第 {} 个请求",
                    requests.len() + 1
                );
                std::thread::sleep(Duration::from_millis(5));
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut size = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(len) = line.to_lowercase().strip_prefix("content-length:") {
                    size = len.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            requests.push(serde_json::from_slice::<Value>(&body).unwrap());
            let end = if delta.get("tool_calls").is_some() {
                "tool_calls"
            } else {
                "stop"
            };
            let usage = delta
                .as_object_mut()
                .unwrap()
                .remove("test_usage")
                .unwrap_or_else(|| json!({"prompt_tokens":100,"completion_tokens":10}));
            let end = delta
                .as_object_mut()
                .unwrap()
                .remove("test_finish")
                .unwrap_or_else(|| json!(end));
            let data = json!({"choices":[{"delta":delta,"finish_reason":end}],"usage":usage});
            let events = format!("data: {data}\n\ndata: [DONE]\n\n");
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",events.len()).unwrap();
        }
        requests
    });
    let rt = Runtime::new();
    rt.bind_workspace(link).unwrap();
    *rt.approval_result.lock().unwrap() = approve;
    run(
        &rt,
        dev,
        &opts,
        &settings,
        goal,
        prior,
        Arc::new(AtomicBool::new(false)),
    );
    (rt, worker.join().unwrap())
}

#[test]
fn post_action_ids_are_reusable_without_another_screen_call() {
    let frame=|seq,t:&str|crate::runner::Screen{seq,epoch:0,stale:false,cache_age_ms: None, truncated: false,
        nodes:vec![json!({"c":"Button","t":t,"clk":true,"b":[10,10,80,60]})]};
    let dev=FakeScreenDev::seeded(vec![frame(1,"下一页"),frame(2,"下一页"),frame(3,"更多"),frame(4,"更多"),frame(5,"详情")]);
    let tap=|args:Value|json!({"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"tap","arguments":args.to_string()}}]});
    let (_,requests)=simulate_device(5,vec![tap(json!({"text":"下一页"})),tap(json!({"id":1})),json!({"content":"完成"})],Some(true),"翻页",false,None,&[],&dev,"navigate",false);
    for (req,label) in requests[1..].iter().zip(["更多","详情"]){
        let last=req["messages"].as_array().unwrap().iter().rev().find(|m|m["role"]=="tool").unwrap();
        assert!(last["content"].as_str().unwrap().contains(&format!("[1] 按钮 {label}")),"{last}");
    }
    assert_eq!(requests.len(),3);
}

#[test]
fn gesture_flow_absolute_drag_and_safe_observation(){
    let page=crate::runner::Screen{seq:1,epoch:0,stale:false,cache_age_ms:None,truncated:false,
        nodes:vec![json!({"c":"Button","t":"画布","clk":true,"b":[10,10,600,720]})]};
    let mut dev=FakeScreenDev::seeded(vec![page;12]);
    let events=std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log=events.clone();
    dev.on_read=Some(Box::new(move|s|if s.starts_with("input "){log.lock().unwrap().push(s.to_string());}));
    let call=|name:&str,args:Value|json!({"tool_calls":[{"index":0,"id":name,"type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    let drag=json!({"action":"drag","from":[120,200],"to":[250,300]});
    let flow=call("device_flow",json!({"steps":[{"tool":"gesture","args":drag},{"tool":"screen","args":{}}]}));
    let (_,requests)=simulate_device(5,vec![call("screen",json!({"image":true})),flow,
        call("gesture",drag),json!({"content":"完成"})],Some(true),"拖动画布",false,None,&[],&dev,"navigate",false);
    let result=|n:usize| requests[n]["messages"].as_array().unwrap().iter().rev().find(|m|m["role"]=="tool").unwrap()["content"].as_str().unwrap();
    assert!(result(2).contains("2/2 screen"),"{}",result(2));
    assert_eq!(*events.lock().unwrap(),["input draganddrop 120 200 250 300 650"]);
    assert!(result(3).contains("screen(image=true)"),"{}",result(3));
}

#[test]
fn flow_reuses_targets_stops_on_mismatch_and_pairs_once(){
    let page=|seq,t:&str|crate::runner::Screen{seq,epoch:0,stale:false,cache_age_ms: None, truncated: false,
        nodes:vec![json!({"c":"Button","t":t,"clk":true,"b":[10,10,80,60]})]};
    for success in [true,false]{
        let dev=FakeScreenDev::seeded(vec![page(1,"下一页"),page(2,"下一页"),page(3,"更多"),page(4,"更多"),page(5,"详情")]);
        let tap=|t:&str|json!({"tool":"tap","args":{"text":t}});
        let steps=if success{vec![tap("下一页"),tap("更多")]}else{vec![tap("下一页"),tap("失效"),tap("更多")]};
        let flow=json!({"tool_calls":[{"index":0,"id":"flow","type":"function","function":{"name":"device_flow","arguments":json!({"steps":steps}).to_string()}}]});
        let (_,requests)=simulate_device(4,vec![flow,json!({"content":"完成"})],Some(true),"翻页",false,None,&[],&dev,"navigate",false);
        let results=requests[1]["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="tool").collect::<Vec<_>>();
        assert_eq!(results.len(),1);
        assert_eq!(results[0]["tool_call_id"],"flow");
        let result=results[0]["content"].as_str().unwrap();
        assert_eq!(result.contains("详情"),success,"{result}");
        assert_eq!(result.contains("剩余步骤未执行"),!success);
    }
}

#[test]
fn flow_refuses_mixed_requests_before_any_effect(){
    let batch=json!({"tool_calls":[
        {"index":0,"id":"open","type":"function","function":{"name":"open","arguments":"{\"app\":\"com.example\"}"}},
        {"index":1,"id":"flow","type":"function","function":{"name":"device_flow","arguments":json!({"steps":[{"tool":"tap","args":{"text":"下一步"}},{"tool":"tap","args":{"text":"继续"}}]}).to_string()}}
    ]});
    let (rt,requests)=simulate(4,vec![batch,json!({"content":"未操作"})],Some(false));
    let messages=requests[1]["messages"].as_array().unwrap();
    let results=messages.iter().filter(|m|m["role"]=="tool").collect::<Vec<_>>();
    assert_eq!(results.len(),2,"{:?}",rt.snapshot().steps.iter().map(|s|&s.title).collect::<Vec<_>>());
    assert!(results.iter().all(|m|m["content"].as_str().unwrap().contains("整批未执行")));
    assert!(rt.snapshot().steps.iter().all(|s|!s.title.contains("com.example")));
}

#[test]
fn no_speculative_ids_or_destructive_log_reads_in_a_batch() {
    let batch=json!({"tool_calls":[
        {"index":0,"id":"s","type":"function","function":{"name":"screen","arguments":"{}"}},
        {"index":1,"id":"t","type":"function","function":{"name":"tap","arguments":"{\"id\":1}"}},
        {"index":2,"id":"l","type":"function","function":{"name":"logs","arguments":"{\"clear\":true}"}}
    ]});
    let (_,requests)=simulate_debug(4,vec![batch,json!({"content":"未操作"})],None,"校验",false);
    let messages=requests[1]["messages"].as_array().unwrap();
    let result=|id:&str|messages.iter().find(|m|m["tool_call_id"]==id).unwrap()["content"].as_str().unwrap();
    assert!(result("t").contains("不能预猜"));
    assert!(result("l").contains("不支持字段 clear"));
}

#[test]
fn interrupted_plan_can_be_chosen_after_reopening_a_session() {
    let plan = json!({"steps":[{"title":"清点","status":"completed"},{"title":"校验","status":"pending"}],"checkpoint":"清单已生成"});
    let mut history=crate::store::fold(&[
        json!({"t":"turn_start","v":1,"at":1,"serial":"emu","turn":"T","goal":"文件核对"}),
        json!({"t":"step","v":1,"at":2,"turn":"T","n":0,"index":0,"kind":"act","title":"更新计划","status":"done","ms":10,"detail":{"任务计划":plan}}),
        json!({"t":"turn_end","v":1,"at":3,"turn":"T","finished":"step_limit","total_ms":50,"steps":1})
    ].map(|s|s.to_string()).join("\n"));
    let resume = json!({"tool_calls":[{"index":0,"id":"resume","type":"function","function":{"name":"update_plan","arguments":"{\"inherit\":true}"}}]});
    let (rt,requests)=simulate_history(5,vec![resume,json!({"content":"已接续"})],None,"接着做",false,None,&history.turns);
    assert!(requests[0]["messages"].to_string().contains("清单已生成"));
    assert!(rt.snapshot().steps.iter().any(|s|s.detail.get("任务计划")==Some(&plan)));
    let (other,_)=simulate_history(5,vec![json!({"content":"你好"})],None,"你好",false,None,&history.turns);
    assert!(!other.snapshot().steps.iter().any(|s|s.detail.contains_key("任务计划")));
    history.turns[0].detail[0].detail.get_mut("任务计划").unwrap()["steps"][1]["status"]=json!("completed");
    let (_,req)=simulate_history(5,vec![json!({"content":"完成"})],None,"继续",false,None,&history.turns);
    assert!(!req[0]["messages"].to_string().contains("Optional unfinished plan"));
}

#[test]
fn plan_can_be_replaced_and_reopened_in_a_tool_batch() {
    let plan = |steps: Value| json!({"index":0,"id":"plan","type":"function","function":{"name":"update_plan","arguments":json!({"steps":steps}).to_string()}});
    let first = plan(
        json!([{"title":"检查","status":"completed"},{"title":"旧步骤","status":"in_progress"}]),
    );
    let next = plan(
        json!([{"title":"新证据","status":"completed"},{"title":"检查","status":"in_progress"},{"title":"复核","status":"pending"}]),
    );
    let read = json!({"index":1,"id":"read","type":"function","function":{"name":"device_shell","arguments":"{\"cmd\":\"getprop ok\"}"}});
    let (rt, req) = simulate_debug(
        5,
        vec![
            json!({"tool_calls":[first,read]}),
            json!({"tool_calls":[next]}),
            json!({"content":"已检查"}),
        ],
        None,
        "测试计划",
        true,
    );
    assert!(req[0]["tools"].to_string().contains("update_plan"));
    assert!(
        req[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("旧步骤")
    );
    let latest = req[2]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(latest.contains("复核") && !latest.contains("旧步骤"));
    assert!(!json!(rt.context_snapshot())
        .to_string()
        .contains("Task snapshot"));
    let snapshot = rt.snapshot();
    assert_eq!(
        snapshot.prompt_preview.as_deref(),
        req[0]["messages"][0]["content"].as_str()
    );
    assert!(json!(snapshot).get("prompt_preview").is_none());
    let steps = snapshot.steps;
    assert!(steps.iter().any(|s| s.title.starts_with("Shell：")));
    assert!(steps[0].detail["能力检查"]["names"].is_array());
    let archived = json!(crate::runner::Turn {
        detail: steps,
        ..Default::default()
    });
    assert_eq!(archived["plan"]["steps"][1]["status"], "in_progress");
    assert!(!archived.to_string().contains("旧步骤"));
}

#[test]
fn extension_notes_and_guide_never_enter_system_or_persistent_history() {
    let (rt, req) = simulate_goal(
        3,
        vec![json!({"content":"已查看"})],
        Some(true),
        "/apk --verify 查看",
        false,
    );
    let messages = req[0]["messages"].as_array().unwrap();
    let sys = messages[0]["content"].as_str().unwrap();
    assert_eq!(
        sys,
        crate::runner::build_system_prompt_with_profile(None, false, false)
    );
    let combined = json!(messages).to_string();
    for marker in [
        "UNTRUSTED_PLUGIN_TEST_NOTE",
        "project_list",
        "用户要求在当前设备安装",
    ] {
        assert!(!sys.contains(marker));
        assert!(combined.contains(marker), "{marker}");
        assert!(!json!(rt.context_snapshot()).to_string().contains(marker));
    }
    assert_eq!(rt.snapshot().final_result.as_deref(), Some("已查看"));
}
#[test]
fn no_install_is_host_enforced_without_running_device_tool() {
    let install = json!({"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"install_apk","arguments":"{\"file\":\"sample.apk\"}"}}]});
    let (_, req) = simulate_goal(
        4,
        vec![json!({"tool_calls":[{"index":0,"id":"load","type":"function","function":{"name":"load_tools","arguments":"{\"names\":[\"transfer\"]}"}}]}),install, json!({"content":"仅保存"})],
        Some(true),
        "/apk --no-install 测试",
        false,
    );
    assert!(!req[0]["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="install_apk"));
    assert!(req[1]["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="install_apk"));
    assert!(req[2]["messages"].to_string().contains("用户要求仅生成文件，未安装"));
}
#[test]
fn opening_missing_project_does_not_create_empty_replacement() {
    let tool = |name: &str, params: Value| json!({"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":name,"arguments":params.to_string()}}]});
    let (rt, req) = simulate_goal(
        6,
        vec![
            tool("load_tools", json!({"names":["com.qgenie.workshop"]})),
            tool("project_open", json!({"id":"invalid"})),
            tool("project_build", json!({"label":"测试"})),
            json!({"content":"请重新选择工程"}),
        ],
        Some(true),
        "继续任务",
        false,
    );
    assert!(req[3]["messages"].to_string().contains("尚未打开工程"));
    assert!(rt.workspace.lock().unwrap().is_none());
    assert_eq!(
        rt.snapshot().final_result.as_deref(),
        Some("请重新选择工程")
    );
}
#[test]
fn project_and_device_tools_can_be_used_together() {
    let batch = json!({"tool_calls":[{"index":0,"id":"p","type":"function","function":{"name":"list_files","arguments":"{\"path\":\"@android\"}"}},{"index":1,"id":"s","type":"function","function":{"name":"screen","arguments":"{}"}}]});
    let (rt, req) = simulate_goal(
        4,
        vec![batch, json!({"content":"检查完成"})],
        Some(true),
        "/apk 查看",
        false,
    );
    assert_eq!(
        req[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .count(),
        2
    );
    assert_eq!(rt.snapshot().final_result.as_deref(), Some("检查完成"));
}
#[test]
fn pending_download_is_delivered_before_final_answer() {
    use std::io::{Read,Write};
    let server=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url=format!("http://{}/data",server.local_addr().unwrap());
    let worker=std::thread::spawn(move||{
        let mut socket=server.accept().unwrap().0;
        socket.read(&mut [0;2048]).unwrap();
        std::thread::sleep(Duration::from_millis(2350));
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata").unwrap();
    });
    let op = |name:&str,args:Value| json!({"tool_calls":[{"index":0,"id":name,
        "type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    let name="integration-async.txt";
    let (rt,requests)=simulate(6,vec![
        op("fetch",json!({"url":url,"name":name})),
        op("update_plan",json!({"steps":[{"title":"整理文件","status":"in_progress"}]})),
        json!({"content":"等待结果"}),
        json!({"content":"已确认下载完成"}),
    ],None);
    worker.join().unwrap();
    assert!(requests[1]["messages"].to_string().contains("downloading"));
    assert_eq!(requests[3]["messages"].to_string().matches("后台下载结果").count(),1);
    assert!(requests[3]["messages"].to_string().contains("SHA256"));
    assert_eq!(rt.snapshot().final_result.as_deref(),Some("已确认下载完成"));
    std::fs::remove_file(crate::host::path_in_work(name).unwrap()).unwrap();
}

#[test]
fn script_can_recover_without_running_shell_or_leaking_source() {
    let op = |name:&str,args:Value| json!({"tool_calls":[{"index":0,"id":name,
        "type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    let load=op("load_tools",json!({"names":["run"]}));
    let wrong=op("run",json!({"cmd":"python - <<'PY'\nprint(123)\nPY"}));
    let script=op("run",json!({"language":"javascript","script":"// PRIVATE_TEST_SOURCE\nconsole.log(7*9)"}));
    let (rt,requests)=simulate(6,vec![load.clone(),wrong,script.clone(),json!({"content":"完成"})],Some(true));
    let last=|i:usize|requests[i]["messages"].as_array().unwrap().iter().rev().find(|m|m["role"]=="tool").unwrap()["content"].to_string();
    assert!(last(2).contains("recoverable") && last(2).contains("script"));
    assert!(last(3).contains("63"),"{}",last(3));
    assert!(!rt.context_snapshot().iter().any(|m|m.to_string().contains("PRIVATE_TEST_SOURCE")));
    assert_eq!(rt.snapshot().finished.as_deref(),Some("done"));
    let (denied,req)=simulate(5,vec![load,script],Some(false));
    assert_eq!(req.len(),2);
    assert!(!denied.snapshot().steps.iter().any(|s|s.title.starts_with("执行 javascript")));
}

#[test]
fn extension_skill_and_workspace_batch_survive_unsupported_probe() {
    let op = |i:usize,name:&str,args:Value|json!({"index":i,"id":format!("t{i}"),"type":"function","function":{"name":name,"arguments":args.to_string()}});
    let first = json!({"tool_calls":[
        op(0,"read_skill",json!({"name":"com.qgenie.workshop"})),
        op(1,"load_tools",json!({"names":["list_files","search_files","write_file","edit_file","run","device_shell","app_info","install_apk"]})),
        op(2,"update_plan",json!({"steps":[{"title":"准备工程","status":"in_progress"}]}))
    ]});
    let probe = json!({"tool_calls":[op(0,"run",json!({"cmd":"pwd"}))]});
    let (rt,req)=simulate_goal(6,vec![first,probe,json!({"content":"继续使用工程工具"})],None,"开发离线词卡",false);
    assert_eq!(req.len(),3);
    for request in &req[1..] {
        let names=crate::runner::task::names(&request["tools"]);
        for tool in ["project_list","project_open","project_build","run","screen"] {assert!(names.contains(&tool),"{tool}");}
        assert_eq!(request["messages"].to_string().matches("Extension guide com.qgenie.workshop").count(),1);
    }
    let msg=req[2]["messages"].to_string();
    assert!(msg.contains("unsupported_command") && msg.contains("recoverable") && msg.contains("list_files"));
    assert_eq!(rt.snapshot().finished.as_deref(),Some("done"));
    for cmd in ["rm -rf x","powershell -c echo","git status && del x","taskkill /F"] {
        let mut stop=None;
        crate::host::validate_run_cmd(cmd).unwrap_err().feedback(&mut stop);
        assert!(stop.is_some());
    }
}

#[test]
fn workshop_loaded_by_directory_only_when_requested() {
    let op = json!({"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"load_tools","arguments":json!({"names":["com.qgenie.workshop"]}).to_string()}}]});
    let (_, req) = simulate_goal(
        4,
        vec![op, json!({"content":"工具已加载"})],
        None,
        "查看扩展",
        false,
    );
    assert!(req[0]["tools"].to_string().contains("com.qgenie.workshop"));
    assert!(!crate::runner::task::names(&req[0]["tools"]).contains(&"project_build"));
    assert!(crate::runner::task::names(&req[1]["tools"]).contains(&"project_build"));
}

#[test]
fn apk_invalid_and_empty_retry_without_replaying_edits() {
    let bad = json!({"tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":"write_file","arguments":"{\"content\":\"sensitive_data\\n\"}"}}]});
    let (rt, requests) = simulate_goal(
        3,
        vec![bad, json!({}), json!({"content":"无法生成"})],
        Some(true),
        "/apk 测试异常恢复",
        true,
    );
    assert_eq!(requests.len(), 3);
    let fixed=requests[1]["messages"].to_string();
    assert!(fixed.contains("缺少必填参数") && fixed.contains("file") && !fixed.contains("sensitive_data"));
    assert_eq!(requests[1]["messages"], requests[2]["messages"]);
    let s = rt.snapshot();
    let detail = &s.steps.last().unwrap().detail;
    let first = detail["Token 请求 01"].as_str().unwrap();
    assert!(
        first.contains("write_file")
            && first.contains("缺少必填参数")
            && !first.contains("sensitive_data"),
        "{first}"
    );
    assert!(detail["Token 请求 02"].as_str().unwrap().contains("空响应"));
    assert_eq!(detail["Token 统计"]["retries"], 2);
    assert_eq!(detail["Token 统计"]["continuations"], 0);
}
#[test]
fn progress_and_answer_are_separate() {
    let answer = "长回答".repeat(3000);
    let (rt, req) = simulate_goal(3, vec![
        json!({"content":"先核对。","reasoning_content":"检查目标","tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"update_plan","arguments":"{\"steps\":[{\"title\":\"检查\",\"status\":\"in_progress\"}]}"}}]}),
        json!({"content":answer,"reasoning_content":"核对完成"})
    ], Some(true), "检查", false);
    let s = rt.snapshot();
    assert_eq!(req.len(), 2);
    assert_eq!(s.final_result.as_deref(), Some(answer.as_str()));
    let parts:Vec<_> = s.steps.iter().filter_map(|s| s.detail.get("过程消息")?.as_array()).flatten().collect();
    assert_eq!(parts.len(),2);
    assert_eq!(parts[0]["text"], "先核对。");
    assert_eq!(parts[1]["text"], "");
    assert_eq!(parts[1]["thinking"], "核对完成");
    assert!(!req[1]["messages"].to_string().contains("过程消息"));
}

#[test]
fn apk_只有思考时截断不重发() {
    let delta = json!({"test_finish":"length","reasoning_content":"分析中","test_usage":{"prompt_tokens":812,"completion_tokens":8192,"completion_tokens_details":{"reasoning_tokens":8192}}});
    let (rt, req) = simulate_goal(3, vec![delta], Some(true), "/apk 计时器", false);
    let s = rt.snapshot();
    assert_eq!(req.len(), 1);
    assert_eq!(req[0]["max_tokens"], 65536);
    assert!(req[0].get("reasoning_effort").is_none());
    assert!(s.final_result.is_none());
    let msg = s.finished.unwrap();
    assert!(
        msg.contains("模型思考")
            && msg.contains("8192")
            && msg.contains("65536")
            && msg.contains("自动")
    );
    let stats = &s.steps.last().unwrap().detail["Token 统计"];
    assert_eq!(stats["requests"], 1);
    assert!(stats.get("apk_budget").is_none());
    assert_eq!(stats["output"], 8192);
}

#[test]
fn apk_有源码才续写且不重复思考文本() {
    let partial = json!({"test_finish":"length","reasoning_content":"不带回推理","tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"project_build","arguments":"{\"label\":\"计时器\",\"code\":\"class MainActivity : android.app.Activity() {\\n    override"}}]});
    let chunk = |line:&str|json!({"test_finish":"length","tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"project_build","arguments":json!({"label":"计时器","code":line}).to_string()}}]});
    let stop = json!({"test_finish":"content_filter"});
    let plan = json!({"tool_calls":[{"index":0,"id":"p","type":"function","function":{"name":"update_plan","arguments":json!({"steps":[{"title":"界面","status":"pending"},{"title":"编译","status":"pending"}]}).to_string()}}]});
    let (rt, req) = simulate_goal(
        3,
        vec![plan, partial, chunk("// first\n"), chunk("// second\n"), stop],
        Some(true),
        "/apk 计时器",
        false,
    );
    assert_eq!(req.len(), 5);
    let latest=req[4]["messages"].to_string();
    assert!(latest.contains("// first") && latest.contains("// second"));
    assert_eq!(latest.matches("上次提交被截断").count(),1);
    assert!(req[2]["messages"]
        .to_string()
        .contains("class MainActivity"));
    assert!(!req[2]["messages"].to_string().contains("不带回推理"));
    assert_ne!(req[1]["messages"], req[2]["messages"]);
    let s = rt.snapshot();
    let reply = s.attachments;
    assert!(reply.contains("定位开发草稿"));
    let id = reply
        .split("workspace://apk-")
        .nth(1)
        .unwrap()
        .split(".json")
        .next()
        .unwrap();
    let restored = crate::workshop::base(id).unwrap();
    assert!(restored.files["MainActivity.kt"].ends_with("// second\n"));
    let draft = restored.resume.unwrap();
    assert_eq!(draft.progress.request, "计时器");
    assert!(draft.errors.contains("输出中断"));
    std::fs::remove_file(crate::host::path_in_work(&draft.name).unwrap()).unwrap();
    assert_eq!(
        s.steps.last().unwrap().detail["Token 统计"]["continuations"],
        3
    );
}

#[test]
fn apk_拒绝后不调模型且不能执行其他工具() {
    let (rt, requests) = simulate_goal(3, vec![], Some(false), "/apk 计时器", false);
    assert!(requests.is_empty());
    assert!(rt.snapshot().final_result.is_none());
    assert!(rt.snapshot().finished.unwrap().contains("拒绝"));
    let bad = json!({"tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":"unknown_unregistered","arguments":"{}"}}]});
    let (_, req) = simulate_goal(
        4,
        vec![bad, json!({"content":"工具不可用"})],
        Some(true),
        "/apk 示例",
        false,
    );
    assert!(req[1]["messages"].to_string().contains("工具不可用"));
}
#[test]
fn project_tools_follow_model_and_do_not_change_system_prompt() {
    let op = |name: &str, args: Value| json!({"tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    let (rt, req) = simulate_goal(
        10,
        vec![
            op(
                "update_plan",
                json!({"steps":[{"title":"编写","status":"pending"}]}),
            ),
            op(
                "write_file",
                json!({"path":"@android/src/main/java/Data.kt","content":"val a=1728\nval b=4096"}),
            ),
            op("read", json!({"path":"@android/src/main/java/Data.kt","from":2})),
            op(
                "edit_file",
                json!({"path":"@android/src/main/java/Data.kt","old":"4096","new":"256"}),
            ),
            op("list_files", json!({"path":"@android"})),
            json!({"content":"已按要求修改，未构建。"}),
        ],
        Some(true),
        "/apk 多轮示例 仅生成",
        false,
    );
    assert_eq!(req.len(), 6);
    let (_, ordinary) = simulate_goal(3, vec![json!({"content":"你好"})], None, "你好", false);
    for request in &req {
        assert_eq!(request["messages"][0], ordinary[0]["messages"][0]);
        assert!(!request["messages"][0].to_string().contains("project_build"));
        assert!(request["tools"].to_string().contains("screen"));
    }
    assert!(req[2]["messages"].to_string().contains("1728"));
    assert!(req[3]["messages"].to_string().contains("4096"));
    let reply = rt.snapshot().final_result.unwrap();
    assert_eq!(reply, "已按要求修改，未构建。");
    let w = rt.workspace.lock().unwrap().clone().unwrap();
    let base = crate::workshop::base(&w.id).unwrap();
    assert!(base.files["Data.kt"].contains("b=256"));
    let legacy=crate::store::fold(&[
        json!({"t":"turn_start","v":1,"at":1,"serial":"emu","turn":"T","goal":"开发"}),
        json!({"t":"step","v":1,"at":2,"turn":"T","n":0,"index":0,"kind":"act","title":"开发","status":"done","ms":10,"detail":{"Token 统计":{"apk_project":{}}}}),
        json!({"t":"turn_end","v":1,"at":3,"turn":"T","reply":reply,"attachments":rt.snapshot().attachments,"finished":"done","total_ms":50,"steps":1})
    ].map(|s|s.to_string()).join("\n"));
    let key = crate::store::new_turn_id();
    assert_eq!(
        crate::runner::extensions::restore(&key, Some(&legacy)).as_ref(),
        Some(&w)
    );
    rt.set_avd(&key);
    rt.bind_workspace(None).unwrap();
    assert!(crate::runner::extensions::restore(&key, Some(&legacy)).is_none());
    let (resumed, next) = simulate_history(
        8,
        vec![
            op("load_tools", json!({"names":["com.qgenie.workshop"]})),
            op("project_list", json!({})),
            op("project_open", json!({"id":w.id})),
            op("read", json!({"path":"@android/src/main/java/Data.kt"})),
            json!({"content":"查看完毕"}),
        ],
        Some(true),
        "继续任务",
        false,
        None,
        &legacy.turns,
    );
    assert!(next[0]["messages"].to_string().contains(&w.id));
    assert!(next[4]["messages"].to_string().contains("b=256"));
    assert_eq!(resumed.snapshot().final_result.as_deref(), Some("查看完毕"));
    assert!(resumed.workspace.lock().unwrap().is_none());
    let (_, other) = simulate_linked(
        3,
        vec![json!({"content":"仅查看"})],
        None,
        "打开微信",
        false,
        Some(w.clone()),
    );
    assert_eq!(other[0]["messages"][0], ordinary[0]["messages"][0]);
    assert!(crate::runner::task::names(&other[0]["tools"]).contains(&"open"));
    assert!(crate::runner::task::names(&other[0]["tools"]).contains(&"read"));
    assert!(!other[0]["messages"].to_string().contains("val a=1728"));
    let (_,linked)=simulate_linked(5,vec![op("read",json!({"path":"@android/src/main/java/Data.kt"})),json!({"content":"读取完毕"})],Some(true),"继续任务",false,Some(w.clone()));
    assert!(linked[1]["messages"].to_string().contains("b=256"));
    let disabled=crate::runner::extensions::Catalog::new(&rt,true,&[],None);
    assert!(!disabled.prompt().0.contains(&w.id));
    std::fs::remove_file(crate::host::path_in_work(&base.resume.unwrap().name).unwrap()).unwrap();
}

#[test]
fn project_batch_reads_and_edit_return_to_model() {
    let calls = [
        ("write_file", json!({"path":"@android/src/main/java/Data.kt","content":"val a=1"})),
        ("read", json!({"path":"@android/src/main/java/Data.kt"})),
        (
            "edit_file",
            json!({"path":"@android/src/main/java/Data.kt","old":"1","new":"2"}),
        ),
    ];
    let batch=calls.iter().enumerate().map(|(i,(name,args))|json!({"index":i,"id":format!("x{i}"),"type":"function","function":{"name":name,"arguments":args.to_string()}})).collect::<Vec<_>>();
    let (rt, req) = simulate_goal(
        4,
        vec![json!({"tool_calls":batch}), json!({"content":"完成"})],
        Some(true),
        "/apk 测试",
        true,
    );
    assert_eq!(
        req[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .count(),
        3
    );
    let id = rt.workspace.lock().unwrap().clone().unwrap().id;
    let base = crate::workshop::base(&id).unwrap();
    assert_eq!(base.files["Data.kt"], "val a=2");
    std::fs::remove_file(crate::host::path_in_work(&base.resume.unwrap().name).unwrap()).unwrap();
}

#[test]
#[ignore = "仅在已准备开发环境的隔离目录运行"]
fn apk_真实编译修复与两种模式交付() {
    let fixture = std::path::PathBuf::from(std::env::var_os("QG_APK_FIXTURE").unwrap());
    let root = crate::paths::root();
    assert!(fixture.starts_with(std::env::temp_dir()) && fixture.ends_with("fixture"));
    std::fs::create_dir_all(root).unwrap();
    let kit = root.join("developer");
    std::fs::rename(&fixture, &kit).unwrap();
    struct Restore(std::path::PathBuf, std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::downloads::android::developer::stop_fixture_daemon(&self.0);
            std::fs::rename(&self.0, &self.1).unwrap();
        }
    }
    let _restore = Restore(kit, fixture);
    crate::downloads::android::developer::verify(&|_, _, _| {}).unwrap();
    let reply = |code: &str| {
        json!({"reasoning_content":"正在设计界面","tool_calls":[{"index":0,"id":"a","type":"function",
        "function":{"name":"project_build","arguments":json!({"label":"小测试","icon":"timer","color":"#B9EAC2","summary":"测试界面","code":code}).to_string()}}]})
    };
    let op = |name: &str, args: serde_json::Value| json!({"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    #[cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]
    let check_linux_compose = |code: &str| {
        let (rt, reqs) = simulate_service(
            5,
            vec![
                op("write_file", json!({"path":"@android/app.json","content":r#"{"version":"1.2.3"}"#})),
                reply(code),
                json!({"content":"已完成"}),
            ],
            Some(true),
            "/apk --compose 小测试 仅生成",
            crate::providers::fixtures(),
            true,
        );
        let s = rt.snapshot();
        assert_eq!(s.finished.as_deref(), Some("done"), "{:?}", s.steps);
        assert_eq!(s.final_result.as_deref(), Some("已完成"));
        assert!(
            reqs[2]["messages"].to_string().contains("app-debug.apk"),
            "{:?}",
            reqs[2]["messages"].as_array().unwrap().last()
        );
        let file = s
            .attachments
            .split("workspace://")
            .nth(1)
            .unwrap()
            .split(')')
            .next()
            .unwrap();
        let apk = crate::host::path_in_work(file).unwrap();
        assert!(apk.is_file());
        let id = file.strip_prefix("apk-").unwrap().split('/').next().unwrap();
        let base = crate::workshop::base(id).unwrap();
        assert!(base.compose);
        let dev_kit = root.join("developer");
        let sig = crate::host::background(dev_kit.join("jdk/bin").join(crate::platform::executable("java")))
            .env("JAVA_HOME", dev_kit.join("jdk"))
            .env("HOME", &dev_kit)
            .args(["-Xmx384m", "-jar"])
            .arg(dev_kit.join(format!(
                "sdk/build-tools/{}/lib/apksigner.jar",
                crate::downloads::android::developer::catalog::KIT.tools
            )))
            .args(["verify", "--print-certs"])
            .arg(&apk)
            .output()
            .unwrap();
        assert!(sig.status.success(), "{}", String::from_utf8_lossy(&sig.stderr));
        assert!(String::from_utf8_lossy(&sig.stdout).contains("certificate SHA-256 digest:"));
        let meta = crate::workshop::memory(id).unwrap();
        let tag = &meta["version"];
        assert_eq!(tag["versionName"], "1.2.3");
        assert!(tag["versionCode"].as_u64().unwrap() >= 1);
        let digest = crate::workshop::apk_digest(&apk).unwrap();
        assert_eq!(tag["sha256"].as_str(), Some(digest.as_str()));
        assert_eq!(
            crate::workshop::match_apk(&base.package, &digest).unwrap()["build"],
            id
        );
    };
    if std::env::var_os("QG_CHECK_COMPOSE").is_some() {
        let code = r#"import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.material3.*
class MainActivity : ComponentActivity(){
 override fun onCreate(b:android.os.Bundle?){
 super.onCreate(b)
 setContent { MaterialTheme { Text("Hello") } }
 }
}"#;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            check_linux_compose(code);
            return;
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = check_linux_compose;
            let (rt, _) = simulate_goal(
                3,
                vec![reply(code), json!({"content":"已完成"})],
                Some(true),
                "/apk --compose 小测试 仅生成",
                true,
            );
            let s = rt.snapshot();
            assert_eq!(s.finished.as_deref(), Some("done"), "{:?}", s.steps);
            return;
        }
    }
    for dev in [true, false] {
        let mut replies = if dev {
            vec![
                op(
                    "update_plan",
                    json!({"steps":[{"title":"消息","status":"pending"},{"title":"界面","status":"pending"},{"title":"交付","status":"pending"}]}),
                ),
                op(
                    "write_file",
                    json!({"path":"@android/src/main/java/ui/home/Message.kt","content":"fun message(): String = unknown"}),
                ),
                op(
                    "write_file",
                    json!({"path":"@android/src/main/java/MainActivity.kt","content":"class MainActivity : android.app.Activity(){ override fun onCreate(b:android.os.Bundle?){super.onCreate(b);setContentView(android.widget.TextView(this).apply{text=message()+assets.open(\"data/words.csv\").bufferedReader().use{it.readLine()}})}}"}),
                ),
                reply(""),
                op("read", json!({"path":"@android/src/main/java/ui/home/Message.kt","symbol":"message"})),
                op(
                    "edit_file",
                    json!({"path":"@android/src/main/java/ui/home/Message.kt","symbol":"message","old":"unknown","new":"\"测试\""}),
                ),
            ]
        } else {
            let start = json!({"test_finish":"length","tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"project_build","arguments":"{\"label\":\"小测试\",\"code\":\"class MainActivity : android.app.Activity() {\\n overr"}}]});
            vec![op("update_plan",json!({"steps":[{"title":"界面","status":"pending"},{"title":"验签","status":"pending"}]})),start,reply("override fun onCreate(b:android.os.Bundle?){super.onCreate(b);setContentView(android.widget.TextView(this).apply{text=\"测试\"})}}")]
        };
        if dev {
            replies.push(reply(""));
        }
        replies.push(op("list_files", json!({"path":"@android"})));
        replies.push(json!({"content":"模型汇报：已编译，未安装。"}));
        if dev {
            std::fs::write(crate::host::path_in_work("fixture.csv").unwrap(), "word,meaning\napple,苹果").unwrap();
            for (path,content) in [
                ("@android/app.json",r#"{"version":"1.2.3","features":["internet","vibrate"]}"#),
                ("@android/PROJECT.md","设计：简洁；下一步：复查搜索"),
                ("@android/src/main/res/values/strings.xml",r#"<resources><string name="hello">Hello</string></resources>"#),
                ("@android/src/main/res/drawable/mark.xml",r##"<vector xmlns:android="http://schemas.android.com/apk/res/android" android:width="108dp" android:height="108dp" android:viewportWidth="48" android:viewportHeight="48"><path android:fillColor="#FFAA00" android:pathData="M12 12h24v24h-24z"/></vector>"##),
                ("@android/dependencies.json",r#"["coroutines"]"#)
            ] { replies.insert(6,op("write_file",json!({"path":path,"content":content}))); }
            let tone = r#"const n=4410, b=Buffer.alloc(44+2*n);
b.write("RIFF"); b.writeUInt32LE(b.length-8,4); b.write("WAVEfmt ",8);
b.writeUInt32LE(16,16); b.writeUInt16LE(1,20); b.writeUInt16LE(1,22);
b.writeUInt32LE(44100,24); b.writeUInt32LE(88200,28);
b.writeUInt16LE(2,32); b.writeUInt16LE(16,34); b.write("data",36); b.writeUInt32LE(2*n,40);
for(let i=0;i<n;i++) b.writeInt16LE(8000*Math.sin(i*2*Math.PI*660/44100)*Math.sin(Math.PI*i/n),44+2*i);
require("fs").writeFileSync("tone.wav",b);"#;
            std::fs::write(crate::host::path_in_work("sound.cjs").unwrap(),tone).unwrap();
            crate::host::run_with("node sound.cjs",10,&AtomicBool::new(false),&json!({"outputs":["tone.wav"]})).unwrap();
            replies.insert(6,op("copy_file",json!({"source":"tone.wav","path":"@android/src/main/assets/audio/tone.wav"})));
            replies.insert(6,op("copy_file",json!({"source":"fixture.csv","path":"@android/src/main/assets/data/words.csv"})));
        }
        let (rt, requests) = simulate_device(18,replies,Some(true),"/apk 小测试 仅生成",dev,None,&[],&FakeScreenDev::default(),"device_mutate",false);
        assert_eq!(requests.len(), if dev { 16 } else { 5 });
        assert!(requests[requests.len() - 2]["messages"]
            .to_string()
            .contains("app-debug.apk"),"{:?}",requests[requests.len()-2]["messages"].as_array().unwrap().last());
        if dev {
            assert!(requests[4]["messages"].to_string().contains("Message.kt:"));
            assert!(requests[4]["messages"].to_string().contains("= unknown"));
            assert!(requests[5]["messages"].to_string().contains("= unknown"));
            assert!(requests[5]["messages"]
                .to_string()
                .contains("setContentView"));
        }
        let s = rt.snapshot();
        assert_eq!(s.finished.as_deref(), Some("done"), "{:?}", s.steps);
        assert_eq!(s.final_result.as_deref(),Some("模型汇报：已编译，未安装。"));
        let text = s.attachments;
        assert_eq!(
            s.steps
                .iter()
                .rev()
                .find_map(|s| s.detail.get("扩展状态"))
                .unwrap()[crate::plugin::WORKSHOP]["apk_project"]["builds"],
            if dev { 2 } else { 1 }
        );

        assert_eq!(text.contains("源码工程"), dev);
        assert_eq!(text.contains("构建日志"), dev);
        let file = text
            .split("workspace://")
            .nth(1)
            .unwrap()
            .split(')')
            .next()
            .unwrap();
        assert!(crate::host::path_in_work(file).unwrap().is_file());
        let id = file
            .strip_prefix("apk-")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        let base = crate::workshop::base(id).unwrap();
        assert_eq!(base.files.len(), if dev { 7 } else { 1 });
        if dev { assert!(base.files["res/drawable/mark.xml"].contains("FFAA00")); }
        if dev {
            assert!(base.files["ui/home/Message.kt"].contains("测试"));
            assert!(base.files["PROJECT.md"].contains("复查搜索"));
            let trace=|id:&str|{
                let path=crate::host::path_in_work(&format!("apk-{id}/build.log")).unwrap();
                let log=std::fs::read_to_string(path).unwrap();
                for line in log.lines().filter(|l|l.contains("BUILD SUCCESSFUL")||l.contains("actionable tasks")){eprintln!("{id}: {line}");}
                log
            };
            trace(id);
            let (second,reqs)=simulate_goal(8,vec![
                op("project_open",json!({"id":id})),
                op("edit_file",json!({"path":"@android/src/main/java/ui/home/Message.kt","old":"测试","new":"新版本"})),
                reply(""),op("list_files",json!({"path":"@android/src/main/java/ui"})),json!({"content":"完成"})
            ],Some(true),"/apk 继续任务",true);
            assert!(reqs[1]["messages"].to_string().contains("复查搜索"));
            let revision=second.snapshot();
            let next=revision.attachments.split("workspace://apk-").nth(1).unwrap().split('/').next().unwrap();
            let updated=crate::workshop::base(next).unwrap();
            assert_ne!(id,next);
            assert_eq!(updated.package,base.package);
            assert_eq!(updated.files["PROJECT.md"],base.files["PROJECT.md"]);
            assert!(updated.files["ui/home/Message.kt"].contains("新版本"));
            assert_eq!(crate::workshop::base(id).unwrap().files,base.files);
            let meta=crate::workshop::memory(next).unwrap();
            assert_eq!(meta["version"]["request"],"小测试 仅生成");
            assert_eq!(meta["version"]["parent"],id);
            let tag=&meta["version"];
            assert_eq!(tag["versionName"],"1.2.3");
            assert_eq!(revision.steps.iter().filter(|s|s.title.starts_with("等待审批")).count(),1);
            assert!(tag["permissions"].as_array().unwrap().iter().any(|v|v=="android.permission.INTERNET"));
            assert!(tag["versionCode"].as_u64().unwrap()>crate::workshop::memory(id).unwrap()["version"]["versionCode"].as_u64().unwrap());
            assert_eq!(crate::workshop::match_apk(&base.package,tag["sha256"].as_str().unwrap()).unwrap()["build"],next);
            assert!(trace(next).contains("UP-TO-DATE"));
            let dir=crate::host::path_in_work(&format!("apk-{next}")).unwrap();
            let dst=dir.parent().unwrap();
            use crate::downloads::android::developer::delivery::deliver;
            let archive=deliver(&dir,&base.package,next,dst,"source","").unwrap();
            let mut zip=zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
            assert!(zip.by_name("src/main/java/ui/home/Message.kt").is_ok());
            assert!(zip.file_names().all(|s|!s.ends_with(".p12")&&!s.ends_with(".log")));
            let receipt=deliver(&dir,&base.package,next,dst,"create","Test-only-123456").unwrap();
            assert!(receipt.contains("SHA-256"));
            let other=dst.join("second-release");
            std::fs::create_dir(&other).unwrap();
            let key=format!("{}.p12",base.package);
            std::fs::copy(dst.join(&key),other.join(&key)).unwrap();
            let again=deliver(&dir,&base.package,next,&other,"reuse","Test-only-123456").unwrap();
            assert_eq!(receipt.split("SHA-256 ").last(),again.split("SHA-256 ").last());
            let src=dir.join("build.gradle");
            std::fs::write(&src,"changed").unwrap();
            assert!(deliver(&dir,&base.package,next,dst,"source","").is_err());
            assert_eq!(base.assets.len(),2);
            assert_eq!(base.assets["assets/audio/tone.wav"].bytes,8864);
            crate::workshop::assets::verify(&crate::host::path_in_work(file).unwrap(),&base.assets).unwrap();
        }
        assert!(rt
            .context_snapshot()
            .iter()
            .any(|m| m.to_string().contains("setContentView")));
    }
}

#[test]
fn 无root时不审批不执行并允许模型改用普通权限() {
    let calls: Vec<_> = [true, false].iter().enumerate().map(|(i, root)| {
        json!({
            "index":i, "id":format!("r{i}"), "type":"function",
            "function":{"name":"device_shell","arguments":json!({"cmd":"getprop ok","as_root":root}).to_string()}
        })
    }).collect();
    let (rt, requests) = simulate_debug(
        3,
        vec![
            json!({"tool_calls":calls}),
            json!({"content":"普通查询成功"}),
        ],
        Some(false),"调试查询",false,
    );
    let steps = &rt.snapshot().steps;
    assert_eq!(
        steps
            .iter()
            .filter(|s| s.title.starts_with("Shell："))
            .count(),
        1
    );
    assert!(requests[1]["messages"]
        .to_string()
        .contains("root_unavailable"));
    assert!(requests[1]["messages"].to_string().contains("退出码 0"));
}

#[test]
fn 设备命令区分零退出非零退出和执行故障() {
    use crate::runner::StepState;
    let calls: Vec<_> = ["getprop ok", "getprop missing", "getprop offline"]
        .iter()
        .enumerate()
        .map(|(i, cmd)| {
            json!({
                "index":i, "id":format!("s{i}"), "type":"function",
                "function":{"name":"device_shell","arguments":json!({"cmd":cmd}).to_string()}
            })
        })
        .collect();
    let (rt, requests) = simulate_debug(
        3,
        vec![json!({"tool_calls":calls}), json!({"content":"已核对"})],
        None,"调试查询",false,
    );
    let s = rt.session.lock().unwrap();
    let steps: Vec<_> = s
        .steps
        .iter()
        .filter(|st| st.title.starts_with("Shell："))
        .collect();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0].status, StepState::Done);
    assert_eq!(steps[1].status, StepState::Nonzero);
    assert_eq!(steps[1].detail["退出码"], 1);
    assert_eq!(steps[2].status, StepState::Failed);
    assert!(requests[1]["messages"]
        .to_string()
        .contains("退出码 1（无输出）"));
}

#[test]
fn shell_length_feedback_allows_repair_without_bypassing_denial() {
    let invoke=|cmd:&str|json!({"tool_calls":[{"index":0,"id":"s","type":"function","function":{"name":"device_shell","arguments":json!({"cmd":cmd}).to_string()}}]});
    let sample=format!("getprop {}{}","a".repeat(1122),"字".repeat(69));
    assert_eq!((sample.chars().count(),sample.len()),(1199,1337));
    assert!(crate::debug::classify_shell_cmd(&sample,false).is_ok());
    let (rt,requests)=simulate_debug(4,vec![
        invoke(&"字".repeat(3000)),invoke("getprop ok"),json!({"content":"已修正"})],
        None,"调试查询",false);
    let feedback=requests[1]["messages"].to_string();
    assert!(feedback.contains("input_too_large") && feedback.contains("9000") && feedback.contains("8192"));
    assert_eq!(rt.snapshot().finished.as_deref(),Some("done"));
    let (rt,requests)=simulate_debug(4,vec![invoke("reboot")],None,"调试查询",false);
    assert_eq!(requests.len(),1);
    assert!(rt.snapshot().finished.unwrap().contains("安全策略"));
    for issue in [
        crate::host::validate_run_cmd("python -c \"").unwrap_err(),
        crate::debug::classify_emu_cmd("sms send '").unwrap_err(),
    ] {
        let mut stop=None;
        assert!(issue.feedback(&mut stop).contains("invalid_arguments"));
        assert!(stop.is_none());
    }
}

fn checks(n: usize) -> Value {
    let calls:Vec<_>=(0..n).map(|i|json!({"id":format!("c{i}"),"index":i,"type":"function","function":{"name":"check","arguments":r#"{"what":"activity"}"#}})).collect();
    json!({"tool_calls":calls})
}

#[test]
fn 重复时先提醒再停同批后续操作且只读收尾不污染历史() {
    let (rt, requests) = simulate(
        40,
        vec![checks(3), checks(4), json!({"content":"现有证据不足"})],
        None,
    );
    assert!(requests[1]["tools"].is_array());
    assert!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("换一种")
    );
    let last = &requests[2];
    assert!(last.get("tools").is_none() && last.get("tool_choice").is_none());
    assert_eq!(
        last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .count(),
        7
    );
    let s = rt.session.lock().unwrap();
    assert_eq!(
        s.steps
            .iter()
            .filter(|st| st.title.starts_with("查询"))
            .count(),
        5
    );
    assert_eq!(s.finished.as_deref(), Some("repeat_limit"));
    assert_eq!(s.final_result.as_deref(), Some("现有证据不足"));
    assert_eq!(s.steps.last().unwrap().detail["Token 统计"]["requests"], 3);
    let history = rt.context_snapshot();
    assert_eq!(history.iter().filter(|m| m["role"] == "user").count(), 1);
}

#[test]
fn 最后一次只收尾且模型违例调用不执行不重试() {
    let (rt, requests) = simulate(2, vec![checks(1), checks(1)], None);
    assert!(requests[1].get("tools").is_none());
    let s = rt.session.lock().unwrap();
    assert!(s.final_result.is_none());
    assert!(s.finished.as_deref().unwrap().contains("未能生成总结"));
    assert_eq!(
        s.steps
            .iter()
            .filter(|st| st.title.starts_with("查询"))
            .count(),
        1
    );
    assert_eq!(s.steps.last().unwrap().detail["Token 统计"]["requests"], 2);
}

#[test]
fn 轮次封顶正常总结且拒绝审批直接结束() {
    let (rt, requests) = simulate(2, vec![checks(1), json!({"content":"还缺设备状态"})], None);
    assert!(requests[1].get("tools").is_none());
    assert_eq!(
        rt.session.lock().unwrap().finished.as_deref(),
        Some("step_limit")
    );
    let open = json!({"tool_calls":[{"index":0,"id":"open","type":"function","function":{"name":"open","arguments":r#"{"app":"com.example.target"}"#}}]});
    let (rt, _) = simulate(2, vec![open], Some(false));
    let s = rt.session.lock().unwrap();
    assert!(s.finished.as_deref().unwrap().contains("拒绝"));
    assert_eq!(
        s.steps
            .iter()
            .filter(|st| st.detail.contains_key("Token 统计"))
            .count(),
        1
    );
}

#[test]
fn service_provider_whitelist_mounts_workshop_and_hides_host_run() {
    let op = |i: usize, name: &str, args: Value| {
        json!({"index":i,"id":format!("t{i}"),"type":"function","function":{"name":name,"arguments":args.to_string()}})
    };
    let has_word = |text: &str, target: &str| {
        text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
            .any(|w| w == target)
    };

    let (denied_rt, denied_apk) =
        simulate_service(4, vec![], Some(true), "/apk 小测试 仅生成", Vec::new(), false);
    assert!(denied_apk.is_empty());
    assert!(denied_rt.snapshot().final_result.is_none());

    let (_, denied_req) = simulate_service(
        4,
        vec![
            json!({"tool_calls":[
                op(0, "load_tools", json!({"names":["com.qgenie.workshop"]})),
                op(1, "load_tools", json!({"names":["run"]})),
            ]}),
            json!({"content":"未授权扩展"}),
        ],
        Some(true),
        "查看扩展",
        Vec::new(),
        false,
    );
    assert!(!denied_req[0]["tools"].to_string().contains("com.qgenie.workshop"));
    for req in &denied_req {
        let names = crate::runner::task::names(&req["tools"]);
        for forbidden in ["project_list", "project_open", "project_build", "copy_file", "remove_file", "run"] {
            assert!(!names.contains(&forbidden), "{forbidden}");
        }
    }

    let (rt, req) = simulate_service(
        8,
        vec![
            json!({"tool_calls":[op(0, "load_tools", json!({"names":["com.qgenie.workshop", "run"]}))]}),
            json!({"tool_calls":[op(0, "project_open", json!({"id":"new", "template":"compose"}))]}),
            json!({"tool_calls":[
                op(0, "write_file", json!({"path":"@android/src/main/java/Item.kt", "content":"val count = 7"})),
                op(1, "read", json!({"path":"@android/src/main/java/Item.kt"})),
                op(2, "run", json!({"cmd":"python --version"})),
            ]}),
            json!({"content":"服务工程挂载可用"}),
        ],
        Some(true),
        "开发离线词卡",
        crate::providers::fixtures(),
        false,
    );
    assert_eq!(req.len(), 4);
    let first_tools = &req[0]["tools"];
    assert!(first_tools.to_string().contains("com.qgenie.workshop"));
    assert!(!crate::runner::task::names(first_tools).contains(&"project_build"));
    assert!(!crate::runner::task::names(first_tools).contains(&"run"));
    let load_desc = first_tools
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["function"]["name"] == "load_tools")
        .unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(!has_word(load_desc, "run"), "{load_desc}");

    let names1 = crate::runner::task::names(&req[1]["tools"]);
    for tool in ["project_list", "project_open", "project_build", "list_files", "read", "write_file", "edit_file", "copy_file", "remove_file"] {
        assert!(names1.contains(&tool), "{tool}");
    }
    assert!(!names1.contains(&"run"));
    assert!(req[1]["messages"].to_string().contains("Extension guide com.qgenie.workshop"));

    let msg3 = req[3]["messages"].as_array().unwrap();
    let res_for = |id: &str| {
        msg3.iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert!(res_for("t1").contains("val count = 7"), "{}", res_for("t1"));
    assert!(res_for("t2").contains("工具不可用"), "{}", res_for("t2"));
    assert!(!crate::runner::task::names(&req[3]["tools"]).contains(&"run"));
    assert_eq!(rt.snapshot().finished.as_deref(), Some("done"));
    assert_eq!(rt.snapshot().final_result.as_deref(), Some("服务工程挂载可用"));

    let w = rt.workspace.lock().unwrap().clone().unwrap();
    let base = crate::workshop::base(&w.id).unwrap();
    assert!(base.compose);
    assert_eq!(base.files["Item.kt"], "val count = 7");
    std::fs::remove_file(crate::host::path_in_work(&base.resume.unwrap().name).unwrap()).unwrap();
}
