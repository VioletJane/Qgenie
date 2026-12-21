//! Per-(plugin, serial, method) in-flight dedup and exponential failure backoff.
use std::{collections::HashMap, sync::{LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};

const IDLE_TTL: Duration = Duration::from_secs(120);
const IN_FLIGHT_TTL: Duration = Duration::from_secs(300);
const MAX_ENTRIES: usize = 256;

type Key = (String, String, String);

struct Entry {
    in_flight: Option<u64>,
    failures: u32,
    until: Option<Instant>,
    expires: Instant,
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    entries: HashMap<Key, Entry>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn run<T>(plugin: &str, serial: &str, method: &str, op: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    run_with(&STATE, Instant::now, plugin, serial, method, op)
}

pub(crate) fn clear(serial: &str) {
    clear_in(&STATE, serial);
}

fn clear_in(state: &Mutex<State>, serial: &str) {
    lock(state).entries.retain(|(_, s, _), _| s != serial);
}

struct Guard<'a> {
    state: &'a Mutex<State>,
    key: Key,
    ticket: u64,
    armed: bool,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if !self.armed { return; }
        let mut s = lock(self.state);
        if let Some(e) = s.entries.get_mut(&self.key).filter(|e| e.in_flight == Some(self.ticket)) {
            if e.failures == 0 { s.entries.remove(&self.key); } else { e.in_flight = None; }
        }
    }
}

fn run_with<T>(
    state: &Mutex<State>,
    clock: impl Fn() -> Instant,
    plugin: &str,
    serial: &str,
    method: &str,
    op: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let key = (plugin.to_owned(), serial.to_owned(), method.to_owned());
    let ticket = {
        let now = clock();
        let mut s = lock(state);
        s.entries.retain(|_, e| now < e.expires);
        if let Some(e) = s.entries.get(&key) {
            if e.in_flight.is_some() {
                return Err("相同读取正在执行，请稍后重试".into());
            }
            if let Some(until) = e.until.filter(|&u| now < u) {
                let rem = until.saturating_duration_since(now);
                let secs = rem.as_secs().saturating_add(u64::from(rem.subsec_nanos() > 0)).max(1);
                return Err(format!("设备读取退避中，请 {secs} 秒后重试"));
            }
        }
        if !s.entries.contains_key(&key) && s.entries.len() >= MAX_ENTRIES {
            let victim = s.entries.iter()
                .filter(|(_, e)| e.in_flight.is_none())
                .min_by_key(|(_, e)| e.expires)
                .map(|(k, _)| k.clone())
                .ok_or_else(|| String::from("并发读取过多，请稍后重试"))?;
            s.entries.remove(&victim);
        }
        s.next_ticket = s.next_ticket.wrapping_add(1).max(1);
        let ticket = s.next_ticket;
        let e = s.entries.entry(key.clone()).or_insert(Entry {
            in_flight: None, failures: 0, until: None, expires: now + IN_FLIGHT_TTL,
        });
        e.in_flight = Some(ticket);
        e.expires = now + IN_FLIGHT_TTL;
        ticket
    };

    let mut guard = Guard { state, key, ticket, armed: true };
    let res = op();
    guard.armed = false;

    let now = clock();
    let mut s = lock(state);
    if let Some(e) = s.entries.get_mut(&guard.key).filter(|e| e.in_flight == Some(ticket)) {
        if res.is_ok() {
            s.entries.remove(&guard.key);
        } else {
            e.in_flight = None;
            e.failures = e.failures.saturating_add(1);
            let secs = if e.failures < 2 { 0 } else { 5u64 << (e.failures - 2).min(3) };
            let delay = Duration::from_secs(secs);
            e.until = (secs > 0).then_some(now + delay);
            e.expires = now + delay + IDLE_TTL;
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn backoff_curve_reset_and_bounded_expiry() {
        assert_eq!(run("p", "s0", "m", || Ok(1)), Ok(1));
        clear("s0");
        let state = Mutex::new(State::default());
        let now = Cell::new(Instant::now());
        let clk = || now.get();
        let adv = |ms: u64| now.set(now.get() + Duration::from_millis(ms));

        assert_eq!(run_with(&state, clk, "p", "s", "m", || Err::<(), _>("e1".into())), Err("e1".into()));
        assert_eq!(run_with(&state, clk, "p", "s", "m", || { adv(3_000); Err::<(), _>("e2".into()) }), Err("e2".into()));
        for step_s in [5u64, 10, 20, 40, 40] {
            adv(step_s * 1000 - 1);
            let mut ran = false;
            assert!(run_with(&state, clk, "p", "s", "m", || { ran = true; Ok(()) }).is_err() && !ran);
            adv(1);
            assert_eq!(run_with(&state, clk, "p", "s", "m", || Err::<(), _>("fail".into())), Err("fail".into()));
        }
        adv(40_000);
        assert_eq!(run_with(&state, clk, "p", "s", "m", || Ok("ok")), Ok("ok"));
        assert_eq!(run_with(&state, clk, "p", "s", "m", || Err::<(), _>("e1".into())), Err("e1".into()));
        assert_eq!(run_with(&state, clk, "p", "s", "m", || Ok("immediate")), Ok("immediate"));

        for i in 0..(MAX_ENTRIES + 40) {
            let _ = run_with(&state, clk, "p", "s", &format!("m{i}"), || Err::<(), _>("x".into()));
        }
        assert_eq!(lock(&state).entries.len(), MAX_ENTRIES);
        adv((IDLE_TTL + Duration::from_secs(1)).as_millis() as u64);
        assert_eq!(run_with(&state, clk, "p", "s", "fresh", || Ok(7)), Ok(7));
        assert_eq!(lock(&state).entries.len(), 0);
    }

    #[test]
    fn isolation_unlocked_inflight_and_stale_after_clear() {
        let state = Mutex::new(State::default());
        let t0 = Instant::now();
        let clk = || t0;
        let res = run_with(&state, clk, "p1", "s1", "m1", || {
            assert!(state.try_lock().is_ok());
            let mut dup = false;
            assert!(run_with(&state, clk, "p1", "s1", "m1", || { dup = true; Ok(()) }).is_err() && !dup);
            assert_eq!(run_with(&state, clk, "p2", "s1", "m1", || Ok(1)), Ok(1));
            assert_eq!(run_with(&state, clk, "p1", "s2", "m1", || Ok(2)), Ok(2));
            assert_eq!(run_with(&state, clk, "p1", "s1", "m2", || Ok(3)), Ok(3));
            Ok(4)
        });
        assert_eq!(res, Ok(4));

        for _ in 0..2 { let _ = run_with(&state, clk, "p1", "s2", "m1", || Err::<(), _>("s2".into())); }
        let stale = run_with(&state, clk, "p1", "s1", "m1", || {
            clear_in(&state, "s1");
            assert_eq!(run_with(&state, clk, "p1", "s1", "m1", || Err::<(), _>("new1".into())), Err("new1".into()));
            Err::<(), _>("old_late".into())
        });
        assert_eq!(stale, Err("old_late".into()));
        assert!(run_with(&state, clk, "p1", "s2", "m1", || Ok(())).is_err());
        assert_eq!(run_with(&state, clk, "p1", "s1", "m1", || Ok("ok")), Ok("ok"));

        let _ = run_with(&state, clk, "p1", "s1", "m1", || {
            clear_in(&state, "s1");
            for _ in 0..2 { let _ = run_with(&state, clk, "p1", "s1", "m1", || Err::<(), _>("n".into())); }
            Ok("stale_ok")
        });
        assert!(run_with(&state, clk, "p1", "s1", "m1", || Ok(())).is_err());
        clear_in(&state, "s1");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_with(&state, clk, "p1", "s1", "m1", || -> Result<(), String> { panic!("boom") });
        }));
        assert_eq!(run_with(&state, clk, "p1", "s1", "m1", || Ok("recovered")), Ok("recovered"));
    }
}
