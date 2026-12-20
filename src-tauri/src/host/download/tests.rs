use super::*;
use std::net::TcpListener;
use std::thread;

struct Sandbox(PathBuf);
impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qgenie-fetch-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cancelling_download_preserves_original_and_removes_partial() {
    let dir = Sandbox::new();
    let path = dir.0.join("original.txt");
    fs::write(&path, "original").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let flag = &cancel;
        scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 2048];
            stream.read(&mut buf).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\n\r\npartial").unwrap();
            thread::sleep(Duration::from_millis(80));
            flag.store(true, Ordering::Relaxed);
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let _ = stream.read(&mut buf);
        });
        let start = Instant::now();
        let reason = download_with_cancel(&url, Some("original.txt"), None, &dir.0, None, &cancel).unwrap_err();
        assert!(reason.contains("取消"));
        assert!(start.elapsed() < Duration::from_secs(2));
    });
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

// 每条响应使用独立连接。空响应表示握手后立即断开，用于触发备用通道。
fn server(replies: Vec<&'static str>) -> (String, thread::JoinHandle<Vec<String>>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let (mut s, _) = socket.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut req = Vec::new();
            let mut buf = [0; 1024];
            while !req.windows(4).any(|v| v == b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            requests.push(String::from_utf8_lossy(&req).to_ascii_lowercase());
            s.write_all(reply.as_bytes()).unwrap();
        }
        requests
    });
    (url, handle)
}
#[test]
fn article_redirect_to_resource_and_download() {
    let (url, server) = server(vec![
        "HTTP/1.1 302 Found\r\nLocation: /docs/guide?ticket=PRIVATE\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<main>词表<a href='words.csv'>下载词表</a></main>",
        "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nConnection: close\r\n\r\nword,meaning\napple,苹果",
    ]);
    let text = fetch_article(&url, None, 3, &AtomicBool::new(false)).unwrap();
    assert!(!text.contains("PRIVATE"));
    let link = text.split_whitespace().find(|s|s.ends_with("words.csv")).unwrap();
    assert_eq!(link, format!("{url}/docs/words.csv"));
    let dir = Sandbox::new();
    let report = download(link, None, None, &dir.0, None).unwrap();
    assert!(report.contains("SHA256"));
    assert_eq!(fs::read_to_string(dir.0.join("words.csv")).unwrap(),"word,meaning\napple,苹果");
    assert_eq!(server.join().unwrap().len(),3);
}

const GOOD:&str="HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\ntest";
const MOVED: &str =
    "HTTP/1.1 302 Found\r\nLocation: /file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const DENIED: &str = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const PAGE:&str="HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n<html>error</html>";

#[test]
#[ignore = "外网冒烟：用临时目录下载豌豆荚公开首页"]
fn 豌豆荚页面下载与识别() {
    let dir = Sandbox::new();
    let result = download(
        "https://www.wandoujia.com/",
        Some("probe.html"),
        None,
        &dir.0,
        active_proxy().as_ref(),
    )
    .unwrap();
    println!("{result}");
    assert!(result.contains("类型：网页"));
    let temp = Temp::create(&dir.0).unwrap();
    let req = Request {
        url: "https://www.wandoujia.com/",
        referer: None,
        part: &temp.0,
        ua: ANDROID,
        progress: &|_|{},
        cancelled: &||false,
        deadline: Instant::now() + Duration::from_secs(20),
    };
    let mime = req.node().unwrap();
    let (kind, size) = inspect(&temp.0, "mobile.html", mime.split(';').next().unwrap()).unwrap();
    println!("Node 直连：{kind} {size} 字节");
    assert_eq!(kind, "网页");
}

#[test]
fn 镜像站拒绝浏览器后可改用普通客户端() {
    let dir = Sandbox::new();
    let (url, requests) = server(vec![DENIED, DENIED, GOOD]);
    download(&url, Some("x.txt"), None, &dir.0, None).unwrap();
    assert!(requests.join().unwrap()[2].contains("user-agent: curl/"));
}

#[test]
fn 重定向与来源页跟随安卓浏览器切换() {
    let dir = Sandbox::new();
    let (url, requests) = server(vec![DENIED, MOVED, GOOD]);
    let msg = download(
        &url,
        Some("test.txt"),
        Some("https://example.com/store"),
        &dir.0,
        None,
    )
    .unwrap();
    let req = requests.join().unwrap();
    assert!(req[0].starts_with("get "));
    assert!(req[1].contains("android") && req[2].contains("android"));
    assert!(req[2].starts_with("get /file "));
    assert!(req
        .iter()
        .all(|v| v.contains("referer: https://example.com/store")));
    assert!(msg.contains("普通文件"));
    assert_eq!(fs::read(dir.0.join("test.txt")).unwrap(), b"test");
}

#[test]
fn 代理断开后优先直连再切换备用下载器() {
    let dir = Sandbox::new();
    let (proxy, _) = server(vec![""]);
    let (url, requests) = server(vec!["", MOVED, GOOD]);
    let result = download(
        &url,
        Some("x.bin"),
        Some("https://example.com/"),
        &dir.0,
        Some(&(proxy, vec![])),
    )
    .unwrap();
    assert!(result.contains("Node 直连"), "{result}");
    let req = requests.join().unwrap();
    assert_eq!(req.len(), 3);
    assert!(req[2].contains("referer: https://example.com/"));
    assert_eq!(fs::read(dir.0.join("x.bin")).unwrap(), b"test");
}

#[test]
fn 网页不可覆盖安装包且可明确保存网页() {
    let dir = Sandbox::new();
    let dest = dir.0.join("ok.apk");
    fs::write(&dest, b"previous").unwrap();
    let (url, _) = server(vec![PAGE, PAGE]);
    let reason = download(&url, Some("ok.apk"), None, &dir.0, None).unwrap_err();
    assert!(reason.contains("网页"));
    assert_eq!(fs::read(&dest).unwrap(), b"previous");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    assert!(download(&url, Some("page.html"), None, &dir.0, None)
        .unwrap()
        .contains("网页"));
}

#[test]
fn 完整目录含根清单才识别为安装包() {
    use base64::Engine;
    let dir = Sandbox::new();
    let file = dir.0.join("file");
    // 只含 AndroidManifest.xml 的 ZIP 样本，识别格式不等于验证签名。
    let bytes=base64::engine::general_purpose::STANDARD.decode("UEsDBBQAAAAAAPl7jV0Mfn/YBAAAAAQAAAATAAAAQW5kcm9pZE1hbmlmZXN0LnhtbHRlc3RQSwECFAAUAAAAAAD5e41dDH5/2AQAAAAEAAAAEwAAAAAAAAAAAAAAgAEAAAAAQW5kcm9pZE1hbmlmZXN0LnhtbFBLBQYAAAAAAQABAEEAAAA1AAAAAAA=").unwrap();
    fs::write(&file, &bytes).unwrap();
    assert_eq!(
        inspect(&file, "data.bin", "application/octet-stream")
            .unwrap()
            .0,
        "APK"
    );
    fs::write(&file, &bytes[..bytes.len() - 1]).unwrap();
    assert_eq!(inspect(&file, "broken.apk", ""), Err(Failure::NotApk));
    fs::write(&file, b"{\"error\":404}").unwrap();
    assert_eq!(inspect(&file, "x.APK", ""), Err(Failure::NotApk));
}

#[test]
fn 中断传输必须校验续传范围() {
    let dir = Sandbox::new();
    let first =
        "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n1234";
    let second="HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n5678";
    let (url, requests) = server(vec![first, second]);
    download(&url, Some("complete.bin"), None, &dir.0, None).unwrap();
    let req = requests.join().unwrap();
    assert!(req[1].contains("range: bytes=4-") && req[1].contains("if-range: \"v1\""));
    assert_eq!(fs::read(dir.0.join("complete.bin")).unwrap(), b"12345678");
    let truncated = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nbad";
    let (url, _) = server(vec![truncated, truncated]);
    assert!(download(&url, Some("complete.bin"), None, &dir.0, None).is_err());
    assert_eq!(fs::read(dir.0.join("complete.bin")).unwrap(), b"12345678");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn 错误分类与大小限制() {
    assert_eq!(Failure::curl(Some(35), 0), Failure::Tls);
    assert_eq!(Failure::curl(Some(60), 0), Failure::Certificate);
    assert_eq!(Failure::curl(Some(6), 0), Failure::Dns);
    assert_eq!(
        Failure::node("UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        Failure::Certificate
    );
    let dir = Sandbox::new();
    let (url, _) = server(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 536870913\r\nConnection: close\r\n\r\n",
    ]);
    assert!(download(&url, None, None, &dir.0, None)
        .unwrap_err()
        .contains("512 MB"));
    let (url, _) = server(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let err = download(&format!("{url}/?key=PRIVATE"), None, None, &dir.0, None).unwrap_err();
    assert!(err.contains("HTTP 404") && !err.contains("PRIVATE"));
    assert!(download(&url, None, Some("https://test/\r\nBad: x"), &dir.0, None).is_err());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[test]
fn reuse_requires_verified_bytes_and_respects_refresh(){
    let dir=Sandbox::new();
    let (url,requests)=server(vec![GOOD,GOOD,GOOD,GOOD]);
    let mem=Memory::default();
    let get=|id:&str,name:&str,refresh| transfer(&format!("{url}/{id}"),Some(name),None,&dir.0,None,
        &AtomicBool::new(false),&mem,5,refresh,&|_|{});
    assert!(get("a","one.txt",false).unwrap().contains("SHA256"));
    assert!(get("a","two.txt",false).unwrap().contains("复用"));
    assert_eq!(fs::read(dir.0.join("two.txt")).unwrap(),b"test");
    fs::write(dir.0.join("two.txt"),b"evil").unwrap();
    assert!(get("a","two.txt",false).unwrap().contains("已下载"));
    assert!(get("a","two.txt",true).unwrap().contains("已下载"));
    assert!(get("b","three.txt",false).unwrap().contains("内容相同"));
    assert_eq!(requests.join().unwrap().len(),4);
}
#[test]
fn original_addresses_and_concurrent_targets() {
    let original="https://raw.githubusercontent.com/a/b/main/x.json";
    let nested=format!("https://gh-proxy.com/https://ghproxy.net/{original}");
    assert_eq!(crate::host::original_url(&nested).unwrap(),original);
    assert!(crate::host::original_url("https://ghproxy.net/https://github.com.other.test/file").is_err());
    assert_eq!(fetch_candidates(&format!("{original}?token=x")).len(),1);
    let dir=Sandbox::new();
    let file=dir.0.join("result.txt");
    let dst=Destination::reserve(&file).unwrap();
    assert!(Destination::reserve(&file).is_err());
    fs::write(&file,"keep").unwrap();
    let tmp=Temp::create(&dir.0).unwrap();
    assert!(dst.publish(&tmp).is_err());
    assert_eq!(fs::read_to_string(&file).unwrap(),"keep");
    drop(dst);
    assert!(Destination::reserve(&file).is_ok());
}

#[test]
fn routes_are_scoped_and_reversible(){
    let m=Memory::default();
    let url="https://github.com/test/file";
    let order=|id|m.order([id;32],url)[0].0.clone();
    assert_eq!(order(0),"直连");
    m.record([0;32],"直连",false,false);
    assert_ne!(order(0),"直连");
    m.record([0;32],"https://gh-proxy.com",true,false);
    assert_eq!(order(0),"https://gh-proxy.com");
    assert_eq!(Memory::default().order([0;32],url)[0].0,"https://gh-proxy.com");
    assert_eq!(order(1),"直连");
    m.record([0;32],"https://gh-proxy.com",false,false);
    assert_eq!(order(0),"https://ghproxy.net");
}

#[test]
fn one_second_deadline_reports_bytes_and_keeps_original(){
    let dir=Sandbox::new();
    let path=dir.0.join("original.txt");
    fs::write(&path,"old").unwrap();
    let socket=TcpListener::bind("127.0.0.1:0").unwrap();
    let url=format!("http://{}/",socket.local_addr().unwrap());
    let worker=thread::spawn(move|| {
        let mut stream=socket.accept().unwrap().0;
        let mut buf=[0;2048];
        stream.read(&mut buf).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 65536\r\n\r\n").unwrap();
        stream.write_all(&[42;32768]).unwrap();
        thread::sleep(Duration::from_millis(1300));
    });
    let seen=AtomicU64::new(0);
    let result=transfer(&url,Some("original.txt"),None,&dir.0,None,&AtomicBool::new(false),
        &Memory::default(),1,false,&|n|{seen.fetch_max(n,Ordering::Relaxed);});
    assert!(result.unwrap_err().contains("timeout"));
    assert!(seen.load(Ordering::Relaxed)>0);
    assert_eq!(fs::read_to_string(path).unwrap(),"old");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(),1);
    worker.join().unwrap();
}
