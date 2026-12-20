use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
fn read_request(stream: &TcpStream) -> (String, String) {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut size = 0;
    let mut auth = String::new();
    for line in reader.by_ref().lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            size = value.trim().parse().unwrap();
        }
        if name.eq_ignore_ascii_case("authorization") {
            auth = value.trim().to_owned();
        }
    }
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).unwrap();
    (auth, String::from_utf8(bytes).unwrap())
}

#[test]
fn pooled_stream_reuses_socket_with_separate_messages_and_timings() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        for model in ["main", "other"] {
            let (auth, body) = read_request(&stream);
            assert_eq!(auth, "Bearer test");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap()["model"],
                model
            );
            let data="data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"test\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"测试\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                data.len()
            )
            .unwrap();
            let cut = data.find("测").unwrap() + 1;
            stream.write_all(&data.as_bytes()[..cut]).unwrap();
            thread::sleep(Duration::from_millis(15));
            stream.write_all(&data.as_bytes()[cut..]).unwrap();
        }
    });
    for model in ["main", "other"] {
        let wire = Wire::new();
        let (reply, _, _, _) = super::super::post_tools_stream(
            "openai_chat",
            &base,
            model,
            "test",
            &[],
            None,
            100,
            "",
            Instant::now() + Duration::from_secs(5),
            Duration::from_secs(3),
            &wire,
            &Arc::new(AtomicBool::new(false)),
            |_, _| {},
            None::<fn()>,
        )
        .unwrap();
        assert_eq!(reply.content, "测试");
        let net = wire.network.take().unwrap();
        assert_eq!(net.reused, Some(model == "other"));
        assert!(
            net.bytes > 0
                && net.first_ms.is_some()
                && net.thinking_ms.is_some()
                && net.text_ms >= net.thinking_ms
        );
    }
    worker.join().unwrap();
}
#[test]
fn auth_and_proxy_do_not_share_a_pool() {
    let url = Url::parse("https://example.invalid/v1").unwrap();
    let h = [("Authorization".into(), "a".into())];
    let first = pool(&url, &h, None).unwrap();
    assert!(!Arc::ptr_eq(
        &first,
        &pool(&url, &[("Authorization".into(), "b".into())], None).unwrap()
    ));
    assert!(!Arc::ptr_eq(
        &first,
        &pool(&url, &h, Some(("http://127.0.0.1:9999".into(), vec![]))).unwrap()
    ));
}
#[test]
fn cancelling_silent_request_does_not_cancel_concurrent_request() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let url = base.clone();
    let a = thread::spawn(move || {
        send(
            "GET",
            &url,
            &[],
            None,
            false,
            &Wire::new(),
            &|| {
                if stop.load(Ordering::SeqCst) {
                    Err("已打断".into())
                } else {
                    Ok(5)
                }
            },
            Duration::MAX,
            |_| Ok(false),
        )
    });
    let (mut silent, _) = server.accept().unwrap();
    read_request(&silent);
    let b = thread::spawn(move || super::super::request_json("GET", &base, &[], None, 4));
    let (mut other, _) = server.accept().unwrap();
    read_request(&other);
    cancel.store(true, Ordering::SeqCst);
    assert_eq!(a.join().unwrap().unwrap_err(), "已打断");
    let mut buf = [0; 1];
    assert!(matches!(silent.read(&mut buf), Ok(0) | Err(_)));
    write!(other, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
    assert!(b.join().unwrap().is_ok());
}

#[test]
fn unavailable_proxy_falls_back_once_and_http_error_is_not_replayed() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let _scope = RouteGuard(
        ROUTE.replace(Some(Some(("http://127.0.0.1:0".into(), vec![])))),
        std::marker::PhantomData,
    );
    let handle = thread::spawn(move || {
        let (mut s, _) = server.accept().unwrap();
        let (_, body) = read_request(&s);
        assert_eq!(body, r#"{"input":"hello"}"#);
        write!(
            s,
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 4\r\n\r\nbusy"
        )
        .unwrap();
    });
    let wire = Wire::new();
    let err = send(
        "POST",
        &format!("http://{addr}"),
        &[],
        Some(&serde_json::json!({"input":"hello"})),
        false,
        &wire,
        &|| Ok(3),
        Duration::MAX,
        |_| Ok(false),
    )
    .unwrap_err();
    assert!(
        err.contains("HTTP 429") && err.contains("Retry-After=7"),
        "{err}"
    );
    handle.join().unwrap();
}
