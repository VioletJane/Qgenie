//! Desktop-only, content-addressed component cache. No installation or execution here.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

pub mod android;

const MAX: u64 = 16 << 30;
const UNPACK_MAX: u64 = 48 << 30;
const PAUSE: u8 = 1;
const CANCEL: u8 = 2;
static STOP: AtomicU8 = AtomicU8::new(0);
static JOB: Mutex<Option<Status>> = Mutex::new(None);

#[derive(Deserialize, Clone)]
pub struct Package {
    #[serde(skip)]
    fallback: Option<String>,
    url: String,
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    unzip: bool,
}

#[derive(Serialize, Clone, Default)]
pub struct Status {
    phase: String,
    component: Option<String>,
    target: Option<String>,
    pub(crate) busy: bool,
    done: u64,
    total: Option<u64>,
    message: String,
    output: Option<PathBuf>,
}

fn validate(p: &mut Package) -> Result<(), String> {
    let url = url::Url::parse(&p.url).map_err(|_| "请输入 HTTPS 下载链接")?;
    if url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || p.url.len() > 4096
    {
        return Err("只支持不含用户凭据的 HTTPS 链接".into());
    }
    p.url = url.to_string();
    if p.sha256.len() != 64 || !p.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("请填写来源提供的 64 位 SHA-256 校验值".into());
    }
    p.sha256.make_ascii_lowercase();
    if p.size.is_some_and(|n| n == 0 || n > MAX) {
        return Err("组件大小需在 1 字节到 16 GiB 之间".into());
    }
    Ok(())
}

#[cfg_attr(feature="desktop", tauri::command)]
pub fn component_status() -> Option<Status> {
    JOB.lock().unwrap().clone()
}

#[cfg_attr(feature="desktop", tauri::command)]
pub fn component_stop(cancel: bool) -> Result<(), String> {
    let job = JOB.lock().unwrap();
    if !job.as_ref().is_some_and(|j| j.busy) {
        return Err("任务已结束".into());
    }
    STOP.fetch_max(if cancel { CANCEL } else { PAUSE }, Ordering::SeqCst);
    Ok(())
}

pub fn shutdown() {
    if component_stop(false).is_ok() {
        for _ in 0..30 {
            if !component_status().is_some_and(|j| j.busy) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg_attr(feature="desktop", tauri::command)]
pub fn component_start(mut package: Package) -> Result<(), String> {
    validate(&mut package)?;
    start(None, move |progress| {
        let dir = crate::paths::cache()
            .join("downloads")
            .join(&package.sha256);
        run(&package, &dir, &STOP, progress)
    })
}

// Local administrator only. Reuse the desktop plan, license ticket and installer.
#[cfg(all(feature="server",not(feature="desktop")))]
pub(crate) fn prepare_kit(ticket: &str, stop: &std::sync::atomic::AtomicBool) -> Result<(),String> {
    let plan = crate::bridge::async_runtime::block_on(android::developer::developer_plan())?;
    if ticket == "plan" {
        println!("{}", serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?);
        return Ok(());
    }
    if plan["ticket"] != ticket { return Err("组件或许可已变化，请重新执行 --apk-kit plan".into()); }
    let app = crate::bridge::AppHandle(std::sync::Arc::new(crate::init_state()));
    android::android_install(app, "developer".into(), ticket.into())?;
    let mut last = String::new();
    while let Some(job) = component_status() {
        if !job.busy {
            return if job.output.is_some() { Ok(()) } else { Err(format!("{} {}",job.phase,job.message)) };
        }
        let label = format!("{} {}", job.component.unwrap_or_default(), job.phase);
        if label != last { eprintln!("{label}"); last = label; }
        if stop.load(Ordering::Relaxed) { let _ = component_stop(true); }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("开发环境任务已丢失".into())
}

fn start(
    target: Option<String>,
    work: impl FnOnce(&Progress) -> Result<PathBuf, String> + Send + 'static,
) -> Result<(), String> {
    let mut job = JOB.lock().unwrap();
    if job.as_ref().is_some_and(|j| j.busy) {
        return Err("已有下载任务正在运行".into());
    }
    STOP.store(0, Ordering::SeqCst);
    *job = Some(Status {
        phase: "准备中".into(),
        target,
        busy: true,
        ..Default::default()
    });
    let worker = std::thread::Builder::new()
        .name("component-download".into())
        .spawn(move || {
            let progress = |phase: &str, done, total| {
                if let Some(j) = JOB.lock().unwrap().as_mut() {
                    if j.phase != phase {
                        j.phase = phase.into()
                    }
                    j.done = done;
                    j.total = total;
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&progress)))
                .unwrap_or_else(|_| Err("下载任务异常终止".into()));
            let mut state = JOB.lock().unwrap();
            let j = state.as_mut().unwrap();
            j.busy = false;
            match result {
                Ok(path) => {
                    j.phase = "已完成".into();
                    j.output = Some(path);
                }
                Err(e) => match STOP.load(Ordering::SeqCst) {
                    CANCEL => {
                        j.phase = "已取消".into();
                        j.done = 0;
                        if e.starts_with("清理失败") {
                            j.message = e
                        }
                    }
                    PAUSE => {
                        j.phase = "已暂停".into();
                        j.message = "已保留下载进度".into()
                    }
                    _ => {
                        j.phase = "失败".into();
                        j.message = e;
                    }
                },
            }
        });
    if let Err(e) = worker {
        *job = None;
        return Err(e.to_string());
    }
    Ok(())
}

type Progress<'a> = dyn Fn(&str, u64, Option<u64>) + 'a;
fn check(stop: &AtomicU8) -> Result<(), String> {
    if stop.load(Ordering::SeqCst) != 0 {
        Err("已停止".into())
    } else {
        Ok(())
    }
}
fn io(e: std::io::Error) -> String {
    format!("文件操作失败：{e}")
}
fn len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(windows)]
fn space(path: &Path, needed: u64) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            free: *mut u64,
            total: *mut u64,
            all: *mut u64,
        ) -> i32;
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0;
    let null = std::ptr::null_mut();
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, null, null) } == 0 {
        return Err(io(std::io::Error::last_os_error()));
    }
    if free < needed {
        return Err(format!(
            "空间不足，还需 {} MiB",
            (needed - free).div_ceil(1 << 20)
        ));
    }
    Ok(())
}
#[cfg(unix)]
fn space(path: &Path, needed: u64) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| "无效下载路径")?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure on success. Use available, not reserved blocks.
    if unsafe { libc::statvfs(name.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io(std::io::Error::last_os_error()));
    }
    let fs = unsafe { info.assume_init() };
    let free = (fs.f_bavail as u64).saturating_mul(fs.f_frsize as u64);
    if needed > free {
        return Err(format!("空间不足，还需 {} MiB", (needed-free).div_ceil(1<<20)));
    }
    Ok(())
}

#[cfg(unix)]
fn lock_cache(dir: &Path) -> Result<File, String> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let f = File::options().write(true).create(true).truncate(false)
        .custom_flags(libc::O_NOFOLLOW).open(dir.join("task.lock")).map_err(io)?;
    // Closing the descriptor releases the lock on every return path.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!("无法独占下载缓存：{}", std::io::Error::last_os_error()));
    }
    Ok(f)
}

#[cfg(all(test,unix))]
#[test]
fn cache_disk_and_lock() {
    let dir = std::env::temp_dir().join(crate::store::new_turn_id());
    fs::create_dir(&dir).unwrap();
    space(&dir, 1).unwrap();
    assert!(space(&dir,u64::MAX).is_err());
    let lock = lock_cache(&dir).unwrap();
    assert!(lock_cache(&dir).is_err());
    drop(lock);
    drop(lock_cache(&dir).unwrap());
    fs::remove_file(dir.join("task.lock")).unwrap();
    fs::remove_dir(dir).unwrap();
}

enum TransferMsg {
    Headers {
        status: u16,
        content_len: Option<u64>,
        content_range: Option<String>,
    },
    Data(Vec<u8>),
    End,
    Err(crate::http::NetError),
}

fn transfer(p: &Package, dir: &Path, stop: &AtomicU8, progress: &Progress) -> Result<(), String> {
    let part = dir.join("download.part");
    let mut retries = 0;
    let mut restarted = false;
    let mut url = p.url.as_str();
    let mut fallback = p.fallback.as_deref();
    loop {
        check(stop)?;
        let offset = len(&part);
        if p.size == Some(offset) {
            return Ok(());
        }
        if offset >= MAX || p.size.is_some_and(|n| offset > n) {
            fs::remove_file(&part).map_err(io)?;
            continue;
        }
        space(dir, p.size.unwrap_or(offset) - offset)?;
        progress("下载中", offset, p.size);

        let parsed = reqwest::Url::parse(url).map_err(|_| "下载链接无效".to_string())?;
        let https_only = !cfg!(test);
        if (https_only && parsed.scheme() != "https")
            || !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err("只支持不含用户凭据的安全下载链接".into());
        }
        check(stop)?;

        let route = crate::http::web_route();
        let queued = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queued_bg = queued.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _pending = crate::http::Pending(crate::http::spawn(async move {
            let mut active_route = route;
            let mut resp = loop {
                let client = match crate::http::component_client(active_route.clone(), https_only) {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = tx.send(TransferMsg::Err(crate::http::NetError::Invalid));
                        return;
                    }
                };
                let mut req = client.get(parsed.clone());
                if offset > 0 {
                    req = req.header("Range", format!("bytes={offset}-"));
                }
                match req.send().await {
                    Ok(r) => break r,
                    Err(e) => {
                        if e.is_connect() && active_route.take().is_some() {
                            continue;
                        }
                        let e = e.without_url();
                        let _ = tx.send(TransferMsg::Err(crate::http::classify(&e)));
                        return;
                    }
                }
            };
            let status = resp.status().as_u16();
            let content_len = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
            let content_range = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if tx
                .send(TransferMsg::Headers {
                    status,
                    content_len,
                    content_range,
                })
                .is_err()
            {
                return;
            }
            if !matches!(status, 200 | 206) || (offset > 0 && status == 200) {
                let _ = tx.send(TransferMsg::End);
                return;
            }
            loop {
                while queued_bg.load(Ordering::Relaxed) > 2 * 1024 * 1024 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        queued_bg.fetch_add(chunk.len(), Ordering::Relaxed);
                        if tx.send(TransferMsg::Data(chunk.to_vec())).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(TransferMsg::End);
                        return;
                    }
                    Err(e) => {
                        let e = e.without_url();
                        let _ = tx.send(TransferMsg::Err(crate::http::classify(&e)));
                        return;
                    }
                }
            }
        }));

        let stall_secs = if p.fallback.is_some() { 18 } else { 45 };
        let stall_window = Duration::from_secs(stall_secs);
        let mut last_activity = Instant::now();
        let mut speed_since = last_activity;
        let mut speed_bytes = 0u64;
        let mut http_status = 0u16;
        let mut known_total: Option<u64> = None;
        let mut range_invalid = false;
        let mut net_err: Option<crate::http::NetError> = None;
        let mut out_file: Option<File> = None;
        let mut cur_len = offset;

        let abort_err = crate::http::blocking_wait(|| -> Result<(), String> {
            loop {
                check(stop)?;
                if last_activity.elapsed() >= stall_window {
                    net_err = Some(crate::http::NetError::Timeout);
                    break;
                }
                if out_file.is_some() && speed_since.elapsed() >= stall_window {
                    if speed_bytes < 1024 * stall_secs {
                        net_err = Some(crate::http::NetError::Timeout);
                        break;
                    }
                    speed_since = Instant::now();
                    speed_bytes = 0;
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        net_err = Some(crate::http::NetError::Interrupted);
                        break;
                    }
                    Ok(TransferMsg::Headers {
                        status,
                        content_len,
                        content_range,
                    }) => {
                        http_status = status;
                        last_activity = Instant::now();
                        speed_since = last_activity;
                        if status == 200 && offset == 0 {
                            known_total = content_len;
                        } else if status == 206 && offset > 0 {
                            match content_range
                                .as_deref()
                                .and_then(|r| crate::http::parse_content_range(r, offset))
                            {
                                Some((end, total))
                                    if content_len.map_or(true, |cl| end - offset + 1 == cl) =>
                                {
                                    known_total = Some(total);
                                }
                                _ => {
                                    range_invalid = true;
                                    break;
                                }
                            }
                        } else {
                            continue;
                        }
                        if known_total.is_some_and(|t| {
                            t == 0 || t > MAX || p.size.is_some_and(|expected| expected != t)
                        }) {
                            return Err("下载大小超限或与清单不符".into());
                        }
                        if let Some(t) = known_total {
                            space(dir, t.saturating_sub(offset))?;
                        }
                        progress("下载中", cur_len, p.size.or(known_total));
                        let f = if offset > 0 {
                            File::options().write(true).append(true).open(&part)
                        } else {
                            File::create(&part)
                        }
                        .map_err(io)?;
                        out_file = Some(f);
                    }
                    Ok(TransferMsg::Data(chunk)) => {
                        queued.fetch_sub(chunk.len(), Ordering::Relaxed);
                        check(stop)?;
                        let next_len = cur_len + chunk.len() as u64;
                        if next_len > MAX
                            || p.size.or(known_total).is_some_and(|t| next_len > t)
                        {
                            return Err("下载大小超限或与清单不符".into());
                        }
                        if let Some(f) = out_file.as_mut() {
                            f.write_all(&chunk).map_err(io)?;
                        }
                        cur_len = next_len;
                        last_activity = Instant::now();
                        speed_bytes += chunk.len() as u64;
                        progress("下载中", cur_len, p.size.or(known_total));
                        check(stop)?;
                    }
                    Ok(TransferMsg::End) => break,
                    Ok(TransferMsg::Err(e)) => {
                        net_err = Some(e);
                        break;
                    }
                }
            }
            Ok(())
        });
        drop(out_file);
        drop(_pending);
        abort_err?;

        let n = len(&part);
        check(stop)?;
        if net_err.is_none()
            && !range_invalid
            && n > 0
            && ((http_status == 200 && offset == 0) || (http_status == 206 && offset > 0))
            && p.size.or(known_total).map_or(true, |t| t == n)
        {
            return Ok(());
        }
        if !restarted
            && offset > 0
            && (range_invalid
                || http_status == 416
                || (http_status == 200 && net_err.is_none()))
        {
            restarted = true;
            // A complete partial may have survived shutdown immediately before verification.
            if http_status == 416 && checksum(p, &part, stop, progress)? == p.sha256 {
                return Ok(());
            }
            fs::remove_file(&part).map_err(io)?;
            continue;
        }
        // Large transfers can span multiple short connections. Only reset the
        // failure budget after the server actually continued a partial file.
        if offset > 0 && http_status == 206 && n >= offset + (1 << 20) && known_total.is_some() {
            retries = 0;
        }
        // Keep the original manifest, checksum and partial file across routes.
        if let Some(next) = fallback.take() {
            let incomplete = net_err.is_none()
                && matches!(http_status, 200 | 206)
                && p.size.or(known_total).is_some_and(|t| n < t);
            if net_err.is_some() || http_status >= 400 || incomplete {
                check(stop)?;
                progress("切换备用线路", n, p.size);
                url = next;
                retries = 0;
                restarted = false;
                continue;
            }
        }
        let transient_net = matches!(
            net_err,
            Some(
                crate::http::NetError::Dns
                    | crate::http::NetError::Connect
                    | crate::http::NetError::Timeout
                    | crate::http::NetError::Tls
                    | crate::http::NetError::Interrupted
            )
        );
        let transient_eof = net_err.is_none()
            && matches!(http_status, 200 | 206)
            && p.size.or(known_total).is_some_and(|t| n < t);
        let transient_http = matches!(http_status, 408 | 429 | 500 | 502 | 503 | 504);
        if retries >= 2 || !(transient_net || transient_eof || transient_http) {
            return Err(if http_status > 0 {
                format!("下载失败（HTTP {http_status}）")
            } else {
                format!("下载失败（{:?}）", net_err.unwrap_or(crate::http::NetError::Interrupted))
            });
        }
        retries += 1;
        progress("准备重试", n, p.size.or(known_total));
        for _ in 0..10 * retries {
            check(stop)?;
            std::thread::sleep(Duration::from_millis(100))
        }
    }
}

// Only packages from Google's HTTPS index can use its legacy SHA-1 checksums.
fn checksum(
    p: &Package,
    path: &Path,
    stop: &AtomicU8,
    progress: &Progress,
) -> Result<String, String> {
    if p.sha256.len() == 40 {
        digest::<sha1::Sha1>(path, stop, progress)
    } else {
        digest::<Sha256>(path, stop, progress)
    }
}

fn digest<H: Digest>(path: &Path, stop: &AtomicU8, progress: &Progress) -> Result<String, String> {
    let mut file = File::open(path).map_err(io)?;
    let mut hash = H::new();
    let mut buf = vec![0; 256 * 1024];
    let mut n = 0;
    let size = len(path);
    loop {
        check(stop)?;
        let count = file.read(&mut buf).map_err(io)?;
        if count == 0 {
            break;
        }
        hash.update(&buf[..count]);
        n += count as u64;
        progress("校验中", n, Some(size));
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn entry_path(name: &str) -> Result<PathBuf, String> {
    let mut path = PathBuf::new();
    for part in name.strip_suffix('/').unwrap_or(name).split('/') {
        let stem = part
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        if part.is_empty()
            || part.ends_with([' ', '.'])
            || part.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || part.chars().any(char::is_control)
            || matches!(
                stem.as_str(),
                "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
            )
            || (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem[3..].chars().all(|c| c.is_numeric())
        {
            return Err("ZIP 含不安全或不兼容的路径".into());
        }
        path.push(part);
    }
    Ok(path)
}

fn unpack(file: &Path, stage: &Path, stop: &AtomicU8, progress: &Progress) -> Result<(), String> {
    let mut zip =
        zip::ZipArchive::new(File::open(file).map_err(io)?).map_err(|_| "无法读取 ZIP 文件")?;
    if zip.is_empty() || zip.len() > 100_000 {
        return Err("ZIP 为空或文件数过多".into());
    }
    let mut total = 0u64;
    for i in 0..zip.len() {
        check(stop)?;
        let e = zip
            .by_index(i)
            .map_err(|_| "ZIP 文件损坏或使用了不支持的压缩方式")?;
        entry_path(e.name())?;
        if e.is_symlink() || e.encrypted() {
            return Err("不支持链接或加密的 ZIP 条目".into());
        }
        total = total
            .checked_add(e.size())
            .filter(|n| *n <= UNPACK_MAX)
            .ok_or("解压大小超过 48 GiB")?;
    }
    space(stage, total)?;
    let mut done = 0;
    let mut buf = vec![0u8; 256 * 1024];
    progress("解压中", 0, Some(total));
    for i in 0..zip.len() {
        check(stop)?;
        let mut e = zip.by_index(i).map_err(|_| "ZIP 条目损坏")?;
        let target = stage.join(entry_path(e.name())?);
        if e.is_dir() {
            fs::create_dir_all(target).map_err(io)?;
            continue;
        }
        fs::create_dir_all(target.parent().unwrap()).map_err(io)?;
        let mut out = File::create_new(target).map_err(io)?;
        let mut left = e.size();
        loop {
            check(stop)?;
            let n = e.read(&mut buf).map_err(|_| "ZIP 内容损坏")?;
            if n == 0 {
                break;
            }
            left = left.checked_sub(n as u64).ok_or("解压大小与目录不符")?;
            out.write_all(&buf[..n]).map_err(io)?;
            done += n as u64;
            progress("解压中", done, Some(total));
        }
        if left != 0 {
            return Err("ZIP 条目不完整".into());
        }
    }
    Ok(())
}

fn run(p: &Package, dir: &Path, stop: &AtomicU8, progress: &Progress) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(io)?;
    // Serialize writes even if another desktop process uses the same cache.
    #[cfg(windows)]
    let _lock = {
        use std::os::windows::fs::OpenOptionsExt;
        File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.join("task.lock"))
            .map_err(|e| format!("下载缓存不可写或正被占用：{e}"))?
    };
    #[cfg(unix)]
    let _lock = lock_cache(dir)?;
    let result = prepare(p, dir, stop, progress);
    if result.is_err() && stop.load(Ordering::SeqCst) == CANCEL {
        if let Err(e) = fs::remove_file(dir.join("download.part")) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("清理失败：{e}"));
            }
        }
    }
    result
}

fn prepare(
    p: &Package,
    dir: &Path,
    stop: &AtomicU8,
    progress: &Progress,
) -> Result<PathBuf, String> {
    let part = dir.join("download.part");
    let file = dir.join("package.bin");
    let dest = dir.join("files");
    if !file.exists() {
        check(stop)?;
        let result = transfer(p, dir, stop, progress);
        let _ = fs::remove_file(dir.join("headers.tmp"));
        result?;
    }
    let source = if file.exists() { &file } else { &part };
    if checksum(p, source, stop, progress)? != p.sha256 || p.size.is_some_and(|n| len(source) != n)
    {
        if source == &part {
            fs::remove_file(&part).map_err(io)?;
        } else {
            return Err("缓存文件与清单不符，请移走损坏的缓存后重试".into());
        }
        return Err(format!(
            "{} 或大小校验失败，已移除不完整的下载",
            if p.sha256.len() == 40 {
                "SHA-1"
            } else {
                "SHA-256"
            }
        ));
    }
    check(stop)?;
    if source == &part {
        fs::rename(&part, &file).map_err(io)?;
    }
    if !p.unzip {
        return Ok(file);
    }
    if dest.exists() {
        return Err(format!(
            "解压目录已存在，未覆盖已有文件：{}",
            dest.display()
        ));
    }
    let stage = dir.join(format!("staging-{}", crate::store::new_turn_id()));
    fs::create_dir(&stage).map_err(io)?;
    let result = unpack(&file, &stage, stop, progress)
        .and_then(|_| check(stop))
        .and_then(|_| fs::rename(&stage, &dest).map_err(io));
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result.map(|_| dest)
}

#[cfg(test)]
mod tests;
