//! 只比较实际调用及其结果。慢模型、长工具、从未读屏都不是重复的证据。
#[cfg(test)]
mod tests;

use super::ToolCall;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

const MAX_PERIOD: usize = 4;
const WARN: usize = 3;
const STOP: usize = 5;

#[derive(Default)]
pub(super) struct Guard {
    recent: Vec<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Signal {
    Continue,
    Warn,
    Ongoing,
    Finish,
}

impl Guard {
    pub(super) fn operation(call: &ToolCall) -> u64 {
        let mut hash = DefaultHasher::new();
        call.name.hash(&mut hash);
        // 调用 ID、点击说明和审批理由不会改变实际操作。插件自定义参数原样保留。
        if let Some(args) = call.args.as_object() {
            for (key, value) in args {
                match (call.name.as_str(), key.as_str()) {
                    ("tap", "why")
                    | ("device_shell" | "device_fs" | "emu_ctl" | "run", "reason") => continue,
                    _ => (key, value).hash(&mut hash),
                }
            }
        }
        hash.finish()
    }

    pub fn observe(&mut self, call: &ToolCall, output: &str, screen: Option<u64>) -> Signal {
        let mut hash = DefaultHasher::new();
        Self::operation(call).hash(&mut hash);
        screen.hash(&mut hash);
        // 在大结果被写入带随机文件名的 spill 路径前比较。只忽略明确的计时元数据。
        for (index, line) in output.lines().enumerate() {
            let mut text = line.trim_end();
            if index == 0 && call.name == "wait_for" {
                if let Some((prefix, elapsed)) = text.rsplit_once('（') {
                    if elapsed
                        .strip_suffix(" ms）")
                        .is_some_and(|s| s.parse::<u64>().is_ok())
                    {
                        text = prefix;
                    }
                }
                if let Some((head, tail)) = text.split_once(" 次轮询）：") {
                    if let Some((prefix, count)) = head.rsplit_once(['（', '，']) {
                        if count.parse::<u64>().is_ok() {
                            prefix.hash(&mut hash);
                            text = tail;
                        }
                    }
                }
            }
            if matches!(
                call.name.as_str(),
                "logs" | "crash" | "device_shell" | "run"
            ) {
                text = without_log_time(text);
            }
            text.hash(&mut hash);
        }
        if self.recent.len() == MAX_PERIOD * STOP {
            self.recent.remove(0);
        }
        self.recent.push(hash.finish());
        let n = self.recent.len();
        // 比较最近的连续片段，包括跨模型轮次的 A→B→A→B。只在首次达到提醒阈值时提示。
        for period in 1..=MAX_PERIOD {
            if n < period * WARN {
                break;
            }
            let matched = self
                .recent
                .iter()
                .rev()
                .zip(self.recent.iter().rev().skip(period))
                .take_while(|(a, b)| a == b)
                .count()
                + period;
            if matched >= period * STOP {
                return Signal::Finish;
            }
            if matched == period * WARN {
                return Signal::Warn;
            }
            if matched > period * WARN {
                return Signal::Ongoing;
            }
        }
        Signal::Continue
    }
}

// 仅去掉日志行开头的日期、时分秒和小数秒。保留正文、数值、退出码及独立的时间查询值。
fn without_log_time(line: &str) -> &str {
    fn field(s: &str, pattern: &[u8]) -> bool {
        s.len() == pattern.len()
            && s.bytes().zip(pattern).all(|(b, p)| {
                if *p == b'#' {
                    b.is_ascii_digit()
                } else {
                    b == *p
                }
            })
    }
    let Some((first, rest)) = line.split_once(' ') else {
        return line;
    };
    let (time, body) = if field(first, b"##-##") || field(first, b"####-##-##") {
        let Some(pair) = rest.split_once(' ') else {
            return line;
        };
        pair
    } else {
        (first, rest)
    };
    let clock = time
        .split_once('.')
        .filter(|(_, ms)| ms.bytes().all(|b| b.is_ascii_digit()))
        .map_or(time, |(clock, _)| clock);
    if field(clock, b"##:##:##") {
        body
    } else {
        line
    }
}
