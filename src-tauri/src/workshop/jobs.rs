//! Single-slot asynchronous artifact staging and one-time streaming delivery.
use std::{
    collections::hash_map::RandomState, fs::{self, File}, hash::{BuildHasher, Hasher},
    path::{Path, PathBuf}, sync::{atomic::{AtomicU64, Ordering}, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const TTL: Duration = Duration::from_secs(300);
const MAX_BYTES: u64 = 256 << 20;

struct Scratch(Option<PathBuf>);
impl Scratch {
    fn path(&self) -> &Path { self.0.as_deref().expect("active scratch") }
    #[cfg(any(unix, test))]
    fn remove_now(&mut self) -> Result<(), String> {
        if let Some(p) = self.0.as_ref() {
            fs::remove_dir_all(p).map_err(|_| String::from("清理临时目录失败"))?;
            self.0 = None;
        }
        Ok(())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { if let Some(p) = self.0.take() { let _ = fs::remove_dir_all(p); } }
}

enum State { Running, Ready(String, File, Scratch), Failed(String) }
struct Job { id: u64, owner: String, expires: Option<Instant>, state: State }
struct Hub { slot: Mutex<Option<Job>>, wake: Condvar, seq: AtomicU64 }

static HUB: Hub = Hub::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
fn valid_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len()) && b[0].is_ascii_alphanumeric() && !s.contains("..")
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn make_temp_dir(seq: &AtomicU64) -> Result<Scratch, String> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64);
        let dir = base.join(format!("qgenie-job-{}-{:016x}-{}", std::process::id(), h.finish(), seq.fetch_add(1, Ordering::Relaxed)));
        #[cfg(unix)]
        let res = { use std::os::unix::fs::DirBuilderExt; fs::DirBuilder::new().mode(0o700).create(&dir) };
        #[cfg(not(unix))]
        let res = fs::create_dir(&dir);
        match res {
            Ok(()) => return Ok(Scratch(Some(dir))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => break,
        }
    }
    Err("无法创建私有临时目录".into())
}

fn prepare(scratch: Scratch, out: &Path) -> Result<(String, File, Scratch), String> {
    let base = scratch.path().canonicalize().map_err(|_| String::from("临时目录不可用"))?;
    let name = out.file_name().and_then(|s| s.to_str()).filter(|s| valid_name(s))
        .ok_or_else(|| String::from("交付文件名不安全"))?.to_owned();
    if out.parent().and_then(|p| p.canonicalize().ok()).as_ref() != Some(&base) {
        return Err("交付文件必须为临时目录直接子文件".into());
    }
    let target = base.join(&name);
    let lmeta = fs::symlink_metadata(&target).map_err(|_| String::from("交付文件不存在"))?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err("交付文件不可为链接或特殊文件".into());
    }
    let file = File::open(&target).map_err(|_| String::from("无法打开交付文件"))?;
    let fmeta = file.metadata().map_err(|_| String::from("无法读取交付文件属性"))?;
    if !fmeta.is_file() || fmeta.len() > MAX_BYTES { return Err("交付文件超过 256 MiB 上限".into()); }
    #[cfg(unix)]
    let mut scratch = scratch;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (lmeta.dev(), lmeta.ino()) != (fmeta.dev(), fmeta.ino()) || fmeta.nlink() > 1 {
            return Err("交付文件链接校验失败".into());
        }
        scratch.remove_now()?;
    }
    Ok((name, file, scratch))
}

impl Hub {
    const fn new() -> Self { Self { slot: Mutex::new(None), wake: Condvar::new(), seq: AtomicU64::new(0) } }

    fn purge(&self, g: &mut Option<Job>) {
        if g.as_ref().and_then(|j| j.expires).is_some_and(|exp| Instant::now() >= exp) {
            drop(g.take());
            self.wake.notify_all();
        }
    }

    fn start_with(
        &'static self, owner: String, ttl: Duration,
        work: impl FnOnce(&Path) -> Result<PathBuf, String> + Send + 'static,
    ) -> Result<(), String> {
        if owner.is_empty() || owner.len() > 128 || !owner.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("任务票据无效".into());
        }
        let mut g = lock(&self.slot);
        self.purge(&mut g);
        if g.is_some() { return Err("当前已有交付任务，请稍后重试".into()); }
        let scratch = make_temp_dir(&self.seq)?;
        let id = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        *g = Some(Job { id, owner, expires: None, state: State::Running });
        drop(g);

        if std::thread::Builder::new().name("qgenie-job".into()).spawn(move || {
            let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(scratch.path()))) {
                Ok(Ok(out)) => prepare(scratch, &out),
                Ok(Err(e)) => { drop(scratch); Err(if e.is_empty() { "任务执行失败".into() } else { e }) }
                Err(_) => { drop(scratch); Err("任务执行异常中断".into()) }
            };
            let mut g = lock(&self.slot);
            let deadline = Instant::now() + ttl;
            let Some(job) = g.as_mut().filter(|j| j.id == id) else { return; };
            job.expires = Some(deadline);
            match outcome {
                Ok((name, file, sc)) => {
                    job.state = State::Ready(name, file, sc);
                    while g.as_ref().is_some_and(|j| j.id == id) {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() { drop(g.take()); break; }
                        g = self.wake.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner()).0;
                    }
                }
                Err(err) => job.state = State::Failed(err),
            }
        }).is_err() {
            let mut g = lock(&self.slot);
            if g.as_ref().is_some_and(|j| j.id == id) { *g = None; }
            return Err("无法启动后台任务".into());
        }
        Ok(())
    }

    fn take(&self, owner: &str) -> Result<Option<(String, File)>, String> {
        let mut g = lock(&self.slot);
        self.purge(&mut g);
        let Some(job) = g.as_ref().filter(|j| eq_ct(j.owner.as_bytes(), owner.as_bytes())) else {
            return Err("交付任务不存在或已过期".into());
        };
        if matches!(job.state, State::Running) { return Ok(None); }
        let job = g.take().unwrap();
        self.wake.notify_all();
        drop(g);
        match job.state {
            State::Ready(name, file, sc) => { drop(sc); Ok(Some((name, file))) }
            State::Failed(err) => Err(err),
            State::Running => unreachable!(),
        }
    }
}

pub(crate) fn start(owner: String, work: impl FnOnce(&Path) -> Result<PathBuf, String> + Send + 'static) -> Result<(), String> {
    HUB.start_with(owner, TTL, work)
}
pub(crate) fn take(owner: &str) -> Result<Option<(String, File)>, String> { HUB.take(owner) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, sync::mpsc};

    fn hub() -> &'static Hub { Box::leak(Box::new(Hub::new())) }
    fn poll(h: &Hub, owner: &str) -> Result<(String, File), String> {
        for _ in 0..200 {
            if let Some(v) = h.take(owner)? { return Ok(v); }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timeout");
    }

    #[test]
    fn slot_auth_validation_panic_and_expiry() {
        let (tx, rx) = mpsc::channel();
        let (dtx, drx) = mpsc::channel();
        start("tk-ok".into(), move |d| {
            dtx.send(d.to_path_buf()).unwrap();
            let p = d.join("app-1.apk");
            fs::write(&p, b"apk").unwrap();
            let _ = rx.recv();
            Ok(p)
        }).unwrap();
        let main_dir = drx.recv().unwrap();
        assert!(start("other".into(), |_| Err("x".into())).is_err());
        assert!(take("wrong").is_err() && take("tk-ok").unwrap().is_none());
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(take("wrong").is_err());
        let (name, mut f) = poll(&HUB, "tk-ok").unwrap();
        #[cfg(target_os = "linux")]
        assert!(!main_dir.exists());
        let mut out = Vec::new();
        f.read_to_end(&mut out).unwrap();
        drop(f);
        let _ = fs::remove_dir_all(&main_dir);
        assert_eq!((name.as_str(), out.as_slice()), ("app-1.apk", b"apk".as_slice()));
        assert!(take("tk-ok").is_err());

        let h = hub();
        h.start_with("t1".into(), TTL, |d| { fs::create_dir(d.join("s")).unwrap(); let p = d.join("s/a.apk"); fs::write(&p, b"1").unwrap(); Ok(p) }).unwrap();
        assert!(poll(h, "t1").is_err());
        h.start_with("t2".into(), TTL, |d| { let p = d.join("big.apk"); File::create(&p).unwrap().set_len(MAX_BYTES + 1).unwrap(); Ok(p) }).unwrap();
        assert!(poll(h, "t2").is_err());
        let (ptx, prx) = mpsc::channel();
        h.start_with("t3".into(), TTL, move |d| -> Result<PathBuf, String> { ptx.send(d.to_path_buf()).unwrap(); panic!("boom") }).unwrap();
        assert!(poll(h, "t3").is_err() && !prx.recv().unwrap().exists());

        let (etx, erx) = mpsc::channel();
        h.start_with("t4".into(), Duration::from_millis(40), move |d| {
            etx.send(d.to_path_buf()).unwrap();
            let p = d.join("ok.zip");
            File::create(&p).unwrap().set_len(MAX_BYTES).unwrap();
            Ok(p)
        }).unwrap();
        let exp_dir = erx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(90));
        assert!(!exp_dir.exists() && h.take("t4").is_err());
    }

    #[test]
    fn disarmed_scratch_never_deletes_recreated_path() {
        let mut sc = make_temp_dir(&HUB.seq).unwrap();
        let path = sc.path().to_path_buf();
        fs::write(path.join("artifact.apk"), b"1").unwrap();
        sc.remove_now().unwrap();
        assert!(!path.exists());
        fs::create_dir(&path).unwrap();
        let bystander = path.join("bystander.txt");
        fs::write(&bystander, b"keep").unwrap();
        drop(sc);
        assert!(bystander.is_file());
        let _ = fs::remove_dir_all(&path);

        #[cfg(unix)]
        {
            let h = hub();
            let (tx, rx) = mpsc::channel();
            h.start_with("u1".into(), Duration::from_millis(50), move |d| {
                tx.send(d.to_path_buf()).unwrap();
                let p = d.join("a.apk");
                fs::write(&p, b"ok").unwrap();
                Ok(p)
            }).unwrap();
            let dir = rx.recv().unwrap();
            for _ in 0..100 {
                if !dir.exists() { break; }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(!dir.exists());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("other.txt"), b"safe").unwrap();
            let (_, _f) = poll(h, "u1").unwrap();
            assert!(dir.join("other.txt").is_file());
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
