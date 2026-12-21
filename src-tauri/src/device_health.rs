//! 设备框架级只读健康度探活（无常驻线程、不靠静屏判死、不自动重启设备）。
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(4);
const MAX_BACKOFF_SECS: u64 = 15;
const MAX_DEVICES: usize = 64;
const PROBE_SH: &str = "pidof system_server; echo __QG_H__; cmd activity get-current-user";
type Snap = (&'static str, &'static str, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sample { Healthy(u32), Fault(&'static str) }

#[derive(Default)]
struct Tracker { pid: Option<u32>, failures: u32, was_unresponsive: bool, generation: u64 }

impl Tracker {
    fn step(&mut self, sample: Sample) -> (Snap, Duration) {
        match sample {
            Sample::Fault(why) => {
                self.failures = self.failures.saturating_add(1);
                let ttl = Duration::from_secs((4 * u64::from(self.failures)).min(MAX_BACKOFF_SECS));
                let (st, msg) = if self.failures >= 2 { self.was_unresponsive = true; ("unresponsive", "系统框架连续无响应") } else { ("busy", why) };
                ((st, msg, self.generation), ttl)
            }
            Sample::Healthy(pid) => {
                let pid_changed = pid != 0 && self.pid.is_some_and(|old| old != pid);
                let recovering = self.was_unresponsive || pid_changed;
                if pid != 0 { self.pid = Some(pid); }
                self.failures = 0;
                self.was_unresponsive = false;
                let (st, msg) = if recovering {
                    self.generation += 1;
                    ("recovering", if pid_changed { "系统服务已重启恢复" } else { "系统框架刚恢复响应" })
                } else {
                    ("online", "系统运行正常")
                };
                ((st, msg, self.generation), CACHE_TTL)
            }
        }
    }
}

struct Entry { in_flight: bool, seq: u64, touched: Instant, valid_until: Option<Instant>, last: Option<Result<Snap, String>>, tracker: Tracker }
struct Slot { mu: Mutex<Entry>, cv: Condvar }
type Registry = Mutex<HashMap<String, Arc<Slot>>>;

fn render(res: &Result<Snap, String>) -> Result<Value, String> {
    res.as_ref().map(|&(s, r, g)| json!({ "state": s, "reason": r, "generation": g })).map_err(Clone::clone)
}

fn acquire_slot(reg: &Registry, serial: &str, now: Instant) -> Result<Arc<Slot>, String> {
    let mut map = reg.lock().unwrap();
    if let Some(s) = map.get(serial) { return Ok(s.clone()); }
    if map.len() >= MAX_DEVICES {
        let victim = map.iter()
            .filter_map(|(k, v)| v.mu.try_lock().ok().filter(|e| !e.in_flight).map(|e| (k.clone(), e.touched)))
            .min_by_key(|(_, t)| *t).map(|(k, _)| k).ok_or("并发健康探测设备数已达上限")?;
        map.remove(&victim);
    }
    let entry = Entry { in_flight: false, seq: 0, touched: now, valid_until: None, last: None, tracker: Tracker::default() };
    let slot = Arc::new(Slot { mu: Mutex::new(entry), cv: Condvar::new() });
    map.insert(serial.to_owned(), slot.clone());
    Ok(slot)
}

fn check_with(reg: &Registry, serial: &str, probe: impl FnOnce() -> Result<Sample, String>) -> Result<Value, String> {
    let (now, slot) = (Instant::now(), acquire_slot(reg, serial, Instant::now())?);
    let mut e = slot.mu.lock().unwrap();
    if let Some(res @ Ok(_)) = e.last.as_ref().filter(|_| e.valid_until.is_some_and(|u| now < u)) {
        let out = render(res);
        e.touched = now;
        return out;
    }
    if e.in_flight {
        let seq = e.seq;
        let (e, _) = slot.cv.wait_timeout_while(e, Duration::from_millis(2500), |s| s.in_flight && s.seq == seq).unwrap();
        return if e.seq == seq { Err("健康探测等待超时".into()) } else { render(e.last.as_ref().ok_or("健康探测失败")?) };
    }
    (e.in_flight, e.touched) = (true, now);
    drop(e);

    struct Guard<'a>(&'a Slot, bool);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            if self.1 {
                let mut e = self.0.mu.lock().unwrap();
                (e.in_flight, e.seq) = (false, e.seq.wrapping_add(1));
                self.0.cv.notify_all();
            }
        }
    }
    let (mut reset, res, done) = (Guard(&slot, true), probe(), Instant::now());
    let mut e = slot.mu.lock().unwrap();
    let (stored, until) = match res {
        Ok(sample) => { let (s, ttl) = e.tracker.step(sample); (Ok(s), Some(done + ttl)) }
        Err(err) => (Err(err), None),
    };
    let out = render(&stored);
    (e.last, e.valid_until, e.touched, e.in_flight, e.seq, reset.1) = (Some(stored), until, done, false, e.seq.wrapping_add(1), false);
    slot.cv.notify_all();
    out
}

fn parse_output(stdout: &[u8], ok: bool) -> Sample {
    let text = String::from_utf8_lossy(stdout);
    let Some((pid_part, user_part)) = text.split_once("__QG_H__") else { return Sample::Fault("系统服务未响应"); };
    let pid = pid_part.split_whitespace().next().and_then(|s| s.parse::<u32>().ok()).filter(|&p| p > 0);
    let user_ok = ok && user_part.lines().map(str::trim).find(|l| !l.is_empty()).and_then(|l| l.parse::<u32>().ok()).is_some();
    // Some Android builds hide system PIDs from shell. A valid user still proves responsiveness.
    if user_ok { Sample::Healthy(pid.unwrap_or(0)) }
    else if pid.is_some() { Sample::Fault("系统服务暂未就绪") }
    else { Sample::Fault("系统服务未运行") }
}

pub(crate) fn check(adb: &str, serial: &str) -> Result<Value, String> {
    static SLOTS: OnceLock<Registry> = OnceLock::new();
    let (adb, serial) = (adb.trim(), serial.trim());
    if adb.is_empty() || serial.is_empty() { return Err("设备参数无效".into()); }
    check_with(SLOTS.get_or_init(Mutex::default), serial, || {
        let mut cmd = crate::host::background(adb);
        cmd.args(["-s", serial, "shell", PROBE_SH]);
        match crate::ui::Budget::default().cap(2200).output_with_status(&mut cmd) {
            Ok(out) if !out.status.success() && ["Permission Denial", "not found", "Unknown command", "SecurityException"]
                .iter().any(|msg| String::from_utf8_lossy(&out.stderr).contains(msg)
                    || String::from_utf8_lossy(&out.stdout).contains(msg)) => Err("系统不支持当前健康探测".into()),
            Ok(out) => Ok(parse_output(&out.stdout, out.status.success())),
            Err(e) if e.contains("超时") || e.contains("中断") || e.contains("超过") => Ok(Sample::Fault("系统响应超时")),
            Err(e) => Err(e),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn 状态转移_退避与输出解析() {
        assert_eq!(parse_output(b"1420\r\n__QG_H__\r\n0\r\n", true), Sample::Healthy(1420));
        assert_eq!(parse_output(b"1420\n__QG_H__\n-10000\n", true), Sample::Fault("系统服务暂未就绪"));
        assert_eq!(parse_output(b"\n__QG_H__\n0\n", true), Sample::Healthy(0));
        let mut t = Tracker::default();
        assert_eq!((t.step(Sample::Healthy(100)).0, t.step(Sample::Fault("系统响应超时")).0 .0, t.step(Sample::Healthy(100)).0 .2), (("online", "系统运行正常", 0), "busy", 0));
        let ((_, d1), (s2, d2)) = (t.step(Sample::Fault("系统响应超时")), t.step(Sample::Fault("系统响应超时")));
        let (_, d4) = { let _ = t.step(Sample::Fault("系统响应超时")); t.step(Sample::Fault("系统响应超时")) };
        assert_eq!((s2.0, s2.2, d1.as_secs(), d2.as_secs(), d4.as_secs()), ("unresponsive", 0, 4, 8, 15));
        assert_eq!((t.step(Sample::Healthy(100)).0, t.step(Sample::Healthy(100)).0 .0), (("recovering", "系统框架刚恢复响应", 1), "online"));
        assert_eq!((t.step(Sample::Healthy(200)).0, t.step(Sample::Healthy(200)).0 .0), (("recovering", "系统服务已重启恢复", 2), "online"));
    }

    #[test]
    fn 同serial并发合并_缓存与有界淘汰() {
        let (reg, calls) = (Registry::default(), AtomicUsize::new(0));
        std::thread::scope(|s| {
            let a = s.spawn(|| check_with(&reg, "s1", || { calls.fetch_add(1, Ordering::SeqCst); std::thread::sleep(Duration::from_millis(40)); Ok(Sample::Healthy(9)) }));
            let b = s.spawn(|| check_with(&reg, "s1", || { calls.fetch_add(1, Ordering::SeqCst); Ok(Sample::Healthy(9)) }));
            assert_eq!(a.join().unwrap().unwrap(), b.join().unwrap().unwrap());
        });
        let hit = check_with(&reg, "s1", || { calls.fetch_add(1, Ordering::SeqCst); Ok(Sample::Healthy(9)) }).unwrap();
        assert_eq!((calls.load(Ordering::SeqCst), hit["state"].as_str()), (1, Some("online")));
        for i in 0..(MAX_DEVICES + 6) { let _ = check_with(&reg, &format!("d-{i}"), || Ok(Sample::Healthy(1))).unwrap(); }
        assert!(reg.lock().unwrap().len() <= MAX_DEVICES);
    }
}
