//! fetch：同一来源的 GET、代理回退、备用 TLS 通道共用一次文件校验。
use super::{
    fetch_candidates, human_size, name_from_url, sanitize_name, work_dir,
    MAX_FETCH_BYTES, UA_BROWSER, UA_CURL,
};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const ANDROID: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";
const REDIRECTS: u32 = 8;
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
    Unavailable,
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
            Self::Unavailable => "备用下载引擎不可用，请检查随包 Node.js",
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
    fn curl(code: Option<i32>, status: u16) -> Self {
        match code {
            Some(5 | 6) => Self::Dns,
            Some(7) => Self::Connect,
            Some(28) => Self::Timeout,
            Some(35) => Self::Tls,
            Some(51 | 58 | 60 | 77 | 82 | 83 | 90 | 91) => Self::Certificate,
            Some(18 | 33 | 52 | 55 | 56 | 92) => Self::Interrupted,
            Some(1 | 47) => Self::Redirect,
            Some(63) => Self::Limit,
            Some(23) => Self::Local,
            _ if status >= 300 => Self::Http(status),
            _ => Self::Other,
        }
    }
    fn node(code: &str) -> Self {
        match code {
            "LIMIT" => Self::Limit,
            "REDIRECT" | "ERR_INVALID_URL" => Self::Redirect,
            "ENOTFOUND" | "EAI_AGAIN" => Self::Dns,
            "ABORT_ERR" | "ETIMEDOUT" => Self::Timeout,
            "ECONNREFUSED" | "ENETUNREACH" | "EHOSTUNREACH" => Self::Connect,
            "INCOMPLETE" | "ECONNRESET" | "ERR_STREAM_PREMATURE_CLOSE" => Self::Interrupted,
            "EACCES" | "EPERM" | "ENOSPC" | "EEXIST" => Self::Local,
            s if s.contains("CERT") || s.contains("ISSUER") || s.contains("VERIFY") => {
                Self::Certificate
            }
            s if s.starts_with("ERR_SSL") || s.starts_with("ERR_TLS") || s == "EPROTO" => Self::Tls,
            _ => Self::Other,
        }
    }
}

struct Request<'a> {
    url: &'a str,
    referer: Option<&'a str>,
    part: &'a Path,
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
    ua: &'static str,
    progress: &'a dyn Fn(u64),
}

impl Request<'_> {
    // 下载器只往 stdout 写元数据，文件走临时路径。取消时只回收本次子进程。
    fn wait(&self, mut child: std::process::Child) -> Result<std::process::Output, Failure> {
        let mut stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut data = Vec::new();
            stdout.read_to_end(&mut data).map(|_| data)
        });
        let mut tick=Instant::now();
        let mut size=0;
        let mut changed=tick;
        let status = loop {
            if tick.elapsed() >= Duration::from_millis(400) {
                tick=Instant::now();
                let current=fs::metadata(self.part).map(|m|m.len()).unwrap_or(0);
                if current!=size {size=current;changed=tick;}
                (self.progress)(size);
                if changed.elapsed()>=Duration::from_secs(if size==0 {10} else {20}) {break Err(Failure::Timeout);}
            }
            if (self.cancelled)() { break Err(Failure::Cancelled); }
            if Instant::now() >= self.deadline { break Err(Failure::Timeout); }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(40)),
                Err(_) => break Err(Failure::Unavailable),
            }
        };
        if status.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let data = reader.join();
        Ok(std::process::Output {
            status: status?,
            stdout: data.ok().and_then(Result::ok).ok_or(Failure::Unavailable)?,
            stderr: Vec::new(),
        })
    }

    fn seconds(&self) -> Result<u64, Failure> {
        if (self.cancelled)() { return Err(Failure::Cancelled); }
        let left = self
            .deadline
            .saturating_duration_since(Instant::now())
            .as_millis().div_ceil(1000) as u64;
        if left == 0 {
            Err(Failure::Timeout)
        } else {
            Ok(left)
        }
    }

    // 只对同一请求的中断做一次续传，要求强 ETag 和准确的 Content-Range。
    // 切换来源、UA 或网络引擎时始终从头写，不能把两份不同文件拼在一起。
    fn curl(&self, proxy: Option<&Proxy>, resume: Option<(u64, &str)>) -> Result<String, Failure> {
        let mut cmd = crate::host::background("curl");
        let offset = resume.map_or(0, |(n, _)| n);
        cmd.args([
            "-q",
            "-sS",
            "--globoff",
            "-f",
            "-L",
            "--proto",
            "=http,https",
            "--proto-redir",
            if self.url.starts_with("https://") {
                "=https"
            } else {
                "=http,https"
            },
            "--max-redirs",
            &REDIRECTS.to_string(),
            "--connect-timeout",
            "6",
            "--max-time",
            &self.seconds()?.to_string(),
            "--speed-time",
            "30",
            "--speed-limit",
            "2048",
            "--max-filesize",
            &(MAX_FETCH_BYTES - offset).to_string(),
            "-A",
            self.ua,
            "-w",
            "%{http_code}\\n%{content_type}\\n%header{etag}\\n%header{content-range}",
        ])
        .arg("-o")
        .arg(self.part);
        if let Some(r) = self.referer {
            cmd.args(["-e", r]);
        }
        if let Some((_, tag)) = resume {
            cmd.args(["-C", "-", "-H", &format!("If-Range: {tag}")]);
        }
        if let Some((url, bypass)) = proxy {
            cmd.args(["-x", url, "--noproxy", &bypass.join(",")]);
        } else {
            cmd.args(["--noproxy", "*"]);
        }
        let child = cmd.args(["--", self.url]).stdin(Stdio::null())
            .stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().map_err(|_| Failure::Unavailable)?;
        let out = self.wait(child)?;
        let meta = String::from_utf8_lossy(&out.stdout);
        let mut fields = meta.lines();
        let status = fields
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let mime = fields.next().unwrap_or_default();
        let tag = fields.next().unwrap_or_default().trim();
        let range = fields.next().unwrap_or_default();
        let size = fs::metadata(self.part).map(|m| m.len()).unwrap_or(0);
        if size > MAX_FETCH_BYTES {
            return Err(Failure::Limit);
        }
        if !out.status.success() {
            let why = Failure::curl(out.status.code(), status);
            if resume.is_none()
                && status == 200
                && matches!(why, Failure::Interrupted | Failure::Timeout)
                && (1..MAX_FETCH_BYTES).contains(&size)
                && tag.starts_with('"')
                && tag.ends_with('"')
                && tag.len() <= 256
                && !tag.chars().any(char::is_control)
            {
                return self.curl(proxy, Some((size, tag)));
            }
            return Err(why);
        }
        match status {
            200 if resume.is_none() => Ok(mime.into()),
            206 if size > offset
                && range == format!("bytes {offset}-{}/{size}", size - 1)
                && resume.map_or(true, |(_, expected)| tag.is_empty() || expected == tag) =>
            {
                Ok(mime.into())
            }
            200 | 206 => Err(Failure::Interrupted),
            204 => Err(Failure::Empty),
            n => Err(Failure::Http(n)),
        }
    }

    fn node(&self) -> Result<String, Failure> {
        let input = serde_json::json!({
            "url":self.url, "path":self.part, "ua":self.ua, "referer":self.referer,
            "limit":MAX_FETCH_BYTES, "redirects":REDIRECTS, "timeout":self.seconds()?,
        });
        let mut child = crate::host::background(crate::runtime::node_exe())
            .args(["-e", include_str!("download.cjs")])
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_USE_ENV_PROXY")
            .env_remove("NODE_TLS_REJECT_UNAUTHORIZED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Failure::Unavailable)?;
        let sent = child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes());
        let output = self.wait(child)?;
        if sent.is_err() || !output.status.success() {
            return Err(Failure::Unavailable);
        }
        let v: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|_| Failure::Unavailable)?;
        if let Some(code) = v["error"].as_str() {
            return Err(Failure::node(code));
        }
        match v["status"].as_u64() {
            Some(200) => Ok(v["type"].as_str().unwrap_or_default().into()),
            Some(204) => Err(Failure::Empty),
            Some(n) => Err(Failure::Http(n as u16)),
            None => Err(Failure::Other),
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
        let parsed = tauri::Url::parse(value).map_err(|_| "请提供有效的下载链接和来源页")?;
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
    let origin=tauri::Url::parse(url).unwrap().origin().ascii_serialization();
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
    'sources: for (label, candidate, prefer_node) in memory.order(network,url) {
        if referer.is_some() && candidate != url { continue; }
        let source = if label == "直连" { "原站" } else { &label };
        let mut via = proxy;
        let mut backup = prefer_node && proxy.is_none();
        let mut tried_node = backup;
        let mut tried_curl = false;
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
                cancelled:&cancelled,
                ua,
                progress,
            };
            let route = if backup {
                "Node 直连"
            } else if via.is_some() {
                "curl 代理配置"
            } else if proxy.is_some() {
                "代理失败后 curl 直连"
            } else {
                "curl 直连"
            };
            let result = if backup {
                req.node()
            } else {
                tried_curl=true;
                req.curl(via, None)
            };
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
                    memory.record(network,&label,true,backup);
                    let mut msg = format!("已下载：{file}\n大小：{}\n类型：{kind}（{}）\n来源：{source} · {route}\n工作区路径：{file}\nSHA256：{hash}",
                        human_size(size), if mime.is_empty() {"未知"} else {&mime});
                    if let Some(other)=memory.save(memory::Saved{key,file:file.clone(),mime,digest:hash,at:Instant::now()}) {
                        msg.push_str(&format!("\n与先前下载的 {other} 内容相同，请勿重复统计。"));
                    }
                    return Ok(msg);
                }
                Err(why) => why,
            };
            if why.transport() || matches!(why,Failure::Http(500..=599) | Failure::Timeout) { memory.record(network,&label,false,false); }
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
            } else if backup && !tried_curl && why.transport() {
                backup=false;
            } else if !tried_node
                && matches!(
                    why,
                    Failure::Tls | Failure::Interrupted | Failure::Unavailable
                )
            {
                tried_node=true;
                backup = true;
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
