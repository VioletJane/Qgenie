//! fetch：原生共享连接池与独立回退连接共用同一套范围续传、超时与文件校验。
use super::{
    fetch_candidates, human_size, name_from_url, sanitize_name, work_dir,
    MAX_FETCH_BYTES, UA_BROWSER, UA_CURL,
};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const ANDROID: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";
type Proxy = (String, Vec<String>);

#[cfg(test)]
use super::active_proxy;
#[cfg(test)]
mod tests;
mod memory;
pub use memory::Memory;

#[derive(Debug, PartialEq)]
enum Failure {
    Cancelled,
    Http(u16),
    Dns,
    Connect,
    Timeout,
    Tls,
    Certificate,
    Interrupted,
    Redirect,
    Empty,
    Html,
    NotApk,
    Limit,
    Local,
    Other,
}
impl Failure {
    fn hint(&self) -> String {
        match self {
            Self::Http(n) => {
                return format!(
                    "HTTP {n}，{}",
                    match n {
                        401 | 403 => "站点拒绝访问，请核对来源页 Referer 或换公开直链",
                        404 | 410 => "链接失效，请换直链",
                        407 => "代理认证失败，请检查代理配置",
                        429 => "站点限流，请稍后再试",
                        500..=599 => "源站服务异常，请稍后再试",
                        _ => "未返回完整文件，请换直链",
                    }
                )
            }
            Self::Cancelled => "下载已取消",
            Self::Dns => "无法解析域名，请检查宿主机 DNS 或换来源",
            Self::Connect => "宿主机连不上下载站点，请检查网络或代理",
            Self::Timeout => "连接或传输超时，请换来源或稍后重试",
            Self::Tls => "TLS 握手失败，请检查宿主机网络或换来源",
            Self::Certificate => "TLS 证书校验失败，已停止，请核对站点与系统时间",
            Self::Interrupted => "传输中断或长度不符，未保存残缺文件",
            Self::Redirect => "重定向超限或协议不支持，请提供最终 HTTP(S) 直链",
            Self::Empty => "返回空文件，请换来源",
            Self::Html => "返回的是网页，请找文件直链。需要保存网页请指定 .html 文件名",
            Self::NotApk => {
                "内容不是完整 APK（缺少有效 ZIP 目录或根目录 AndroidManifest.xml），请换来源"
            }
            Self::Limit => "文件超过 512 MB 上限",
            Self::Local => "写入工作区失败，请检查磁盘空间和权限",
            Self::Other => "下载器未能完成请求，请核对直链或换来源",
        }
        .to_string()
    }

    fn transport(&self) -> bool {
        matches!(
            self,
            Self::Connect | Self::Dns | Self::Timeout | Self::Tls | Self::Interrupted
        )
    }

    fn from_net(err: crate::http::NetError) -> Self {
        use crate::http::NetError;
        match err {
            NetError::Timeout => Self::Timeout,
            NetError::Redirect => Self::Redirect,
            NetError::Dns => Self::Dns,
            NetError::Certificate => Self::Certificate,
            NetError::Tls => Self::Tls,
            NetError::ProxyAuth => Self::Http(407),
            NetError::Connect => Self::Connect,
            NetError::Interrupted => Self::Interrupted,
            NetError::Invalid => Self::Other,
        }
    }
}

fn strong_validator(etag: Option<&str>, last_modified: Option<&str>) -> Option<(String, bool)> {
    if let Some(raw) = etag {
        let tag = raw.trim();
        if !tag.starts_with("W/")
            && !tag.starts_with("w/")
            && tag.starts_with('"')
            && tag.ends_with('"')
            && tag.len() >= 2
            && tag.len() <= 256
            && !tag.chars().any(char::is_control)
        {
            return Some((tag.to_string(), true));
        }
        return None;
    }
    let lm = last_modified?.trim();
    if !lm.is_empty() && lm.len() <= 128 && !lm.chars().any(char::is_control) {
        Some((lm.to_string(), false))
    } else {
        None
    }
}

enum FetchMsg {
    Headers {
        status: u16,
        mime: String,
        etag: Option<String>,
        last_modified: Option<String>,
        content_len: Option<u64>,
        content_range: Option<String>,
    },
    Data(Vec<u8>),
    End,
    Err(crate::http::NetError),
}

struct Request<'a> {
    url: &'a str,
    referer: Option<&'a str>,
    part: &'a Path,
    deadline: Instant,
    idle_first: Duration,
    idle_body: Duration,
    cancelled: &'a dyn Fn() -> bool,
    ua: &'static str,
    progress: &'a dyn Fn(u64),
}

impl Request<'_> {
    // 只对同一请求的中断做一次续传，要求强 ETag（或无弱 ETag 时的 Last-Modified）与准确的 Content-Range。
    // 若服务器忽略 Range 返回 200，则从头覆盖临时文件，绝不拼接重复字节。
    fn fetch(
        &self,
        proxy: Option<&Proxy>,
        fresh: bool,
        resume: Option<(u64, &str, bool)>,
    ) -> Result<String, Failure> {
        if (self.cancelled)() {
            return Err(Failure::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Failure::Timeout);
        }
        let parsed = reqwest::Url::parse(self.url).map_err(|_| Failure::Redirect)?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(Failure::Redirect);
        }
        let https_only = parsed.scheme() == "https";
        let route = proxy.cloned();
        let client = if fresh {
            crate::http::build_client(crate::http::Purpose::Fetch, route, https_only)
        } else {
            crate::http::fetch_client(route, https_only)
        }
        .map_err(|_| Failure::Other)?;

        let mut req = client.get(parsed).header("User-Agent", self.ua);
        if let Some(r) = self.referer {
            req = req.header("Referer", r);
        }
        if let Some((offset, tag, _)) = resume {
            req = req
                .header("Range", format!("bytes={offset}-"))
                .header("If-Range", tag);
        }

        let queued = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queued_bg = queued.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _pending = crate::http::Pending(crate::http::spawn(async move {
            let mut resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let e = e.without_url();
                    let _ = tx.send(FetchMsg::Err(crate::http::classify(&e)));
                    return;
                }
            };
            let status = resp.status().as_u16();
            let hdr = |k: &str| {
                resp.headers()
                    .get(k)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let mime = hdr("content-type").unwrap_or_default();
            let etag = hdr("etag");
            let last_modified = hdr("last-modified");
            let content_len = hdr("content-length").and_then(|s| s.trim().parse::<u64>().ok());
            let content_range = hdr("content-range");
            if tx
                .send(FetchMsg::Headers {
                    status,
                    mime,
                    etag,
                    last_modified,
                    content_len,
                    content_range,
                })
                .is_err()
            {
                return;
            }
            if !matches!(status, 200 | 206) {
                let _ = tx.send(FetchMsg::End);
                return;
            }
            loop {
                while queued_bg.load(Ordering::Relaxed) > 2 * 1024 * 1024 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        queued_bg.fetch_add(chunk.len(), Ordering::Relaxed);
                        if tx.send(FetchMsg::Data(chunk.to_vec())).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(FetchMsg::End);
                        return;
                    }
                    Err(e) => {
                        let e = e.without_url();
                        let _ = tx.send(FetchMsg::Err(crate::http::classify(&e)));
                        return;
                    }
                }
            }
        }));

        let mut last_activity = Instant::now();
        let mut got_bytes = false;
        let mut http_status = 0u16;
        let mut resp_mime = String::new();
        let mut validator: Option<(String, bool)> = None;
        let mut expected_total: Option<u64> = None;
        let mut written = resume.map_or(0, |(n, _, _)| n);
        let mut out_file: Option<fs::File> = None;

        let outcome: Result<String, Failure> = crate::http::blocking_wait(|| loop {
            if (self.cancelled)() {
                break Err(Failure::Cancelled);
            }
            let now = Instant::now();
            if now >= self.deadline {
                break Err(Failure::Timeout);
            }
            let idle_limit = if got_bytes {
                self.idle_body
            } else {
                self.idle_first
            };
            if now.saturating_duration_since(last_activity) >= idle_limit {
                break Err(Failure::Timeout);
            }
            let wait = (self.deadline - now)
                .min(idle_limit.saturating_sub(now.saturating_duration_since(last_activity)))
                .min(Duration::from_millis(30));
            match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(Failure::Interrupted);
                }
                Ok(FetchMsg::Headers {
                    status,
                    mime,
                    etag,
                    last_modified,
                    content_len,
                    content_range,
                }) => {
                    http_status = status;
                    resp_mime = mime;
                    last_activity = Instant::now();
                    match status {
                        204 => break Err(Failure::Empty),
                        300..=399 => break Err(Failure::Redirect),
                        200 => {
                            if let Some(cl) = content_len {
                                if cl > MAX_FETCH_BYTES {
                                    break Err(Failure::Limit);
                                }
                                if cl == 0 {
                                    break Err(Failure::Empty);
                                }
                            }
                            validator =
                                strong_validator(etag.as_deref(), last_modified.as_deref());
                            expected_total = content_len;
                            written = 0;
                            out_file =
                                Some(fs::File::create(self.part).map_err(|_| Failure::Local)?);
                        }
                        206 => {
                            let Some((offset, expected_val, is_etag)) = resume else {
                                break Err(Failure::Http(206));
                            };
                            if is_etag {
                                if etag.as_deref().is_some_and(|t| t.trim() != expected_val) {
                                    break Err(Failure::Interrupted);
                                }
                            } else if last_modified
                                .as_deref()
                                .is_some_and(|lm| lm.trim() != expected_val)
                            {
                                break Err(Failure::Interrupted);
                            }
                            let Some((end, total)) = content_range
                                .as_deref()
                                .and_then(|r| crate::http::parse_content_range(r, offset))
                            else {
                                break Err(Failure::Interrupted);
                            };
                            if total > MAX_FETCH_BYTES {
                                break Err(Failure::Limit);
                            }
                            if end + 1 != total
                                || content_len.is_some_and(|cl| cl != total - offset)
                            {
                                break Err(Failure::Interrupted);
                            }
                            expected_total = Some(total);
                            written = offset;
                            out_file = Some(
                                fs::OpenOptions::new()
                                    .write(true)
                                    .append(true)
                                    .open(self.part)
                                    .map_err(|_| Failure::Local)?,
                            );
                        }
                        n => break Err(Failure::Http(n)),
                    }
                }
                Ok(FetchMsg::Data(chunk)) => {
                    queued.fetch_sub(chunk.len(), Ordering::Relaxed);
                    if (self.cancelled)() {
                        break Err(Failure::Cancelled);
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    let next_written = written + chunk.len() as u64;
                    if next_written > MAX_FETCH_BYTES {
                        break Err(Failure::Limit);
                    }
                    if expected_total.is_some_and(|t| next_written > t) {
                        break Err(Failure::Interrupted);
                    }
                    if let Some(f) = out_file.as_mut() {
                        f.write_all(&chunk).map_err(|_| Failure::Local)?;
                    }
                    written = next_written;
                    got_bytes = true;
                    last_activity = Instant::now();
                    (self.progress)(written);
                }
                Ok(FetchMsg::End) => {
                    if let Some(mut f) = out_file.take() {
                        f.flush().map_err(|_| Failure::Local)?;
                    }
                    if (self.cancelled)() {
                        break Err(Failure::Cancelled);
                    }
                    if (300..400).contains(&http_status) {
                        break Err(Failure::Redirect);
                    }
                    if http_status == 204 || written == 0 {
                        break Err(Failure::Empty);
                    }
                    if !matches!(http_status, 200 | 206) {
                        break Err(Failure::Http(http_status));
                    }
                    if expected_total.is_some_and(|t| written != t) {
                        break Err(Failure::Interrupted);
                    }
                    break Ok(resp_mime);
                }
                Ok(FetchMsg::Err(e)) => break Err(Failure::from_net(e)),
            }
        });
        drop(out_file);
        drop(_pending);

        match outcome {
            Ok(mime) => Ok(mime),
            Err(why @ (Failure::Interrupted | Failure::Timeout))
                if resume.is_none()
                    && !(self.cancelled)()
                    && Instant::now() < self.deadline
                    && http_status == 200
                    && (1..MAX_FETCH_BYTES).contains(&written)
                    && expected_total.map_or(true, |t| written < t) =>
            {
                if let Some((val, is_etag)) = validator {
                    return self.fetch(proxy, fresh, Some((written, &val, is_etag)));
                }
                Err(why)
            }
            Err(why) => Err(why),
        }
    }
}

fn inspect(path: &Path, name: &str, mime: &str) -> Result<(&'static str, u64), Failure> {
    let mut file = fs::File::open(path).map_err(|_| Failure::Empty)?;
    let size = file.metadata().map_err(|_| Failure::Local)?.len();
    if size == 0 {
        return Err(Failure::Empty);
    }
    if size > MAX_FETCH_BYTES {
        return Err(Failure::Limit);
    }
    let mut head = [0u8; 4096];
    let n = file.read(&mut head).map_err(|_| Failure::Local)?;
    let bytes = &head[..n];
    let lower = name.to_ascii_lowercase();
    let html_requested = lower.ends_with(".html") || lower.ends_with(".htm");
    if bytes.starts_with(b"PK\x03\x04") {
        let mut manifest = false;
        let valid = crate::visit_zip_entries(path, |entry| {
            if entry == "AndroidManifest.xml" {
                manifest = true;
            }
        });
        if valid && manifest {
            return Ok(("APK", size));
        }
    } else {
        let sniff = String::from_utf8_lossy(bytes).to_ascii_lowercase();
        let sniff = sniff.trim_start_matches('\u{feff}').trim_start();
        let html = matches!(mime, "text/html" | "application/xhtml+xml")
            || [
                "<!doctype html",
                "<html",
                "<head>",
                "<body",
                "<script",
                "<title>",
            ]
            .iter()
            .any(|tag| sniff.starts_with(tag))
            || (sniff.starts_with("<!--") && sniff.contains("<html"));
        if html {
            return if html_requested {
                Ok(("网页", size))
            } else {
                Err(Failure::Html)
            };
        }
    }
    if lower.ends_with(".apk") || mime == "application/vnd.android.package-archive" {
        return Err(Failure::NotApk);
    }
    Ok(("普通文件", size))
}

// 工作区由多个实例共享，目标名只能有一个下载者。
static ACTIVE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
struct Destination {
    key:String,
    path:PathBuf,
    original:Option<(u64,Option<std::time::SystemTime>)>,
}
impl Destination {
    fn stamp(path:&Path)->Option<(u64,Option<std::time::SystemTime>)>{
        fs::symlink_metadata(path).ok().map(|m|(m.len(),m.modified().ok()))
    }
    fn reserve(path:&Path)->Result<Self,String>{
        let key=path.to_string_lossy().to_lowercase();
        let mut names=ACTIVE.lock().unwrap();
        if names.contains(&key){return Err("同名文件正在下载，请稍后再试或更换文件名".into());}
        names.push(key.clone());
        Ok(Self{key,path:path.into(),original:Self::stamp(path)})
    }
    fn publish(&self,temp:&Temp)->Result<(),String>{
        if self.original!=Self::stamp(&self.path){return Err("下载期间目标文件已改变，未覆盖。请更换文件名".into());}
        fs::rename(&temp.0,&self.path).map_err(|e|format!("下载完成但保存失败：{e}"))
    }
}
impl Drop for Destination {
    fn drop(&mut self){ACTIVE.lock().unwrap().retain(|k|k!=&self.key);}
}

struct Temp(PathBuf);
impl Temp {
    fn create(dir: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".fetch-{}-{id}.part", std::process::id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("无法在工作区创建临时文件：{e}")),
            }
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn fetch_article(url: &str, referer: Option<&str>, timeout: u64, cancel: &AtomicBool) -> Result<String,String> {
    let body = crate::http::page(crate::http::address(url)?, referer, Duration::from_secs(timeout.min(30)), cancel)?;
    super::files::article(body)
}

pub fn filename(url:&str,name:Option<&str>)->String {
    name.filter(|n|!n.trim().is_empty()).map(sanitize_name).unwrap_or_else(||name_from_url(url))
}
#[cfg(test)]
pub fn fetch(url: &str, name: Option<&str>, referer: Option<&str>, cancel: &AtomicBool) -> Result<String, String> {
    download_with_cancel(url, name, referer, &work_dir()?, active_proxy().as_ref(), cancel)
}

#[cfg(test)]
fn download(url: &str, name: Option<&str>, referer: Option<&str>, dir: &Path, proxy: Option<&Proxy>) -> Result<String, String> {
    download_with_cancel(url, name, referer, dir, proxy, &AtomicBool::new(false))
}

#[cfg(test)]
fn download_with_cancel(url:&str,name:Option<&str>,referer:Option<&str>,dir:&Path,proxy:Option<&Proxy>,cancel:&AtomicBool)->Result<String,String>{
    transfer(url,name,referer,dir,proxy,cancel,&Memory::default(),600,false,&|_|{})
}

pub fn fetch_file(args:&serde_json::Value,timeout:u64,cancel:&AtomicBool,memory:&Memory,progress:&dyn Fn(u64))->Result<String,String>{
    transfer(args["url"].as_str().unwrap_or_default(),args["name"].as_str(),args["referer"].as_str(),
        &work_dir()?,crate::http::web_route().as_ref(),cancel,memory,timeout,args["refresh"]==true,progress)
}
fn transfer(
    url: &str,
    name: Option<&str>,
    referer: Option<&str>,
    dir: &Path,
    proxy: Option<&Proxy>,
    cancel: &AtomicBool,
    memory:&Memory, timeout:u64, refresh:bool, progress:&dyn Fn(u64),
) -> Result<String, String> {
    let url = url.trim();
    let url=super::original_url(url)?;
    let cancelled=|| cancel.load(Ordering::Acquire) || memory.cancelled();
    if cancelled() {return Err("下载已取消".into());}
    let referer = referer.map(str::trim).filter(|r| !r.is_empty());
    for value in std::iter::once(url).chain(referer) {
        let parsed = url::Url::parse(value).map_err(|_| "请提供有效的下载链接和来源页")?;
        if !(value.starts_with("http://") || value.starts_with("https://"))
            || value.chars().any(char::is_control)
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err("下载链接和 Referer 只接受不含账号密码的 HTTP(S) 地址".into());
        }
    }
    let file=filename(url,name);
    if crate::providers::private_path(Path::new(&file)) {return Err("下载目标必须是普通工作区文件".into());}
    let dest=super::files::checked(dir,&file)?;
    let target=Destination::reserve(&dest)?;
    let apk = file.to_ascii_lowercase().ends_with(".apk")
        || name_from_url(url).to_ascii_lowercase().ends_with(".apk");
    let deadline=Instant::now()+Duration::from_secs(timeout.clamp(1,600));
    let origin=url::Url::parse(url).unwrap().origin().ascii_serialization();
    let network=memory::key(format!("{origin}|{proxy:?}"));
    let key=memory::key(format!("{network:?}|{url}|{referer:?}"));
    if !refresh {
        if let Some(hit)=memory.get(key) {
            if let Ok(src)=super::files::checked(dir,&hit.file) {
                if let Ok((kind,size))=inspect(&src,&file,&hit.mime) {
                    let tmp=if dest==src {None} else {Some(Temp::create(dir)?)};
                    let mut output=tmp.as_ref().map(|p|fs::File::create(&p.0)).transpose().map_err(|e|e.to_string())?;
                    let hash=memory::digest(&src,output.as_mut(),cancel,deadline)?;
                    drop(output);
                    if hash==hit.digest && (!apk || kind=="APK") {
                        if cancelled() {return Err("下载已取消".into());}
                        if let Some(tmp)=tmp {target.publish(&tmp)?;}
                        memory.save(memory::Saved{file:file.clone(),..hit.clone()});
                        return Ok(format!("已复用：{} → {file}\n大小：{}\n类型：{kind}\n工作区路径：{file}\nSHA256：{hash}",hit.file,human_size(size)));
                    }
                }
            }
        }
    }
    let mut errors = Vec::new();
    let mut category = "network";
    'sources: for (label, candidate) in memory.order(network,url) {
        if referer.is_some() && candidate != url { continue; }
        let source = if label == "直连" { "原站" } else { &label };
        let mut via = proxy;
        let mut fresh = false;
        let mut retried_fresh = false;
        let mut agents = if apk {
            [ANDROID, UA_BROWSER, UA_CURL]
        } else {
            [UA_BROWSER, ANDROID, UA_CURL]
        }
        .into_iter();
        let mut ua = agents.next().unwrap();
        loop {
            let part = Temp::create(dir)?;
            let req = Request {
                url: &candidate,
                referer,
                part: &part.0,
                deadline,
                idle_first: Duration::from_secs(10),
                idle_body: Duration::from_secs(20),
                cancelled:&cancelled,
                ua,
                progress,
            };
            let route = if via.is_some() {
                "代理配置"
            } else if proxy.is_some() {
                "代理失败后直连"
            } else {
                "直连"
            };
            let result = req.fetch(via, fresh, None);
            if cancelled() { return Err("下载已取消".into()); }
            let result = result.and_then(|raw| {
                let mut mime = raw
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if mime.len() > 128
                    || !mime
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"/+.-_".contains(&c))
                {
                    mime.clear();
                }
                let (kind, size) = inspect(&part.0, &file, &mime)?;
                if apk && kind != "APK" {
                    return Err(Failure::NotApk);
                }
                Ok((kind, size, mime))
            });
            let why = match result {
                Ok((kind, size, mime)) => {
                    if cancelled() { return Err("下载已取消".into()); }
                    let hash=memory::digest(&part.0,None,cancel,deadline)?;
                    if cancelled() {return Err("下载已取消".into());}
                    target.publish(&part)?;
                    memory.record(network,&label,true);
                    let mut msg = format!("已下载：{file}\n大小：{}\n类型：{kind}（{}）\n来源：{source} · {route}\n工作区路径：{file}\nSHA256：{hash}",
                        human_size(size), if mime.is_empty() {"未知"} else {&mime});
                    if let Some(other)=memory.save(memory::Saved{key,file:file.clone(),mime,digest:hash,at:Instant::now()}) {
                        msg.push_str(&format!("\n与先前下载的 {other} 内容相同，请勿重复统计。"));
                    }
                    return Ok(msg);
                }
                Err(why) => why,
            };
            if why.transport() || matches!(why,Failure::Http(500..=599) | Failure::Timeout) { memory.record(network,&label,false); }
            category=match &why {
                Failure::Http(401|403|407)=>"access_denied",
                Failure::Http(404|410)=>"not_found",
                Failure::Http(429)=>"rate_limited",
                Failure::Http(_)=>"http",
                Failure::Timeout=>"timeout",
                Failure::Certificate|Failure::Tls=>"tls",
                Failure::Dns|Failure::Connect=>"connection",
                Failure::Html|Failure::NotApk|Failure::Empty=>"content",
                Failure::Local|Failure::Limit=>"local",
                _=>"network"
            };
            errors.push(format!("{source} · {route}：{}", why.hint()));
            if deadline <= Instant::now()
                || matches!(
                    why,
                    Failure::Local | Failure::Certificate | Failure::Limit | Failure::Http(429)
                )
            {
                break 'sources;
            }
            if via.is_some() && (why.transport() || matches!(why, Failure::Http(407 | 502..=504))) {
                via = None;
            } else if !retried_fresh && matches!(why, Failure::Tls | Failure::Interrupted) {
                retried_fresh = true;
                fresh = true;
                via = None;
            } else if why == Failure::Http(403)
                || (why == Failure::Html && ua == UA_BROWSER && !apk)
            {
                let Some(next) = agents.next() else { break };
                ua = next;
            } else {
                break;
            }
        }
    }
    errors.dedup();
    let hint = match category {
        "not_found" => "核对仓库、分支和文件路径，或查找其他来源。",
        "access_denied" | "rate_limited" => "检查访问授权或稍后再试。",
        "content" => "请改用文件直链。",
        "local" => "检查目标文件和大小限制。",
        _ => "可继续其他工作或换独立来源，无需自行拼接镜像。",
    };
    Err(format!(
        "宿主机下载失败（无需排查手机网络）[{category}]：{hint}\n{}",
        errors.join("\n")
    ))
}
