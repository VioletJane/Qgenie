//! Desktop-only, content-addressed component cache. No installation or execution here.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU8, Ordering},
        Mutex,
    },
    time::Duration,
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
    busy: bool,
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

fn header_total(headers: &Path, offset: u64) -> Option<u64> {
    let mut buf = Vec::new();
    File::open(headers)
        .ok()?
        .take(65536)
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf).to_ascii_lowercase();
    let last = text.lines().rev().find(|l| l.starts_with("http/"))?;
    let last = &text[text.rfind(last)?..];
    if !last.contains("\r\n\r\n") {
        return None;
    }
    match last.split_whitespace().nth(1)? {
        "200" => last
            .lines()
            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok()),
        "206" => last.lines().find_map(|l| {
            let r = l
                .strip_prefix("content-range:")?
                .trim()
                .strip_prefix("bytes ")?;
            let (range, total) = r.split_once('/')?;
            if range.split_once('-')?.0.parse::<u64>().ok()? != offset {
                return None;
            }
            total.parse().ok()
        }),
        _ => None,
    }
}

fn transfer(p: &Package, dir: &Path, stop: &AtomicU8, progress: &Progress) -> Result<(), String> {
    let part = dir.join("download.part");
    let headers = dir.join("headers.tmp");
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
        let mut cmd = crate::platform::curl()?;
        let protocol = if cfg!(test) { "=http,https" } else { "=https" };
        cmd.args([
            "-q",
            "-s",
            "--globoff",
            "-fL",
            "--proto",
            protocol,
            "--proto-redir",
            protocol,
            "--max-redirs",
            "6",
            "--connect-timeout",
            "15",
            "--speed-limit",
            "1024",
            "--speed-time",
            if p.fallback.is_some() { "18" } else { "45" },
            "--max-filesize",
            &MAX.to_string(),
            "-w",
            "%{http_code}",
            "-D",
        ])
        .arg(&headers)
        .arg("-o")
        .arg(&part);
        if offset > 0 {
            cmd.args(["-C", "-"]);
        }
        if cfg!(test) {
            cmd.args(["--noproxy", "*"]);
        } else {
            crate::host::apply_curl_proxy(&mut cmd);
        }
        check(stop)?;
        if headers.exists() {
            fs::remove_file(&headers).map_err(io)?;
        }
        let mut child = cmd
            .args(["--", url])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("无法启动 curl：{e}"))?;
        let mut total = None;
        let status = loop {
            let n = len(&part);
            let known = total.or_else(|| header_total(&headers, offset));
            let valid = check(stop).and_then(|_| {
                if n > MAX
                    || known
                        .is_some_and(|t| t > MAX || p.size.is_some_and(|expected| expected != t))
                {
                    return Err("下载大小超限或与清单不符".into());
                }
                if total != known {
                    space(dir, known.unwrap_or(0).saturating_sub(n))?;
                }
                Ok(())
            });
            if let Err(e) = valid {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
            total = known;
            progress("下载中", n, p.size.or(total));
            if let Some(s) = child.try_wait().map_err(io)? {
                break s;
            }
            std::thread::sleep(Duration::from_millis(150));
        };
        let mut http = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut http)
            .map_err(io)?;
        let n = len(&part);
        check(stop)?;
        if status.success()
            && n > 0
            && (http == "200" || http == "206")
            && p.size.or(total).map_or(true, |t| t == n)
        {
            return Ok(());
        }
        if !restarted
            && offset > 0
            && (status.code() == Some(33) || http == "416" || http == "200" && status.success())
        {
            restarted = true;
            // A complete partial may have survived shutdown immediately before verification.
            if http == "416" && checksum(p, &part, stop, progress)? == p.sha256 {
                return Ok(());
            }
            fs::remove_file(&part).map_err(io)?;
            continue;
        }
        // Large transfers can span multiple short connections. Only reset the
        // failure budget after the server actually continued a partial file.
        if offset > 0 && http == "206" && n >= offset + (1 << 20) && total.is_some() {
            retries = 0;
        }
        // Keep the original manifest, checksum and partial file across routes.
        if let Some(next) = fallback.take() {
            if matches!(status.code(), Some(5 | 6 | 7 | 18 | 22 | 28 | 35 | 47 | 52 | 55 | 56 | 60))
                || status.success() && p.size.is_some_and(|t| n < t)
            {
                check(stop)?;
                progress("切换备用线路", n, p.size);
                url = next;
                retries = 0;
                restarted = false;
                continue;
            }
        }
        if retries >= 2
            || !(matches!(status.code(), Some(5 | 6 | 7 | 18 | 28 | 52 | 55 | 56))
                || matches!(http.as_str(), "408" | "429" | "500" | "502" | "503" | "504"))
        {
            return Err(format!(
                "下载失败（HTTP {http}，curl {}）",
                status.code().unwrap_or(-1)
            ));
        }
        retries += 1;
        progress("准备重试", n, p.size.or(total));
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
