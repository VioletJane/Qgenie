use super::*;
use std::time::{Duration, Instant};

pub(super) fn usable(sc: Screen) -> Result<Screen, String> {
    if sc.stale {
        Err("快照已过期".into())
    } else if sc.nodes.is_empty() {
        Err("空控件树".into())
    } else {
        Ok(sc)
    }
}

// 动作复核和翻页需要新快照。备用树无节点引用，只能用于核对位置和读取文字。
pub(super) fn fresh(dev: &dyn Device, budget: Budget) -> Result<Screen, String> {
    dev.screen(true, budget).and_then(usable).or_else(|e| {
        budget.remaining()?;
        dev.screen_fallback(budget)
            .and_then(usable)
            .map_err(|why| format!("无法取得有效的新控件树（{e}，备用读屏失败：{why}）"))
    })
}

// 只重试短暂故障。若一次读取就已很慢，留出时间给独立备用通道。
pub(super) fn read_screen(
    dev: &dyn Device,
    fresh: bool,
    budget: Budget,
    trace: &mut Vec<String>,
) -> Result<Screen, String> {
    let mut best: Option<Screen> = None;
    let mut error = String::new();
    let mut retry = true;
    for attempt in 0..=2 {
        if attempt == 1 && !retry {
            continue;
        }
        if let Err(e) = budget.remaining() {
            return best.ok_or(e);
        }
        let t = Instant::now();
        let (via, result) = match attempt {
            0 => ("主通道", dev.screen(fresh, budget)),
            1 => ("重试", dev.screen(true, budget)),
            _ => ("备用", dev.screen_fallback(budget)),
        };
        let ms = t.elapsed().as_millis();
        match result.and_then(usable) {
            Ok(sc) => {
                let n = sc.nodes.len();
                let cache = sc
                    .cache_age_ms
                    .map(|age| format!(" / 缓存 {age}ms"))
                    .unwrap_or_default();
                trace.push(format!("{via} {ms}ms / {n} 节点{cache}"));
                if n >= 3 {
                    return Ok(sc);
                }
                if best.as_ref().map_or(true, |old| n > old.nodes.len()) {
                    best = Some(sc);
                }
            }
            Err(e) => {
                trace.push(format!("{via} {ms}ms / {e}"));
                error = e;
            }
        }
        if attempt == 0 {
            retry = ms < 600;
            if retry {
                std::thread::sleep(
                    Duration::from_millis(120).min(budget.remaining().unwrap_or_default()),
                );
            }
        }
    }
    best.ok_or(error)
}

pub(super) struct Capture {
    pub tree: Result<Screen, String>,
    pub image: Option<Result<(Vec<u8>, Instant), String>>,
    pub trace: Vec<String>,
}

// 仅显式要图时并发截图。树失败后补图仍在原预算内，健康的纯文字读屏不截图。
pub(super) fn capture(
    dev: &(dyn Device + Sync),
    fresh: bool,
    want_image: bool,
    vision: bool,
    budget: Budget,
    activity: &mut String,
) -> Capture {
    let tree_budget = if vision { budget.cap(3700) } else { budget };
    let screenshot = || {
        let t = Instant::now();
        let png = budget.remaining().and_then(|_| dev.screenshot(budget));
        (png.map(|bytes| (bytes, t)), t.elapsed().as_millis())
    };
    std::thread::scope(|scope| {
        let image =
            (vision && want_image && budget.remaining().is_ok()).then(|| scope.spawn(screenshot));
        let query = (activity.is_empty() && budget.remaining().is_ok()).then(|| {
            scope.spawn(|| {
                let t = Instant::now();
                let act = dev
                    .activity_within(tree_budget.cap(500))
                    .unwrap_or_default();
                (act, t.elapsed().as_millis())
            })
        });
        let mut trace = vec![];
        let tree = read_screen(dev, fresh, tree_budget, &mut trace);
        if let Some(task) = query {
            let (act, ms) = task.join().unwrap();
            *activity = act;
            trace.push(format!("前台 {ms}ms"));
        }
        let image = match image {
            Some(task) => Some(task.join().unwrap()),
            None if vision && tree.is_err() && budget.remaining().is_ok() => Some(screenshot()),
            None => None,
        }
        .map(|(result, ms)| {
            trace.push(format!("截图 {ms}ms"));
            result
        });
        Capture { tree, image, trace }
    })
}

// 主 Agent 描述的是内容方向，Device::scroll 描述的是手指方向。
pub(super) fn scroll_content(dev: &dyn Device, dir: &str) -> Result<(), String> {
    match dir {
        "down" => dev.scroll(2),
        "up" => dev.scroll(-2),
        _ => Err("滚动方向应为 up 或 down".into()),
    }
}

#[cfg(test)]
pub(super) fn collect(
    dev: &dyn Device,
    dir: &str,
    cancel: &AtomicBool,
) -> (StepState, String, String) {
    collect_limit(dev, dir, cancel, 8)
}

pub(super) fn collect_limit(
    dev: &dyn Device,
    dir: &str,
    cancel: &AtomicBool,
    max_reads: usize,
) -> (StepState, String, String) {
    let max_reads = max_reads.clamp(1, 8);
    let mut pages = Vec::new();
    let mut page = 1;
    let mut seen = Vec::new();
    let mut reads = 0;
    let mut previous = None;
    let mut confirming = false;
    let (mut status, mut reason) = loop {
        if cancel.load(Ordering::Relaxed) {
            break (StepState::Rejected, "已取消".into());
        }
        let budget = Budget::new(cancel);
        let sc = match fresh(dev, budget) {
            Ok(sc) => sc,
            Err(e) => break (StepState::Failed, format!("读屏失败，收集不完整（{e}）")),
        };
        reads += 1;
        let fp = tree_fingerprint(&sc.nodes);
        let unchanged = previous == Some(fp);
        previous = Some(fp);
        let before = seen.len();
        for it in format_screen(&sc.nodes).items {
            if it.password || it.label == "（无文字）" {
                continue;
            }
            let key = format!("{}|{}", it.role, it.label);
            if !seen.contains(&key) {
                pages.push(page);
                seen.push(key);
            }
        }
        if seen.len() == before {
            // 加载慢或短暂占位时原地再读一次，计入同一个上限，绝不补滑。
            if !confirming && reads < max_reads {
                confirming = true;
                std::thread::sleep(Duration::from_millis(350));
                continue;
            }
            if seen.is_empty() {
                break (StepState::Failed, "未读到可收集的文字".into());
            }
            if confirming {
                let why = if unchanged {
                    "控件树未变"
                } else {
                    "没有新增条目"
                };
                break (
                    StepState::Done,
                    format!("复查后{why}，无法确认已到列表边界"),
                );
            }
        }
        if reads >= max_reads {
            break (StepState::Partial, "达到读取上限，收集可能不完整".into());
        }
        confirming = false;
        if cancel.load(Ordering::Relaxed) {
            break (StepState::Rejected, "已取消".into());
        }
        if let Err(e) = scroll_content(dev, dir) {
            break (StepState::Failed, format!("滑动失败，收集不完整（{e}）"));
        }
        page += 1;
        std::thread::sleep(Duration::from_millis(350));
    };
    if cancel.load(Ordering::Relaxed) {
        status = StepState::Rejected;
        reason = "已取消".into();
    } else if !seen.is_empty() && (status == StepState::Failed || seen.len() > 60) {
        status = StepState::Partial;
    }
    let prefix = if status == StepState::Partial {
        "部分结果，"
    } else {
        ""
    };
    let limit = if seen.len() > 60 {
        "（仅列前 60 条）"
    } else {
        ""
    };
    let summary = format!(
        "{prefix}读屏 {reads} 次，去重后 {} 条，{reason}{limit}",
        seen.len()
    );
    let mut out = summary.clone();
    seen.truncate(60);
    if !seen.is_empty() {
        out.push('\n');
        let mut current = 0;
        for (p, key) in pages.into_iter().zip(seen) {
            if current != p {
                out.push_str(&format!("\n第 {p} 屏新增："));
                current = p;
            } else {
                out.push_str(" / ");
            }
            out.push_str(&key);
        }
    }
    (status, summary, out)
}
