//! A request keeps its original grant. Re-enabling issues a different grant.
use std::{collections::HashMap, sync::{Arc, LazyLock, Mutex, RwLock, RwLockReadGuard}};

#[derive(Clone, Default)]
pub(crate) struct Grant(Arc<RwLock<bool>>);
static LIVE: LazyLock<Mutex<HashMap<String, Grant>>> = LazyLock::new(Default::default);
impl Grant {
    pub fn get(id: &str) -> Self {
        LIVE.lock().unwrap().entry(id.into()).or_default().clone()
    }
    pub fn valid(&self) -> bool { !*self.0.read().unwrap() }
    pub fn enter(&self) -> Result<RwLockReadGuard<'_, bool>, String> {
        let guard = self.0.read().unwrap();
        if *guard { return Err("扩展已停用，本次授权已失效".into()); }
        Ok(guard)
    }
}
pub(crate) fn revoke(id: &str) {
    if let Some(old) = LIVE.lock().unwrap().remove(id) {
        *old.0.write().unwrap() = true;
    }
}
#[test]
fn revoked_grants_never_revive() {
    let old = Grant::get("test.revoke");
    revoke("test.revoke");
    assert!(old.enter().is_err());
    assert!(Grant::get("test.revoke").valid());
}
