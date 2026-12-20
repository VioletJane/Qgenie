//! 每个插件独立结算。步数和时长只收紧宿主和插件原有的限制。
use super::*;

pub(super) fn ceilings(id: &str) -> (usize, u64) {
    if crate::plugin::requires_public_scope(id) {
        (24, 150)
    } else {
        (MAX_PLUGIN_STEPS, MAX_PLUGIN_TIMEOUT_MS / 1000)
    }
}

impl PluginPolicy {
    pub(super) fn caps(&self, id: &str) -> (usize, u64) {
        let (steps, seconds) = ceilings(id);
        (
            self.step_limit.unwrap_or(steps).clamp(1, steps),
            self.time_limit_secs.unwrap_or(seconds).clamp(2, seconds),
        )
    }

    pub(super) fn update(
        &mut self,
        id: &str,
        runs: Option<u32>,
        tokens: Option<u64>,
        steps: Option<usize>,
        seconds: Option<u64>,
    ) -> Result<(), String> {
        let (max_steps, max_secs) = ceilings(id);
        if runs.is_some_and(|n| n > 200)
            || tokens.is_some_and(|n| !(1_000..=5_000_000).contains(&n))
            || steps.is_some_and(|n| !(1..=max_steps).contains(&n))
            || seconds.is_some_and(|n| !(2..=max_secs).contains(&n))
        {
            return Err("限额超出允许范围，请检查后重试".into());
        }
        if let Some(n) = runs {
            self.daily_run_limit = n;
        }
        if let Some(n) = tokens {
            self.daily_token_limit = n;
        }
        if steps.is_some() {
            self.step_limit = steps;
        }
        if seconds.is_some() {
            self.time_limit_secs = seconds;
        }
        Ok(())
    }
}

// 同一任务跨步骤和重试复用一笔预留。其他任务不能同时使用这部分额度。
pub(super) struct Hold<'a> {
    arbiter: &'a Arbiter,
    plugin: &'a str,
    key: u64,
}

impl<'a> Hold<'a> {
    pub fn new(arbiter: &'a Arbiter, plugin: &'a str) -> Self {
        Self {
            arbiter,
            plugin,
            key: arbiter.next_lease_id.fetch_add(1, Ordering::Relaxed),
        }
    }

    // Size the request before sending it. reserve() still checks atomically at dispatch.
    pub fn output_room(&self, spent: u64, input: usize) -> u32 {
        let st = self.arbiter.state.lock().unwrap();
        let (policy, usage) = self.arbiter.usage_today_locked(&st, self.plugin);
        let available = policy
            .daily_token_limit
            .saturating_sub(usage.tokens)
            .saturating_sub(spent)
            .saturating_sub(input as u64);
        // Below a useful exploration allowance let reserve report the shortfall.
        available.clamp(4096, u32::MAX as u64) as u32
    }

    pub fn reserve(&self, spent: u64, required: u64) -> Result<(), String> {
        let mut st = self.arbiter.state.lock().unwrap();
        let (pol, usage) = self.arbiter.usage_today_locked(&st, self.plugin);
        if pol.paused {
            return Err("插件已暂停".into());
        }
        let available = pol
            .daily_token_limit
            .saturating_sub(usage.tokens.saturating_add(spent));
        if required > available {
            return Err(format!(
                "{DAILY_SHORTFALL}，剩余 {available} Token，本轮需预留 {required}。"
            ));
        }
        let other = st
            .holds
            .iter()
            .filter(|(key, (id, _))| **key != self.key && id == self.plugin)
            .fold(0u64, |sum, (_, (_, n))| sum.saturating_add(*n));
        if required > available.saturating_sub(other) {
            return Err("同一插件的其他任务正在占用额度，请稍后重试".into());
        }
        st.holds.insert(
            self.key,
            (self.plugin.to_string(), spent.saturating_add(required)),
        );
        Ok(())
    }

    pub fn release(&self, state: &mut ArbiterState) {
        state.holds.remove(&self.key);
    }

    pub fn spent(&self, tokens: u64) {
        if let Some((_, n)) = self.arbiter.state.lock().unwrap().holds.get_mut(&self.key) {
            *n = tokens;
        }
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        if let Ok(mut st) = self.arbiter.state.lock() {
            self.release(&mut st);
        }
    }
}
