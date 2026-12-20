//! 等待只采集条件所需的信息。每次只保留当前轮的有效快照。
use super::*;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Blockers {
    baseline: Option<(String, std::collections::HashSet<String>, usize)>,
    downloading: bool,
    idle: u32,
}

impl Blockers {
    fn inspect(&mut self, kind: &str, activity: &str, sc: &Screen) -> Option<String> {
        let buttons = count_install_buttons(&sc.nodes);
        let (start, texts, initial) = self.baseline.get_or_insert_with(|| {
            (
                activity.to_owned(),
                collect_screen_texts(&sc.nodes).into_iter().collect(),
                buttons,
            )
        });
        if has_downloading_signal(&sc.nodes) {
            self.downloading = true;
            self.idle = 0;
        } else if self.downloading && buttons > *initial {
            self.idle += 1;
        } else {
            self.idle = 0;
        }
        detect_wait_blocker(
            kind,
            activity,
            start,
            &sc.nodes,
            texts,
            *initial,
            self.downloading,
            self.idle,
        )
    }
}

#[derive(Default)]
struct Stability {
    prev: Option<u64>,
    texts: std::collections::HashSet<String>,
    stable: u32,
}

impl Stability {
    fn observe(&mut self, nodes: &[serde_json::Value]) -> (bool, String) {
        if let Some(reason) = detect_loading_signal(nodes) {
            *self = Self::default();
            return (false, reason);
        }
        // 大型 WebView 外的地址栏、工具栏不能证明正文已经出现。
        let bottom = nodes
            .iter()
            .filter_map(click::raw_bounds)
            .map(|b| b.3)
            .max()
            .unwrap_or(0);
        let web = nodes
            .iter()
            .filter(|n| n["c"] == "WebView")
            .filter_map(click::raw_bounds)
            .filter(|(_, top, _, end)| end - top >= bottom / 2)
            .max_by_key(|(x, y, r, b)| (r - x) * (b - y));
        let mut texts = std::collections::HashSet::new();
        for n in nodes {
            if let Some((x, y, r, b)) = web {
                if n["c"] == "WebView"
                    || !click::raw_bounds(n)
                        .is_some_and(|(l, t, u, v)| l >= x && t >= y && u <= r && v <= b)
                {
                    continue;
                }
            }
            for key in ["t", "d"] {
                if let Some(s) = n[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    texts.insert(s.to_owned());
                }
            }
        }
        // 大部分内容保留时容忍轮播、计时器等局部更新，整页换内容则重新采样。
        let cf = content_fingerprint(nodes);
        let count = texts.len().max(self.texts.len());
        let similar = count >= 6 && texts.intersection(&self.texts).count() * 4 >= count * 3;
        self.stable = if self.prev == Some(cf) || similar {
            self.stable + 1
        } else {
            1
        };
        self.prev = Some(cf);
        self.texts = texts;
        let sparse = web.is_some() && self.texts.len() < 3;
        let required = if sparse { 3 } else { 2 };
        if sparse && self.texts.is_empty() {
            (false, "网页主体尚无可读内容".into())
        } else if self.stable >= required {
            (
                true,
                if sparse {
                    "界面稳定，网页正文较少，需检查目标内容"
                } else {
                    "页面已加载"
                }
                .into(),
            )
        } else {
            (false, "等待页面稳定".into())
        }
    }
}

#[cfg(test)]
#[test]
fn 动态局部变化不阻塞等待且工具栏不算网页正文() {
    use serde_json::json;
    let mut s = Stability::default();
    let mut page = vec![
        json!({"c":"WebView","b":[0,100,720,1100]}),
        json!({"c":"View","t":"logo","b":[0,100,300,140]}),
    ];
    page.extend((0..10).map(|i| json!({"t":format!("按钮{i}"),"b":[0,0,70,50]})));
    assert!(!s.observe(&page).0);
    assert!(!s.observe(&page).0);
    page.extend((0..10).map(|i| json!({"t":format!("内容{i}"),"b":[0,160,700,210]})));
    assert!(!s.observe(&page).0);
    page.last_mut().unwrap()["t"] = json!("轮播变化");
    assert!(s.observe(&page).0);
    for i in 0..3 {
        let different: Vec<_> = (0..10).map(|j| json!({"t":format!("{i}-{j}")})).collect();
        assert!(!s.observe(&different).0);
    }
    assert!(!s.observe(&[json!({"t":"正在加载"})]).0);
    // 嵌入的小网页不能妨碍原生界面就绪。
    let mixed = [
        json!({"c":"WebView","b":[0,0,720,90]}),
        json!({"t":"正文","b":[0,90,720,1000]}),
    ];
    assert!(!s.observe(&mixed).0);
    assert!(s.observe(&mixed).0);
}

pub(crate) struct Outcome {
    pub status: StepState,
    pub message: String,
    pub screen: Option<Screen>,
    pub activity: String,
}

pub(crate) fn poll(
    dev: &dyn Device,
    kind: &str,
    arg: &str,
    prior: Option<&(u64, String, usize)>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Outcome {
    let start = Instant::now();
    let deadline = start + timeout;
    let mut result = Outcome {
        status: StepState::Failed,
        message: String::new(),
        screen: None,
        activity: String::new(),
    };
    let mut polls = 0;
    let mut previous = String::new();
    let mut baseline = prior.filter(|(_, _, n)| *n > 0).cloned();
    let mut stability = Stability::default();
    let mut blockers = Blockers::default();
    let mut errors = 0;
    let mut fallback_at = None;
    let mut last = String::new();
    let ui = matches!(kind, "resource_id" | "description" | "text" | "text_gone" | "change" | "loaded");
    loop {
        if cancel.load(Ordering::Relaxed) {
            result.status = StepState::Rejected;
            result.screen = None;
            result.message = "等待被取消".into();
            return result;
        }
        if Instant::now() >= deadline {
            result.message = format!("超时（{} 秒，{polls} 次轮询）：{last}", timeout.as_secs());
            return result;
        }
        let budget = Budget {
            end: deadline,
            cancel,
        }
        .cap(5000);
        polls += 1;
        result.screen = None;
        result.activity.clear();
        if !ui {
            let probe = dev.probe(kind, arg, budget);
            if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
                last = "状态查询未及时返回".into();
                continue;
            }
            last = match probe {
                Ok(v) => v,
                Err(e) => {
                    result.message = format!("查询失败：{e}");
                    return result;
                }
            };
            if kind == "activity" {
                result.activity = last.clone();
            }
            if cond_satisfied(kind, arg, &last, &previous) {
                result.status = StepState::Done;
                result.message = format!("成立（{polls} 次轮询）：{last}");
                return result;
            }
            previous.clone_from(&last);
        }
        if kind != "activity" {
            let screen = poll_wait_screen(dev, budget, &mut errors, &mut fallback_at);
            if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
                last = "读屏未及时返回".into();
                continue;
            }
            match screen {
                Err(e) => {
                    stability = Stability::default();
                    if ui {
                        last = format!("未获得有效屏幕：{e}");
                    }
                }
                Ok(sc) => {
                    let nodes = &sc.nodes;
                    let mut reached = false;
                    let mut blocked = None;
                    match kind {
                        "resource_id" | "description" => {
                            reached=nodes.iter().any(|n|if kind=="resource_id"{targets::resource(n,arg)}
                                else {n.get("pwd").is_none() && n["d"].as_str().is_some_and(|s|s.trim()==arg)});
                            last=if reached{"已出现目标控件"}else{"目标控件尚未出现"}.into();
                        }
                        "text" | "text_gone" => {
                            let hit = screen_has_any_keyword(nodes, arg);
                            reached = hit.is_some() == (kind == "text");
                            last = match hit {
                                Some(text) => {
                                    format!("命中「{}」", text.chars().take(80).collect::<String>())
                                }
                                None => format!("未显示「{arg}」"),
                            };
                        }
                        "change" => {
                            let cf = content_fingerprint(nodes);
                            result.activity = dev.activity_within(budget).unwrap_or_default();
                            let (base_cf, base_act, base_n) = baseline
                                .get_or_insert_with(|| (cf, result.activity.clone(), nodes.len()));
                            let switched = !base_act.is_empty()
                                && !result.activity.is_empty()
                                && *base_act != result.activity;
                            let sparse = *base_n <= 2
                                && nodes.len() <= 2
                                && start.elapsed() < Duration::from_secs(2);
                            reached = (switched || cf != *base_cf) && !sparse;
                            last = if !reached {
                                "尚未观察到稳定变化".into()
                            } else if switched {
                                format!("前台切换到 {}", result.activity)
                            } else {
                                "屏幕内容已变化".into()
                            };
                        }
                        "loaded" => {
                            let mut target = arg.is_empty()
                                || arg.eq_ignore_ascii_case("any")
                                || screen_matches_target(nodes, arg);
                            if !target {
                                result.activity = dev.activity_within(budget).unwrap_or_default();
                                target = cond_satisfied("activity", arg, &result.activity, "");
                            }
                            if target {
                                (reached, last) = stability.observe(nodes);
                            } else {
                                stability = Stability::default();
                                last = format!("尚未进入「{arg}」");
                            }
                        }
                        _ => {
                            result.activity = dev.activity_within(budget).unwrap_or_default();
                            blocked = blockers.inspect(kind, &result.activity, &sc);
                        }
                    }
                    if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
                        last = "页面检查未及时返回".into();
                        result.activity.clear();
                        continue;
                    }
                    result.screen = Some(sc);
                    if let Some(reason) = blocked {
                        result.message = format!("提前结束，条件未成立：{reason}");
                        return result;
                    }
                    if reached {
                        result.status = StepState::Done;
                        result.message = format!("成立（{polls} 次轮询）：{last}");
                        return result;
                    }
                }
            }
        }
        let next = (Instant::now() + Duration::from_millis(800)).min(deadline);
        while !cancel.load(Ordering::Relaxed) {
            let left = next.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
}
