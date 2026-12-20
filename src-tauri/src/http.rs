//! 共享网络运行时与连接配置。模型和公开网页隔离连接池和请求头。
use reqwest::{Client, Url};
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) static IO: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("qgenie-http")
        .enable_all()
        .build()
        .expect("HTTP runtime")
});
pub(crate) type Route = Option<(String, Vec<String>)>;

pub(crate) fn builder(proxy: Route) -> Result<reqwest::ClientBuilder, String> {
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

static WEB: Mutex<Option<(Route, Client)>> = Mutex::new(None);

fn web_client(route: Route) -> Result<Client, String> {
    let mut cache = WEB.lock().map_err(|_| "网页连接池不可用")?;
    if let Some((key, client)) = cache.as_ref() {
        if key == &route { return Ok(client.clone()); }
    }
    let client = builder(route.clone())?
        .connect_timeout(Duration::from_secs(5))
        .referer(false)
        .redirect(reqwest::redirect::Policy::custom(|a| {
            let url = a.url();
            if a.previous().len() > 8 || !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty() || url.password().is_some()
                || (url.scheme() == "http" && a.previous().last().is_some_and(|p| p.scheme() == "https"))
            { return a.error("不安全的跳转或跳转次数过多"); }
            a.follow()
        }))
        .build().map_err(|_| "无法初始化网页连接")?;
    *cache = Some((route, client.clone()));
    Ok(client)
}

fn network_error(e: reqwest::Error) -> String {
    use std::error::Error;
    if e.is_timeout() { return "网络请求超时".into(); }
    if e.is_redirect() { return "网页重定向次数过多或跳转不安全".into(); }
    let mut cause = e.source();
    while let Some(c) = cause {
        let msg = c.to_string().to_lowercase();
        if msg.contains("dns") || msg.contains("11001") || msg.contains("lookup address") {
            return "域名解析失败，请检查 DNS".into();
        }
        if ["tls","certificate","证书","ssl"].iter().any(|s| msg.contains(s)) {
            return "TLS 握手或证书校验失败".into();
        }
        cause = c.source();
    }
    if e.is_connect() { "连接失败，请检查网络或代理" } else { "网页响应中断" }.into()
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
    let task = IO.spawn(async move {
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
    });
    loop {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            task.abort();
            return Err(if cancel.load(Ordering::Relaxed) { "已取消" } else { "网络请求超时" }.into());
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("网络任务异常结束".into()),
            Err(_) => {}
        }
    }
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
}
