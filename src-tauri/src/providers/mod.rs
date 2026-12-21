//! Trusted implementations are linked here. Manifests cannot register executable host code.
mod workshop;
mod access;
pub(crate) use access::{Grant, revoke};
use crate::runner::{extensions::Workspace, Device, RunOpts, Runtime, ToolCall, Turn};
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc};

#[derive(Clone, Copy)]
pub(crate) struct Definition {
    pub id: &'static str,
    pub mount: Option<&'static str>,
    pub server: bool,
    pub shortcut: &'static str,
    pub manifest: &'static str,
    pub guide: &'static str,
    pub enabled: fn() -> bool,
    pub tools: fn() -> Value,
    pub execution: fn(&str) -> crate::plugin::Execution,
    pub start: fn(
        &Runtime,
        &dyn Device,
        &RunOpts,
        &str,
        &Arc<AtomicBool>,
    ) -> Result<Box<dyn NativeTask>, String>,
    pub restore: fn(&Turn) -> Option<Workspace>,
}

pub(crate) static ALL: &[Definition] = &[workshop::PROVIDER];

#[cfg(test)]
pub(crate) fn fixtures() -> Vec<&'static Definition> {
    static FIXTURES: &[Definition] = &[Definition {
        enabled: || true,
        ..workshop::PROVIDER
    }];
    FIXTURES.iter().collect()
}

pub(crate) fn server_builds() -> bool {
    cfg!(all(target_os="linux", target_arch="x86_64", feature="server", not(feature="desktop")))
        && std::env::var("QGENIE_APK_BUILD").as_deref() == Ok("1")
}

pub(crate) fn enabled(desktop: bool) -> Vec<&'static Definition> {
    ALL.iter().filter(|p| (desktop || (p.server && server_builds())) && (p.enabled)()).collect()
}
pub(crate) fn shortcut(goal: &str) -> Option<&'static Definition> {
    let word = goal.split_whitespace().next()?;
    ALL.iter().find(|p| word.eq_ignore_ascii_case(p.shortcut))
}
// Legacy providers may have published editable projects beside ordinary files.
pub(crate) fn private_path(path: &std::path::Path) -> bool {
    let Some(first) = path.components().find(|c| !matches!(c,std::path::Component::CurDir)) else { return false };
    let name = first.as_os_str().to_string_lossy().to_ascii_lowercase();
    name.trim_start().starts_with('@') || workshop::private_entry(&name)
}
pub(crate) fn reserved(name: &str) -> bool {
    if matches!(name,"copy_file"|"remove_file") { return true; }
    static NAMES: std::sync::LazyLock<std::collections::HashSet<String>> =
        std::sync::LazyLock::new(|| {
            ALL.iter()
                .flat_map(|p| {
                    (p.tools)()
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|v| v["function"]["name"].as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .collect()
        });
    NAMES.contains(name)
}

pub(crate) struct PartialText<'a> {
    pub tool: &'a str,
    pub fields: &'a Value,
    pub text: &'a str,
}
pub(crate) trait NativeTask {
    fn grant(&mut self, _: Grant) {}
    fn context_data(&self) -> String;
    fn invoke(
        &mut self,
        rt: &Runtime,
        settings: &RunOpts,
        call: &ToolCall,
        plan: &Value,
        round: usize,
        cancel: &Arc<AtomicBool>,
    ) -> String;
    // Providers can only narrow the actions allowed by the host.
    fn deny(&self, _call: &ToolCall) -> Option<&'static str> {
        None
    }
    fn observe(&mut self, _call: &ToolCall) {}
    fn snapshot(&self, _settings: &RunOpts) -> Option<Value> {
        None
    }
    fn close(&mut self, _rt: &Runtime, _dev: bool, _pending: Option<PartialText<'_>>) -> String {
        String::new()
    }
}

// Desktop adapters for old command arguments and archived data.
pub(crate) use workshop::{legacy_stats, legacy_status, legacy_workspace, validate_request};
