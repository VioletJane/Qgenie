use super::*;
use std::io::{BufRead, BufReader, Cursor};
use std::net::TcpListener;

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("qg-dl-{}", crate::store::new_turn_id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn package(bytes: &[u8]) -> Package {
    Package {
        url: "https://example.com/archive".into(),
        fallback: None,
        sha256: Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        size: Some(bytes.len() as u64),
        unzip: false,
    }
}
fn idle(_: &str, _: u64, _: Option<u64>) {}
fn serve(
    replies: Vec<(&'static str, &'static str)>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/item", socket.local_addr().unwrap());
    let t = std::thread::spawn(move || {
        let mut requests = vec![];
        for (headers, body) in replies {
            let (mut c, _) = socket.accept().unwrap();
            let req = BufReader::new(&c)
                .lines()
                .map_while(Result::ok)
                .take_while(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            requests.push(req);
            let _ = write!(c, "HTTP/1.1 {headers}\r\nConnection: close\r\n\r\n{body}");
        }
        requests
    });
    (url, t)
}
#[test]
fn validate_input() {
    let mut p = package(b"abc");
    assert!(validate(&mut p).is_ok());
    p.url = "file:///C:/app".into();
    assert!(validate(&mut p).is_err());
    p.url = "https://user:pass@example.com".into();
    assert!(validate(&mut p).is_err());
    p.url = "https://example.com".into();
    p.sha256 = "invalid".into();
    assert!(validate(&mut p).is_err());
}
#[test]
fn alternate_route_resumes_and_still_checks_digest() {
    for body in ["def", "xyz"] {
        let tmp = Tmp::new();
        let (url, first) = serve(vec![("200 OK\r\nContent-Length: 6", "abc")]);
        let (alt, second) = serve(vec![(
            "206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6", body,
        )]);
        let mut p = package(b"abcdef");
        p.url = url;
        p.fallback = Some(alt);
        let result = run(&p, &tmp.0, &AtomicU8::new(0), &idle);
        assert_eq!(result.is_ok(), body == "def");
        assert_eq!(first.join().unwrap().len(), 1);
        assert!(second.join().unwrap()[0].to_lowercase().contains("range: bytes=3-"));
    }
}
#[test]
fn interrupted_transfer_retries_range_and_reuses_verified_file() {
    let tmp = Tmp::new();
    let (url, t) = serve(vec![
        ("200 OK\r\nContent-Length: 6", "abc"),
        (
            "206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6",
            "def",
        ),
    ]);
    let mut p = package(b"abcdef");
    p.url = url;
    let stop = AtomicU8::new(0);
    let path = run(&p, &tmp.0, &stop, &idle).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"abcdef");
    assert!(t.join().unwrap()[1]
        .to_lowercase()
        .contains("range: bytes=3-"));
    assert_eq!(run(&p, &tmp.0, &stop, &idle).unwrap(), path);
}
#[test]
fn no_range_restarts_without_appending() {
    let tmp = Tmp::new();
    let reply = ("200 OK\r\nContent-Length: 6", "abcdef");
    let (url, t) = serve(vec![reply, reply]);
    let mut p = package(b"abcdef");
    p.url = url;
    p.size = None;
    fs::write(tmp.0.join("download.part"), b"abc").unwrap();
    let path = run(&p, &tmp.0, &AtomicU8::new(0), &idle).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"abcdef");
    assert!(!t.join().unwrap()[1].to_lowercase().contains("range:"));
}
#[test]
fn mismatch_is_never_published() {
    let tmp = Tmp::new();
    let p = package(b"abc");
    let part = tmp.0.join("download.part");
    fs::write(&part, b"bad").unwrap();
    assert!(run(&p, &tmp.0, &AtomicU8::new(0), &idle)
        .unwrap_err()
        .contains("SHA-256"));
    assert!(!part.exists() && !tmp.0.join("package.bin").exists());
}
fn archive(name: &str) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"apk").unwrap();
    zip.finish().unwrap().into_inner()
}
#[test]
fn pause_and_extract_then_refuse_overwrite() {
    let tmp = Tmp::new();
    let bytes = archive("sdk/sub/item.txt");
    let mut p = package(&bytes);
    p.unzip = true;
    let part = tmp.0.join("download.part");
    fs::write(&part, bytes).unwrap();
    let stop = AtomicU8::new(PAUSE);
    assert!(run(&p, &tmp.0, &stop, &idle).is_err());
    assert!(part.exists());
    stop.store(0, Ordering::SeqCst);
    let result = run(&p, &tmp.0, &stop, &|phase, _, _| {
        if phase == "解压中" {
            stop.store(CANCEL, Ordering::SeqCst)
        }
    });
    assert!(result.is_err());
    assert!(!tmp.0.join("files").exists());
    assert!(!fs::read_dir(&tmp.0)
        .unwrap()
        .flatten()
        .any(|f| f.file_name().to_string_lossy().starts_with("staging-")));
    stop.store(0, Ordering::SeqCst);
    let dir = run(&p, &tmp.0, &stop, &idle).unwrap();
    let f = dir.join("sdk/sub/item.txt");
    assert_eq!(fs::read(&f).unwrap(), b"apk");
    fs::write(&f, b"keep").unwrap();
    assert!(run(&p, &tmp.0, &stop, &idle).is_err());
    assert_eq!(fs::read(&f).unwrap(), b"keep");
}
#[test]
fn invalid_paths_and_zip_slip_rejected() {
    for name in [
        "../x",
        "d:/foo",
        "\\x",
        "..\\x",
        "x/file:stream",
        "AUX.txt",
        "/root",
        "x/.../y",
    ] {
        assert!(entry_path(name).is_err(), "{name}")
    }
    let tmp = Tmp::new();
    let bytes = archive("../escaped");
    let mut p = package(&bytes);
    p.unzip = true;
    fs::write(tmp.0.join("download.part"), bytes).unwrap();
    assert!(run(&p, &tmp.0, &AtomicU8::new(0), &idle).is_err());
    assert!(!tmp.0.join("escaped").exists());
    assert!(!tmp.0.join("files").exists());
}

#[test]
fn stop_during_real_transfer_preserves_only_paused_partial() {
    for action in [PAUSE, CANCEL] {
        let tmp = Tmp::new();
        let part = tmp.0.join("download.part");
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut p = package(&vec![1; 1024 * 1024]);
        p.url = format!("http://{}/test", socket.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                if let Ok((mut c, _)) = socket.accept() {
                    write!(
                        c,
                        "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    c.write_all(&vec![1; 128 * 1024]).unwrap();
                    std::thread::sleep(Duration::from_millis(700));
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let stop = AtomicU8::new(0);
        let result = run(&p, &tmp.0, &stop, &|_, n, _| {
            if n > 0 {
                stop.store(action, Ordering::SeqCst)
            }
        });
        server.join().unwrap();
        assert!(result.is_err());
        assert_eq!(stop.load(Ordering::SeqCst), action);
        assert_eq!(part.exists(), action == PAUSE);
        assert!(!tmp.0.join("headers.tmp").exists());
    }
}

#[test]
fn http_416_verifies_complete_part_and_restarts_bad_range() {
    // 1) Already-complete download.part receiving 416 publishes verified package directly
    let tmp = Tmp::new();
    let (url, t1) = serve(vec![("416 Range Not Satisfiable\r\nContent-Length: 0", "")]);
    let mut p = package(b"abcdef");
    p.url = url;
    p.size = None;
    fs::write(tmp.0.join("download.part"), b"abcdef").unwrap();
    let out = run(&p, &tmp.0, &AtomicU8::new(0), &idle).unwrap();
    assert_eq!(fs::read(out).unwrap(), b"abcdef");
    assert_eq!(t1.join().unwrap().len(), 1);

    // 2) Server sending mismatched 206 Content-Range restarts cleanly from byte 0 without appending
    let tmp2 = Tmp::new();
    let (url2, t2) = serve(vec![
        ("206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 0-5/6", "abcdef"),
        ("200 OK\r\nContent-Length: 6", "abcdef"),
    ]);
    let mut p2 = package(b"abcdef");
    p2.url = url2;
    fs::write(tmp2.0.join("download.part"), b"abc").unwrap();
    let out2 = run(&p2, &tmp2.0, &AtomicU8::new(0), &idle).unwrap();
    assert_eq!(fs::read(out2).unwrap(), b"abcdef");
    let reqs = t2.join().unwrap();
    assert!(reqs[0].to_lowercase().contains("range: bytes=3-"));
    assert!(!reqs[1].to_lowercase().contains("range:"));

    // 3) Manifest size mismatch is rejected immediately and never published
    let tmp3 = Tmp::new();
    let (url3, t3) = serve(vec![("200 OK\r\nContent-Length: 99", "")]);
    let mut p3 = package(b"abcdef");
    p3.url = url3;
    assert!(run(&p3, &tmp3.0, &AtomicU8::new(0), &idle).unwrap_err().contains("不符"));
    assert!(!tmp3.0.join("package.bin").exists());
    t3.join().unwrap();
}
