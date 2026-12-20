use super::super::{trim_to_budget_fallback, RequestBudget};
use super::*;

fn user(s: &str) -> Value {
    json!({"role":"user","content":format!("目标：{s}")})
}
fn reply(s: &str) -> Value {
    json!({"role":"assistant","content":s})
}
fn sys() -> Value {
    json!({"role":"system","content":"系统"})
}
fn call(id: &str, name: &str) -> Value {
    json!({"role":"assistant","content":null,"tool_calls":[{"id":id,"type":"function",
    "function":{"name":name,"arguments":r#"{"cmd":"python -c SECRET"}"#}}]})
}
fn result(id: &str, s: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":s})
}
#[test]
fn threshold_protects_goal_and_tool_pair() {
    let mut m = vec![
        sys(),
        user("任务"),
        call("a", "first"),
        result("a", &"旧".repeat(25000)),
        call("b", "second"),
        result("b", "新"),
    ];
    let n = est_tokens(&m);
    let mut policy = Policy::default();
    assert!(policy.split(&m, n + 1).is_none());
    let i = policy.split(&m, n).unwrap();
    assert_eq!(i, 4);
    assert!(policy.split(&m, n).is_none());
    let old = m.clone();
    assert_eq!(apply(&mut m, i, &"长".repeat(30000)), 0);
    assert_eq!(old, m);
    assert!(apply(&mut m, i, "已做完第一步") > 0);
    assert_eq!(m[2], old[1]);
    assert_eq!(m[3..], old[4..]);
}
#[test]
fn old_tools_do_not_block_new_goal() {
    let m = vec![
        sys(),
        user("旧"),
        call("a", "x"),
        result("a", &"旧".repeat(10000)),
        user("新"),
    ];
    assert_eq!(Policy::default().split(&m, 4000), Some(4));
    let b = RequestBudget::new(1_000_000, None).with_output(65536);
    assert_eq!(b.threshold(0), 800000);
    assert_eq!(b.threshold(65), 650000);
    assert!(b.threshold(95) < 950000);
}

#[test]
fn 长转录末段不再消失且遵守小窗口预算() {
    let mut m = vec![sys()];
    for i in 0..16 {
        m.extend([
            user(&format!("纠正{i}")),
            reply(&format!("{}尾部经验{i}", "字".repeat(4600))),
        ]);
    }
    let full = transcript(&m, m.len());
    assert!(full.chars().count() > 55000 && full.contains("尾部经验15"));
    let limits = RequestBudget::new(8192, None);
    let request = summary_request(&m, m.len(), limits).unwrap();
    assert!(limits.check(&request, 2048).is_ok());
    let text = request[1]["content"].as_str().unwrap();
    assert!(text.contains("纠正0") && text.contains("尾部经验15"));
    assert!(summary_request(&m, m.len(), RequestBudget::new(512, None)).is_none());
}

#[test]
fn 摘要请求模拟成功和失败不重复计费() {
    use super::super::{prepare_context, ModelOpts, Trace};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };
    for success in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = ModelOpts {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            model: "local-history-test".into(),
            api_key: String::new(),
            protocol: "openai_chat".into(),
            reasoning_effort: String::new(),
        };
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            let mut conn = loop {
                if let Ok((c, _)) = listener.accept() {
                    break c;
                }
                assert!(Instant::now() < deadline, "未收到摘要请求");
                std::thread::sleep(Duration::from_millis(5));
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut r = BufReader::new(&conn);
            let mut len = 0usize;
            for line in r.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
            }
            let mut raw = vec![0; len];
            r.read_exact(&mut raw).unwrap();
            let body: Value = serde_json::from_slice(&raw).unwrap();
            let text = body["messages"][1]["content"].as_str().unwrap();
            assert!(
                text.contains("OpenSSL")
                    && !text.contains("本次目标")
                    && !text.contains("近期问题")
            );
            let (status, reply) = if success {
                (
                    "200 OK",
                    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"历史经验：OpenSSL 曾成功"}}],"usage":{"prompt_tokens":1200,"completion_tokens":25}}),
                )
            } else {
                (
                    "400 Bad Request",
                    json!({"error":{"message":"invalid request"}}),
                )
            };
            let response = reply.to_string();
            write!(conn,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
        });
        let mut m = vec![
            sys(),
            user("旧任务"),
            reply(&format!("{}OpenSSL", "前".repeat(17000))),
            user("近期问题"),
            reply("上次回复"),
            user("本次目标"),
        ];
        let original = m.clone();
        let mut trace = Trace::default();
        let mut policy = Policy::default();
        for _ in 0..2 {
            prepare_context(
                &opts,
                &mut m,
                16000,
                Instant::now() + Duration::from_secs(12),
                &mut trace,
                &AtomicBool::new(false),
                RequestBudget::new(65536, None),
                &mut policy,
                None,
            );
        }
        server.join().unwrap();
        assert_eq!(trace.rows.len(), 1);
        if success {
            assert_eq!((trace.input, trace.output), (1200, 25));
            assert!(m[1]["content"].as_str().unwrap().contains("OpenSSL 曾成功"));
            assert_eq!(m[2..], original[3..]);
        } else {
            assert_eq!(m, original);
        }
    }
}

#[test]
fn 兜底裁剪不留下孤立的旧回复() {
    let mut m = vec![
        sys(),
        user(&"旧目标".repeat(1000)),
        reply("旧结论"),
        user("新目标"),
        call("a", "read"),
        result("a", "新结果"),
    ];
    trim_to_budget_fallback(&mut m, 500);
    assert_eq!(m.len(), 4);
    assert_eq!(m[1], user("新目标"));
}
