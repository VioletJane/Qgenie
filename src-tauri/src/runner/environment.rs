//! Only explicitly temporary, reversible changes are eligible for compare-before-restore.
use super::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub fn command(a: &Value) -> Result<String, String> {
    let op = a["action"].as_str().unwrap_or("");
    let n = a["value"].as_i64();
    if let Some(cmd) = a["cmd"].as_str() {
        if ["action", "value", "longitude", "latitude"]
            .iter()
            .any(|k| a.get(k).is_some())
        {
            return Err("cmd 与结构化参数二选一".into());
        }
        return Ok(cmd.trim().to_owned());
    }
    match op {
        "battery" if n.is_some_and(|v| (0..=100).contains(&v)) => {
            Ok(format!("power capacity {}", n.unwrap()))
        }
        "charging" if matches!(n, Some(0 | 1)) => Ok(format!(
            "power ac {}",
            if n == Some(1) { "on" } else { "off" }
        )),
        "location" => {
            let lon = a["longitude"]
                .as_f64()
                .filter(|v| v.abs() <= 180.)
                .ok_or("longitude 需要 -180 到 180")?;
            let lat = a["latitude"]
                .as_f64()
                .filter(|v| v.abs() <= 90.)
                .ok_or("latitude 需要 -90 到 90")?;
            Ok(format!("geo fix {lon} {lat}"))
        }
        "network_delay" if n.is_some_and(|v| (0..=60000).contains(&v)) => {
            Ok(format!("network delay {}", n.unwrap()))
        }
        "status" => Ok("power display".into()),
        _ => Err("需要 cmd，或提供 action 和有效的数值参数".into()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Battery,
    Power,
    Rotation,
    AutoRotate,
}
impl Field {
    fn parse(cmd: &str, emu: bool) -> Option<(Self, String)> {
        let args = cmd.split_whitespace().collect::<Vec<_>>();
        let (field, v) = match (emu, args.as_slice()) {
            (true, ["power", "capacity", v]) => (Self::Battery, *v),
            (true, ["power", "ac", v]) => (Self::Power, *v),
            (false, ["settings", "put", "system", "user_rotation", v]) => (Self::Rotation, *v),
            (false, ["settings", "put", "system", "accelerometer_rotation", v]) => {
                (Self::AutoRotate, *v)
            }
            _ => return None,
        };
        field.valid(v).then(|| (field, v.into()))
    }
    fn valid(self, v: &str) -> bool {
        match self {
            Self::Battery => v.parse::<u8>().is_ok_and(|x| x <= 100),
            Self::Power => matches!(v, "on" | "off"),
            Self::Rotation => matches!(v, "0" | "1" | "2" | "3"),
            Self::AutoRotate => matches!(v, "0" | "1"),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Battery => "模拟电量",
            Self::Power => "模拟充电",
            Self::Rotation => "屏幕方向",
            Self::AutoRotate => "自动旋转",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Battery => "capacity",
            Self::Power => "ac",
            Self::Rotation => "user_rotation",
            Self::AutoRotate => "accelerometer_rotation",
        }
    }
    fn read(self, dev: &dyn Device) -> Option<String> {
        let value = match self {
            Self::Power | Self::Battery => {
                let body = dev.emu_ctl("power display").ok()?;
                let key = if self == Self::Power {
                    "AC"
                } else {
                    "capacity"
                };
                let raw = body
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))?
                    .1
                    .trim();
                match raw {
                    "online" => "on",
                    "offline" => "off",
                    v => v,
                }
                .to_owned()
            }
            _ => {
                let (code, s) = dev
                    .device_shell(&format!("settings get system {}", self.key()), false)
                    .ok()?;
                if code != 0 {
                    return None;
                }
                s.lines().last()?.trim().to_string()
            }
        };
        self.valid(&value).then_some(value)
    }
    fn restore(self, dev: &dyn Device, old: &str) -> bool {
        if !self.valid(old) {
            return false;
        }
        let sent = match self {
            Self::Power | Self::Battery => {
                dev.emu_ctl(&format!("power {} {old}", self.key())).is_ok()
            }
            _ => dev
                .device_shell(&format!("settings put system {} {old}", self.key()), false)
                .is_ok_and(|r| r.0 == 0),
        };
        sent && self.read(dev).as_deref() == Some(old)
    }
}
pub fn valid_temporary(cmd: &str, emu: bool) -> bool {
    Field::parse(cmd, emu).is_some()
}
#[derive(Default)]
pub struct Changes {
    pending: BTreeMap<Field, (String, String)>,
    review: BTreeSet<&'static str>,
}
impl Changes {
    pub fn run<T>(
        &mut self,
        dev: &dyn Device,
        cmd: &str,
        emu: bool,
        temp: bool,
        cancel: &AtomicBool,
        send: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let field = Field::parse(cmd, emu);
        let mut original = None;
        if temp {
            let f = field.as_ref().ok_or("此操作不支持安全自动恢复，未执行")?.0;
            let current = f.read(dev).ok_or("无法确认临时设置原值，未执行")?;
            if let Some((_, expected)) = self.pending.get(&f) {
                if expected != &current {
                    return Err("设置已被其他操作改动，已取消覆盖".into());
                }
            }
            original = Some(current);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let result = send();
        if let Some((f, new)) = field {
            if let Some(old) = original {
                let pair = self.pending.entry(f).or_insert((old, new.clone()));
                pair.1 = new;
                if pair.0 == pair.1 {
                    self.pending.remove(&f);
                }
            } else if result.is_ok() {
                self.pending.remove(&f);
            }
        } else if result.is_ok() {
            let words = cmd.split_whitespace().collect::<Vec<_>>();
            let name = match words.as_slice() {
                ["geo", "fix", ..] => Some("模拟位置"),
                ["network", "speed" | "delay", ..]
                | ["svc", "wifi" | "data", ..]
                | ["cmd", "connectivity", "airplane-mode", ..] => Some("网络设置"),
                ["date", "-s", ..]
                | ["settings", "put", "global", "auto_time" | "auto_time_zone", ..]
                | ["cmd", "alarm", "set-time" | "set-timezone", ..] => Some("系统时间"),
                ["dumpsys", "battery", "set" | "unplug", ..] => Some("电池模拟"),
                _ => None,
            };
            if let Some(s) = name {
                self.review.insert(s);
            }
        }
        result
    }
    pub fn note(&self) -> String {
        let mut s = String::new();
        if !self.pending.is_empty() {
            s.push_str(&format!(
                "临时设置待复核恢复：{}。",
                self.pending
                    .keys()
                    .map(|k| k.name())
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        if !self.review.is_empty() {
            s.push_str(&format!(
                "已请求修改{}，请核对是否需要手动还原。",
                self.review.iter().copied().collect::<Vec<_>>().join("、")
            ));
        }
        s
    }
    pub fn finish(mut self, rt: &Runtime, dev: &dyn Device, cancel: &AtomicBool) -> String {
        let bound = || {
            if cancel.load(Ordering::Acquire) {
                return false;
            }
            if let Some(app) = rt.ui.lock().unwrap().clone() {
                use crate::bridge::Manager;
                let (key, serial) = {
                    let s = rt.session.lock().unwrap();
                    (s.key.clone(), s.device_serial.clone())
                };
                return crate::checked_device(&app.state::<crate::AppState>(), &key, &serial)
                    .is_ok();
            }
            cfg!(test)
        };
        let mut results = vec![];
        for (f, (old, expected)) in std::mem::take(&mut self.pending) {
            let now = if bound() { f.read(dev) } else { None };
            let ok = now.as_ref() == Some(&old)
                || (now.as_ref() == Some(&expected) && bound() && f.restore(dev, &old));
            let text = format!(
                "{}{}",
                f.name(),
                if ok {
                    "已恢复"
                } else {
                    "未自动恢复，请核对"
                }
            );
            let index = rt.session.lock().unwrap().steps.len();
            let mut step = Step::new(index, StepKind::Act, &text);
            step.status = if ok {
                StepState::Done
            } else {
                StepState::Unconfirmed
            };
            rt.push_step(step);
            results.push(text);
        }
        if !self.review.is_empty() {
            results.push(self.note());
        }
        results.join(" · ")
    }
}
#[test]
fn safe_inputs() {
    use serde_json::json;
    assert_eq!(
        command(&json!({"action":"battery","value":40})).unwrap(),
        "power capacity 40"
    );
    assert!(command(&json!({"action":"location","longitude":190,"latitude":4})).is_err());
    assert!(valid_temporary(
        "settings put system user_rotation 2",
        false
    ));
    assert!(!valid_temporary("power capacity 50; foo", true));
    assert!(!valid_temporary("geo fix 1 2", true));
}
