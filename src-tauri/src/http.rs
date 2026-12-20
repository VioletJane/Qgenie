//! 共享网络传输与连接隔离：复用进程级异步运行时，按用途、源站认证头与代理隔离连接池。
use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, Mutex};
use std::time::{Duration, Instant};

pub(crate) use crate::bridge::spawn;
pub(crate) type Route = Option<(String, Vec<String>)>;

pub(crate) struct Pending<T = ()>(pub tokio::task::JoinHandle<T>);
impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 当同步 HTTP 等待意外运行在同一个多线程 Tokio 工作线程上时，先将当前工作线程让出为阻塞态，
/// 避免有限工作线程（如服务端 2 线程）因等待自身派发的网络任务而饥饿死锁。
pub(crate) fn blocking_wait<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) enum Purpose {
    Web,
    Component,
    Fetch,
    Mcp,
    Plugin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetError {
    Timeout,
    Redirect,
    Dns,
    Certificate,
    Tls,
    ProxyAuth,
    Connect,
    Interrupted,
    Invalid,
}

pub(crate) fn builder(proxy: Route) -> Result<reqwest::ClientBuilder, String> {
    #[cfg(unix)]
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(4)
        .tcp_keepalive(Duration::from_secs(30));
    if let Some((addr, except)) = proxy {
        let p = reqwest::Proxy::all(addr)
            .map_err(|_| "代理配置错误")?
            .no_proxy(reqwest::NoProxy::from_string(&except.join(",")));
        builder = builder.proxy(p);
    }
    Ok(builder)
}

pub(crate) fn safe_redirect(max: usize, https_only: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |a| {
        let url = a.url();
        let allowed = if https_only {
            url.scheme() == "https"
        } else {
            matches!(url.scheme(), "http" | "https")
        };
        if a.previous().len() > max
            || !allowed
            || !url.username().is_empty()
            || url.password().is_some()
            || url.as_str().chars().any(char::is_control)
            || (url.scheme() == "http" && a.previous().iter().any(|p| p.scheme() == "https"))
        {
            return a.error("不安全的跳转或跳转次数过多");
        }
        a.follow()
    })
}

pub(crate) fn build_client(purpose: Purpose, route: Route, https_only: bool) -> Result<Client, String> {
    let (connect_secs, redirects) = match purpose {
        Purpose::Web => (5, Some(8)),
        Purpose::Component => (15, Some(6)),
        Purpose::Fetch => (6, Some(8)),
        Purpose::Mcp => (10, None),
        Purpose::Plugin => (5, None),
    };
    let mut b = builder(route)?
        .connect_timeout(Duration::from_secs(connect_secs))
        .referer(false);
    if let Some(max) = redirects {
        b = b.redirect(safe_redirect(max, https_only));
    }
    b.build().map_err(|_| "无法初始化网络连接".into())
}

static CLIENTS: Mutex<VecDeque<([u8; 32], Client)>> = Mutex::new(VecDeque::new());

pub(crate) fn pooled_client(
    purpose: Purpose,
    origin: &str,
    headers: &BTreeMap<String, String>,
    route: Route,
    https_only: bool,
) -> Result<Client, String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(purpose, origin, headers, &route, https_only)).unwrap());
    let key: [u8; 32] = hash.finalize().into();
    {
        let mut cache = CLIENTS.lock().map_err(|_| "网络连接池不可用")?;
        if let Some(i) = cache.iter().position(|(k, _)| k == &key) {
            let entry = cache.remove(i).unwrap();
            let client = entry.1.clone();
            cache.push_back(entry);
            return Ok(client);
        }
    }
    let client = build_client(purpose, route, https_only)?;
    let mut cache = CLIENTS.lock().map_err(|_| "网络连接池不可用")?;
    if let Some(i) = cache.iter().position(|(k, _)| k == &key) {
        let entry = cache.remove(i).unwrap();
        let existing = entry.1.clone();
        cache.push_back(entry);
        return Ok(existing);
    }
    if cache.len() >= 24 {
        cache.pop_front();
    }
    cache.push_back((key, client.clone()));
    Ok(client)
}

fn web_client(route: Route) -> Result<Client, String> {
    pooled_client(Purpose::Web, "", &BTreeMap::new(), route, false)
}

pub(crate) fn component_client(route: Route, https_only: bool) -> Result<Client, String> {
    pooled_client(Purpose::Component, "", &BTreeMap::new(), route, https_only)
}

pub(crate) fn fetch_client(route: Route, https_only: bool) -> Result<Client, String> {
    pooled_client(Purpose::Fetch, "", &BTreeMap::new(), route, https_only)
}

pub(crate) fn mcp_client(
    url: &Url,
    headers: &BTreeMap<String, String>,
    route: Route,
) -> Result<Client, String> {
    pooled_client(Purpose::Mcp, &url.origin().ascii_serialization(), headers, route, false)
}

pub(crate) fn plugin_client(route: Route) -> Result<Client, String> {
    pooled_client(Purpose::Plugin, "", &BTreeMap::new(), route, false)
}

pub(crate) fn classify(err: &reqwest::Error) -> NetError {
    use std::error::Error;
    if err.is_redirect() {
        return NetError::Redirect;
    }
    if err.is_builder() {
        return NetError::Invalid;
    }
    if err.is_dns() {
        return NetError::Dns;
    }
    let mut cause = err.source();
    while let Some(c) = cause {
        let msg = c.to_string().to_ascii_lowercase();
        if msg.contains("407")
            || (msg.contains("proxy") && msg.contains("auth"))
            || (msg.contains("socks")
                && (msg.contains("auth") || msg.contains("rejected") || msg.contains("password")))
        {
            return NetError::ProxyAuth;
        }
        if msg.contains("dns")
            || msg.contains("11001")
            || msg.contains("lookup address")
            || msg.contains("no such host")
            || msg.contains("name or service not known")
            || msg.contains("temporary failure in name resolution")
        {
            return NetError::Dns;
        }
        if [
            "certificate",
            "cert",
            "证书",
            "untrusted",
            "unknownissuer",
            "unknown ca",
            "self signed",
            "self-signed",
            "expired",
            "revoked",
            "0x80092012",
            "0x80092013",
            "0x800b0101",
            "0x800b0109",
            "0x800b010a",
            "0x800b010f",
        ]
        .iter()
        .any(|s| msg.contains(s))
        {
            return NetError::Certificate;
        }
        if ["tls", "ssl", "handshake", "schannel", "cipher", "alert"]
            .iter()
            .any(|s| msg.contains(s))
        {
            return NetError::Tls;
        }
        cause = c.source();
    }
    if err.is_timeout() {
        return NetError::Timeout;
    }
    if err.is_connect() {
        return NetError::Connect;
    }
    NetError::Interrupted
}

pub(crate) fn parse_content_range(value: &str, expected_offset: u64) -> Option<(u64, u64)> {
    let trimmed = value.trim();
    if trimmed.len() <= 6 || !trimmed.as_bytes()[..6].eq_ignore_ascii_case(b"bytes ") {
        return None;
    }
    let (span, total_str) = trimmed[6..].trim().split_once('/')?;
    let (start_str, end_str) = span.split_once('-')?;
    let start: u64 = start_str.trim().parse().ok()?;
    let end: u64 = end_str.trim().parse().ok()?;
    let total: u64 = total_str.trim().parse().ok()?;
    if start != expected_offset || start > end || end >= total {
        return None;
    }
    Some((end, total))
}

pub(crate) fn probe_proxy(full_url: &str, probes: &[&str]) -> Result<u16, String> {
    let client = builder(Some((full_url.to_string(), Vec::new())))?
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "代理客户端初始化失败".to_string())?;
    let socks = full_url.to_ascii_lowercase().starts_with("socks");
    let mut last_err = String::new();
    for &probe_url in probes {
        let target = probe_url.to_string();
        let cli = client.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let _pending = Pending(spawn(async move {
            let res = cli
                .head(&target)
                .timeout(Duration::from_secs(6))
                .send()
                .await;
            let _ = tx.send(res);
        }));
        let res = blocking_wait(|| rx.recv_timeout(Duration::from_secs(7)));
        match res {
            Ok(Ok(resp)) => {
                let code = resp.status().as_u16();
                if code == 407 {
                    return Err("代理认证失败（HTTP 407），请检查用户名和密码".into());
                }
                if (200..400).contains(&code) {
                    return Ok(code);
                }
                last_err = format!("HTTP {code}");
            }
            Ok(Err(e)) => {
                let e = e.without_url();
                match classify(&e) {
                    NetError::ProxyAuth => {
                        return Err(if socks {
                            "SOCKS5 认证失败，请检查用户名和密码"
                        } else {
                            "代理认证失败（HTTP 407），请检查用户名和密码"
                        }
                        .into());
                    }
                    NetError::Timeout => last_err = "连接超时或无响应".into(),
                    NetError::Certificate | NetError::Tls => last_err = "TLS 握手或证书校验失败".into(),
                    NetError::Dns => last_err = "域名解析失败".into(),
                    _ => last_err = "连接失败或无响应".into(),
                }
            }
            Err(_) => last_err = "连接超时或无响应".into(),
        }
    }
    Err(format!("经代理访问失败：{last_err}"))
}

fn network_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    match classify(&e) {
        NetError::Timeout => "网络请求超时".into(),
        NetError::Redirect => "网页重定向次数过多或跳转不安全".into(),
        NetError::Dns => "域名解析失败，请检查 DNS".into(),
        NetError::Certificate | NetError::Tls => "TLS 握手或证书校验失败".into(),
        NetError::ProxyAuth => "代理需要认证".into(),
        NetError::Connect => "连接失败，请检查网络或代理".into(),
        NetError::Interrupted | NetError::Invalid => "网页响应中断".into(),
    }
}

pub fn address(value: &str) -> Result<Url, String> {
    Url::parse(value).ok().filter(|u| matches!(u.scheme(),"http"|"https")
        && !value.chars().any(char::is_control) && u.username().is_empty() && u.password().is_none())
        .ok_or_else(||"仅接受不含账号密码的 HTTP(S) 地址".into())
}

#[derive(Debug)]
pub struct Page {
    pub url: Url,
    pub mime: String,
    pub body: String,
}

pub fn web_route() -> Route {
    #[cfg(not(test))]
    { crate::host::active_proxy() }
    #[cfg(test)]
    { None }
}

pub fn page(url: Url, referer: Option<&str>, timeout: Duration, cancel: &AtomicBool) -> Result<Page,String> {
    get(url, referer, timeout, cancel, web_route())
}

pub fn get(url: Url, referer: Option<&str>, timeout: Duration, cancel: &AtomicBool, route: Route) -> Result<Page,String> {
    request_page(url,referer,timeout,cancel,Some(route))
}

// Delegated readers may only follow HTTPS search hits. Resolve once and pin the
// validated address; never follow a redirect to an unreviewed host.
pub fn public_page(url:Url,timeout:Duration,cancel:&AtomicBool)->Result<Page,String>{
    request_page(url,None,timeout,cancel,None)
}

fn request_page(url:Url,referer:Option<&str>,timeout:Duration,cancel:&AtomicBool,route:Option<Route>)->Result<Page,String>{
    let deadline = Instant::now() + timeout;
    if cancel.load(Ordering::Relaxed) { return Err("已取消".into()); }
    let referer = referer.filter(|r| !r.trim().is_empty()).map(|r| address(r.trim())).transpose()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let _pending = Pending(spawn(async move {
        let result = async {
            let client = match route {
                Some(route) => web_client(route)?,
                None => public_client(&url).await?,
            };
            let mut request = client.get(url)
                .header("User-Agent",crate::host::UA_BROWSER)
                .header("Accept-Language","zh-CN,zh;q=0.9")
                .timeout(timeout);
            if let Some(r) = referer { request = request.header("Referer",r.as_str()); }
            read_page(request).await
        }.await;
        let _ = tx.send(result);
    }));
    blocking_wait(|| loop {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err(if cancel.load(Ordering::Relaxed) { "已取消" } else { "网络请求超时" }.into());
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("网络任务异常结束".into()),
            Err(_) => {}
        }
    })
}

pub fn public_host(url:&Url) -> Option<&str> {
    let host=url.domain()?.trim_end_matches('.');
    (url.scheme()=="https" && url.port().is_none() && url.username().is_empty() &&
        url.password().is_none() && host.contains('.') && !host.ends_with(".local") &&
        !host.ends_with(".localhost") && !host.ends_with(".internal")).then_some(host)
}

fn routable(ip:std::net::IpAddr)->bool {
    match ip {
        std::net::IpAddr::V4(a) => {
            let [x,y,..]=a.octets();
            !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_documentation() ||
              x==0 || x>=224 || (x==100 && (64..128).contains(&y)) ||
              (x==198 && matches!(y,18|19)) || (x==192 && y==0))
        }
        std::net::IpAddr::V6(a) => {
            let [x,y,..]=a.segments();
            (0x2000..0x4000).contains(&x) && x!=0x2002 && !(x==0x2001 && (y<=0x1ff || y==0xdb8))
        }
    }
}

async fn public_client(url:&Url)->Result<Client,String>{
    let host=public_host(url).ok_or("仅允许公开 HTTPS 网页")?;
    let addrs:Vec<_>=tokio::net::lookup_host((host,443)).await.map_err(|_|"域名解析失败")?.collect();
    if addrs.is_empty() || !addrs.iter().all(|a|routable(a.ip())) {return Err("不是公开网页地址".into());}
    builder(web_route())?.resolve_to_addrs(host,&addrs)
        .build().map_err(|_|"无法创建网页连接".into())
}

async fn read_page(request: reqwest::RequestBuilder) -> Result<Page,String> {
    const MAX: usize = 2 * 1024 * 1024;
    let mut response = request.send().await.map_err(network_error)?;
    let status = response.status();
    if status.is_redirection() {
        return Err("网页重定向次数过多或跳转不安全".into());
    }
    if !status.is_success() {
        let hint = match status.as_u16() {
            401 | 403 => "站点拒绝访问",
            407 => "代理需要认证",
            429 => "请求过于频繁，请稍后再试",
            500..=599 => "站点服务异常",
            _ => "网页请求失败",
        };
        return Err(format!("{hint}（HTTP {}）",status.as_u16()));
    }
    let url = response.url().clone();
    let mime = response.headers().get("content-type").and_then(|v| v.to_str().ok())
        .unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    if !mime.is_empty() && !mime.starts_with("text/") && !mime.ends_with("json")
        && !mime.ends_with("xml") && mime != "application/javascript" {
        return Err("链接返回文件而非网页，请改用下载模式".into());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if data.len() + chunk.len() > MAX { return Err("网页超过 2 MiB，请使用下载模式".into()); }
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() { return Err("网页返回空响应".into()); }
    let body = String::from_utf8(data).map_err(|_|"网页不是有效的 UTF-8 文本")?;
    Ok(Page { url, mime, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::{Read, Write}, net::TcpListener, thread};

    #[test]
    fn public_reader_rejects_internal_hosts() {
        for u in ["http://example.org","https://x.local","https://localhost","https://127.0.0.1","https://x.org:8000"] {
            assert!(public_host(&address(u).unwrap()).is_none());
        }
        for ip in ["::1","::ffff:10.1.1.1","127.0.0.1","100.64.0.1","192.168.0.1","169.254.169.254","fc00::1"] {
            assert!(!routable(ip.parse().unwrap()));
        }
        assert!(routable("1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn rejects_bad_urls_and_does_not_leak_query_in_errors() {
        for url in ["file:///x", "https://user:secret@example.test/", "https://example.test/\r\nx"] {
            assert!(address(url).is_err());
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = address(&format!("http://{}/?key=SECRET",listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0; 2048];
            stream.read(&mut bytes).unwrap();
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let error = page(url,None,Duration::from_secs(2),&AtomicBool::new(false)).unwrap_err();
        assert!(error.contains("403") && !error.contains("SECRET"));
        server.join().unwrap();
    }

    #[test]
    fn reuses_web_connection_without_model_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = address(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            for status in ["200 OK", "429 Too Many Requests"] {
                let mut data = [0; 2048];
                let n = stream.read(&mut data).unwrap();
                assert!(!String::from_utf8_lossy(&data[..n]).to_lowercase().contains("authorization:"));
                write!(stream,"HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\nok").unwrap();
            }
        });
        let get = || page(url.clone(),None,Duration::from_secs(3),&AtomicBool::new(false));
        assert_eq!(get().unwrap().body,"ok");
        assert!(get().unwrap_err().contains("429"));
        server.join().unwrap();
    }

    #[test]
    fn cancel_and_timeout_release_pending_body() {
        for stop in [true,false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = address(&format!("http://{}/",listener.local_addr().unwrap())).unwrap();
            let cancel = AtomicBool::new(false);
            thread::scope(|scope| {
                let flag = &cancel;
                scope.spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut bytes = [0; 2048];
                    stream.read(&mut bytes).unwrap();
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc").unwrap();
                    thread::sleep(Duration::from_millis(80));
                    flag.store(stop, Ordering::Relaxed);
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    assert!(matches!(stream.read(&mut bytes),Ok(0)|Err(_)));
                });
                let started = Instant::now();
                let error = page(url,None,Duration::from_millis(if stop {5000} else {400}),&cancel).unwrap_err();
                assert!(error.contains(if stop {"取消"} else {"超时"}));
                assert!(started.elapsed() < Duration::from_secs(2));
            });
        }
    }

    #[test]
    fn isolates_pools_by_purpose_proxy_and_auth_while_reusing_same_key() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{addr}/item")).unwrap();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                workers.push(thread::spawn(move || {
                    stream.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
                    loop {
                        let mut buf = [0u8; 2048];
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }));
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let mut h_a = BTreeMap::new();
        h_a.insert("Authorization".into(), "Bearer alpha".into());
        let mut h_b = BTreeMap::new();
        h_b.insert("Authorization".into(), "Bearer beta".into());

        let send_once = |client: Client| {
            let target = url.clone();
            let (tx, rx) = mpsc::sync_channel(1);
            let _p = Pending(spawn(async move {
                let r = client.get(target).send().await.unwrap().text().await.unwrap();
                let _ = tx.send(r);
            }));
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "ok");
        };

        // Same MCP origin + headers + route reuses the same pooled socket (connection #1)
        send_once(mcp_client(&url, &h_a, None).unwrap());
        send_once(mcp_client(&url, &h_a, None).unwrap());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        // Different auth header opens a separate connection (#2)
        send_once(mcp_client(&url, &h_b, None).unwrap());
        assert_eq!(accepted.load(Ordering::SeqCst), 2);

        // Different purpose (Fetch vs Component) each isolates its own pool (#3 and #4)
        send_once(fetch_client(None, false).unwrap());
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
        send_once(component_client(None, false).unwrap());
        assert_eq!(accepted.load(Ordering::SeqCst), 4);
        server.join().unwrap();
    }

    #[test]
    fn redirect_safety_content_range_and_proxy_probe_guards() {
        assert_eq!(parse_content_range("bytes 4-7/8", 4), Some((7, 8)));
        assert_eq!(parse_content_range("BYTES 0-0/1", 0), Some((0, 1)));
        for bad in ["bytes 3-7/8", "bytes 4-8/8", "bytes 5-4/8", "bytes 4-7/*", "items 4-7/8"] {
            assert_eq!(parse_content_range(bad, 4), None, "{bad}");
        }

        // Unsafe redirect to file:// is blocked
        let bad_redir = TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_url = address(&format!("http://{}/", bad_redir.local_addr().unwrap())).unwrap();
        let t1 = thread::spawn(move || {
            let (mut s, _) = bad_redir.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let err = page(bad_url, None, Duration::from_secs(2), &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("重定向") || err.contains("不安全"), "{err}");
        t1.join().unwrap();

        // Proxy probe: 407 auth failure masks credentials, 204 succeeds
        let proxy_407 = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_407_url = format!("http://alice:S3cr3tPass@{}", proxy_407.local_addr().unwrap());
        let t2 = thread::spawn(move || {
            let (mut s, _) = proxy_407.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let probe_err = probe_proxy(&proxy_407_url, &["http://example.com/generate_204"]).unwrap_err();
        assert!(probe_err.contains("407") && !probe_err.contains("S3cr3tPass"), "{probe_err}");
        t2.join().unwrap();

        let proxy_204 = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_204_url = format!("http://{}", proxy_204.local_addr().unwrap());
        let t3 = thread::spawn(move || {
            let (mut s, _) = proxy_204.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        assert_eq!(probe_proxy(&proxy_204_url, &["http://example.com/generate_204"]).unwrap(), 204);
        t3.join().unwrap();
    }

    #[test]
    fn concurrent_sync_waits_on_shared_runtime_never_starve_workers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..8 {
                let (mut s, _) = listener.accept().unwrap();
                workers.push(thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    thread::sleep(Duration::from_millis(25));
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }));
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let (done_tx, done_rx) = mpsc::channel();
        let started = Instant::now();
        // Deliberately invoke synchronous `page()` directly inside 8 tasks on the shared Tokio runtime
        for _ in 0..8 {
            let u = address(&base).unwrap();
            let tx = done_tx.clone();
            drop(spawn(async move {
                let res = page(u, None, Duration::from_secs(3), &AtomicBool::new(false))
                    .map(|p| p.body);
                let _ = tx.send(res);
            }));
        }
        drop(done_tx);
        for _ in 0..8 {
            let res = done_rx.recv_timeout(Duration::from_secs(3)).expect("shared runtime starved");
            assert_eq!(res.unwrap(), "ok");
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }
}
