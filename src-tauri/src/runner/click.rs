//! 主 Agent 的编号和像素点击共用审批、复核、执行记录与结果验证。
use super::*;
use serde_json::Value;
use std::time::Instant;

pub(super) enum Input<'a> {
    Node(&'a ScreenItem, &'a str),
    Point(i32, i32, &'a Option<Shot>),
}

type Point = (i32, i32);

pub(super) fn image_id(png: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    png.hash(&mut hash);
    hash.finish()
}

fn inside((x, y): Point, (left, top, width, height): (i32, i32, i32, i32)) -> bool {
    x >= left && y >= top && x < left.saturating_add(width) && y < top.saturating_add(height)
}

pub(super) fn consent(label: &str) -> bool {
    let s = label
        .chars()
        .filter(|c| !c.is_whitespace() && !"「」《》“”\"".contains(*c))
        .collect::<String>()
        .to_lowercase();
    let s = s.trim_matches(['「', '」', '。', '！', '!']);
    if [
        "不同意",
        "拒绝",
        "暂不",
        "不允许",
        "disagree",
        "don't allow",
        "deny",
    ]
    .iter()
    .any(|w| s.contains(w))
    {
        return false;
    }
    matches!(
        s,
        "同意"
            | "我同意"
            | "确认同意"
            | "同意并继续"
            | "同意并使用"
            | "接受"
            | "接受并继续"
            | "允许"
            | "始终允许"
            | "仅在使用中允许"
            | "仅在使用该应用时允许"
            | "仅此次允许"
            | "允许本次"
            | "授权"
            | "确认授权"
            | "立即授权"
            | "agree"
            | "iagree"
            | "accept"
            | "allow"
            | "agreeandcontinue"
            | "whileusingtheapp"
            | "onlythistime"
    ) || (s.contains("同意")
        && ["隐私", "协议", "条款", "授权", "政策"]
            .iter()
            .any(|w| s.contains(w)))
        || s.contains("permission_allow")
}

pub(crate) fn consent_at(nodes: &[Value], point: Point) -> Option<String> {
    nodes.iter().enumerate().find_map(|(ix, n)| {
        let label = label_of(n);
        let id = n["id"].as_str().unwrap_or_default();
        let text = if consent(&label) {
            label
        } else if consent(id) {
            id.to_string()
        } else {
            return None;
        };
        inside(point, item_rect(nodes, ix)?).then_some(text)
    })
}

// 不让另一个同名、同位置的按钮继承先前授权；比较点击范围内的控件身份。
pub(super) fn raw_bounds(n: &Value) -> Option<(i64, i64, i64, i64)> {
    let b = n["b"].as_array()?;
    if b.len() != 4 {
        return None;
    }
    let rect = (
        b[0].as_i64()?,
        b[1].as_i64()?,
        b[2].as_i64()?,
        b[3].as_i64()?,
    );
    (rect.0 < rect.2 && rect.1 < rect.3).then_some(rect)
}
pub(crate) fn point_targets(nodes: &[Value], (x, y): Point) -> Vec<(&Value, String)> {
    nodes
        .iter()
        .filter_map(|n| {
            let (l, t, r, b) = raw_bounds(n)?;
            ((l..r).contains(&i64::from(x)) && (t..b).contains(&i64::from(y)))
                .then(|| (&n["id"], node_fp(n)))
        })
        .collect()
}

fn is_launcher(activity: &str) -> bool {
    let Some((pkg, class)) = activity.split_once('/') else {
        return false;
    };
    matches!(
        pkg,
        "com.android.launcher"
            | "com.android.launcher3"
            | "com.google.android.apps.nexuslauncher"
            | "com.miui.home"
            | "com.sec.android.app.launcher"
            | "com.huawei.android.launcher"
            | "com.oppo.launcher"
    ) && (class.ends_with("Launcher")
        || class.ends_with(".LauncherActivity")
        || class.ends_with(".HomeActivity"))
}

/// 只有启动器里独立、不可点的文字标签才寻找上方图标。普通按钮绝不向上吸附。
fn fallback_point(activity: &str, nodes: &[Value], r: &Resolved) -> Point {
    let original = (r.x, r.y);
    let n = &nodes[r.ix];
    if n["clk"] == true
        || !is_launcher(activity)
        || consent(&r.label)
        || !n["c"].as_str().is_some_and(|c| c.ends_with("TextView"))
    {
        return original;
    }
    let Some((left, top, w, h)) = r.rect else {
        return original;
    };
    if !(1..120).contains(&h) || w <= 0 {
        return original;
    }
    let mut candidates = nodes.iter().filter_map(|icon| {
        if !icon["c"].as_str()?.ends_with("ImageView") {
            return None;
        }
        let label = icon["d"].as_str().unwrap_or("");
        if !label.is_empty() && label != r.label {
            return None;
        }
        let b = icon["b"].as_array()?;
        if b.len() != 4 {
            return None;
        }
        let v = |i: usize| i32::try_from(b[i].as_i64()?).ok();
        let (x, y, right, bottom) = (v(0)?, v(1)?, v(2)?, v(3)?);
        if x < 0
            || y < 0
            || x >= right
            || y >= bottom
            || bottom > top
            || top - bottom > 120
            || r.x < x
            || r.x >= right
            || right - x > 2 * (bottom - y)
            || bottom - y > 2 * (right - x)
        {
            return None;
        }
        let center = (x + (right - x) / 2, y + (bottom - y) / 2);
        (center.0 >= left && center.0 < left + w && consent_at(nodes, center).is_none())
            .then_some(center)
    });
    match (candidates.next(), candidates.next()) {
        (Some(p), None) => p,
        _ => original,
    }
}

pub(crate) fn same_control(old:&Value, new:&Value) -> bool {
    new["dis"] != true && ["id","c","clk","chk","edt","pwd"].iter().all(|k| old[*k] == new[*k])
}

pub(super) fn resolve_control(item: &ScreenItem, before: &Screen, now: &Screen) -> Result<Resolved, String> {
    let r = resolve_in_screen(item, now)?;
    if let Some(sel)=&item.selector{
        if sel.find(now,&format_screen(&now.nodes).items).ok()!=Some(r.ix) {
            return Err("当前目标已变化或不再唯一，请重新读屏".into());
        }
    }
    let old = before.nodes.get(item.ix).ok_or("原控件已失效")?;
    let new = &now.nodes[r.ix];
    if !same_control(old, new) || label_of(old) != r.label
    {
        return Err("目标控件身份或状态已变化，请重新读屏".into());
    }
    Ok(r)
}

pub(crate) fn ensure_activity(dev: &dyn Device, expected: &str) -> Result<(), String> {
    let current = dev.current_activity()?;
    if current != expected || current.is_empty() {
        return Err("前台页面已改变或无法确认，已停止操作，请重新读屏".into());
    }
    Ok(())
}

fn point_text(p: Point) -> String {
    format!("({}, {})", p.0, p.1)
}
fn note(step: &mut Step, key: &str, value: &str) {
    step.detail.insert(key.into(), json_str(value));
}

// Only report comparable state. A changed counter is evidence, not proof of the goal.
pub(super) fn change(before: &Screen, after: &Screen, ix: usize) -> Option<String> {
    let old = before.nodes.get(ix)?;
    let new = after.nodes.get(ix)?;
    if old["pwd"] == true || old["edt"] == true || raw_bounds(old).is_none()
        || ["b","c","id","clk","pwd","edt"].iter().any(|k| old[*k] != new[*k]) {
        return None;
    }
    if let (Some(a), Some(b)) = (old["chk"].as_bool(), new["chk"].as_bool()) {
        if a != b { return Some(if b { "已选中" } else { "已取消选中" }.into()); }
    }
    let number = |v: &Value| v.as_u64().or_else(|| v.as_str()?.trim().parse::<u32>().ok().map(u64::from));
    for key in ["progress","t","d","hint"] {
        if let (Some(a), Some(b)) = (number(&old[key]),number(&new[key])) {
            if a != b { return Some(format!("控件数值 {a} → {b}")); }
        }
    }
    // A separate counter may be a sibling. Only describe one unambiguous change.
    if before.nodes.len() != after.nodes.len() || before.truncated || after.truncated { return None; }
    let mut delta = None;
    for (a,b) in before.nodes.iter().zip(&after.nodes) {
        if a["t"] == b["t"] || a["pwd"] == true || a["edt"] == true || a["clk"] == true { continue; }
        if raw_bounds(a).is_none() || ["b","c","id","pwd","edt","clk"].iter().any(|k| a[*k] != b[*k]) {
            continue;
        }
        if let (Some(x), Some(y)) = (number(&a["t"]),number(&b["t"])) {
            if x == y { continue; }
            if delta.is_some() { return None; }
            delta = Some(format!("页面数值 {x} → {y}"));
        }
    }
    delta
}

struct Sent {
    description: String,
    before: Screen,
    target: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute(
    rt: &Runtime,
    dev: &dyn Device,
    round: usize,
    input: Input<'_>,
    last: Option<&Screen>,
    goal: &str,
    auto_max: usize,
    timeout: u64,
    cancel: &Arc<AtomicBool>,
    prev_activity: &mut String,
    observed: &mut Option<Screen>,
) -> (String, Option<String>) {
    let (title, action) = match input {
        Input::Node(item, why) => {
            let mut action = ModelAction::act("tap");
            action.reason = why.into();
            (format!("点按「{}」", item.label), action)
        }
        Input::Point(x, y, _) => {
            let mut action = ModelAction::act("tap_xy");
            action.reason = format!("按刚才那张截图的坐标 ({x}, {y}) 点击");
            (format!("按坐标点 ({x}, {y})"), action)
        }
    };
    let mut step = Step::new(round, StepKind::Act, title.clone());
    let index = rt.push_indexed(step.clone());
    let start = Instant::now();
    let mut stop = None;
    let mut preview = None;
    let dispatch = (|| -> Result<Sent, String> {
        let check = || {
            if cancel.load(Ordering::Relaxed) {
                Err("用户打断了".to_string())
            } else {
                Ok(())
            }
        };
        check()?;
        let mut screen = match perception::fresh(dev, Budget::new(cancel)) {
            Ok(sc) => sc,
            // 自绘界面可能完全没有无障碍节点，仍保留截图点按能力。
            Err(_) if matches!(input, Input::Point(..)) && last.is_none() => Screen {
                nodes: vec![],
                seq: 0,
                epoch: 0,
                stale: false,
                cache_age_ms: None, truncated: false,
            },
            Err(e) => return Err(e),
        };
        let mut button = match input {
            Input::Node(item, _) => Some(resolve_control(
                item,
                last.ok_or("缺少原始控件树")?,
                &screen,
            )?),
            Input::Point(..) => None,
        };
        let original = match (&input, &button) {
            (Input::Point(x, y, _), _) => (*x, *y),
            (_, Some(r)) => (r.x, r.y),
            _ => unreachable!(),
        };
        note(&mut step, "原始坐标", &point_text(original));
        let sensitive = consent_at(&screen.nodes, original);
        if let Input::Point(..) = input {
            if last.is_some_and(|s| {
                point_targets(&s.nodes, original) != point_targets(&screen.nodes, original)
            }) {
                return Err("截图位置上的控件已变化，请重新截图".into());
            }
        }
        let target = sensitive
            .as_ref()
            .map(|label| Target {
                label: label.clone(),
                checkable: false,
                password: false,
            })
            .or_else(|| {
                button.as_ref().map(|r| Target {
                    label: r.label.clone(),
                    checkable: r.checkable,
                    password: false,
                })
            });
        let waited = approval_required(&action, target.as_ref(), goal, auto_max);
        if waited {
            let activity = dev.current_activity()?;
            if activity.is_empty() {
                return Err("无法确认当前页面，未执行点击".into());
            }
            if let Err(e) = gate(
                rt,
                dev,
                round,
                &action,
                target.as_ref(),
                goal,
                auto_max,
                timeout,
                cancel,
            ) {
                stop = Some(if cancel.load(Ordering::Relaxed) {
                    "cancelled".into()
                } else {
                    e.clone()
                });
                return Err(e);
            }
            check()?;
            ensure_activity(dev, &activity)?;
            *prev_activity = activity;
            let now = match perception::fresh(dev, Budget::new(cancel)) {
                Ok(sc) => sc,
                Err(_) if screen.nodes.is_empty() && matches!(input, Input::Point(..)) => {
                    let Input::Point(_, _, Some(shot)) = input else {
                        return Err("缺少截图".into());
                    };
                    let png = dev.screenshot(Budget::new(cancel))?;
                    if Some(image_id(&png)) != shot.visual {
                        return Err("审批后画面已变化，请重新截图".into());
                    }
                    screen.clone()
                }
                Err(e) => return Err(e),
            };
            match input {
                Input::Node(item, _) => {
                    let r = resolve_control(item, last.ok_or("缺少原始控件树")?, &now)?;
                    if consent_at(&now.nodes, (r.x, r.y)) != sensitive {
                        return Err("审批后授权目标已变，请重新读屏".into());
                    }
                    button = Some(r);
                }
                Input::Point(..) => {
                    if tree_fingerprint(&screen.nodes) != tree_fingerprint(&now.nodes)
                        || point_targets(&screen.nodes, original)
                            != point_targets(&now.nodes, original)
                        || consent_at(&now.nodes, original) != sensitive
                    {
                        return Err("审批后界面或目标位置已变，请重新截图".into());
                    }
                }
            }
            screen = now;
            note(&mut step, "审批复核", "已确认页面和目标");
        }

        check()?;
        let target = button.as_ref().map(|v| (v.x,v.y)).unwrap_or(original);
        let mut event = ActEvent::tap(target.0,target.1,button.as_ref().and_then(|v|v.rect),"");
        event.phase=Some("prepare");
        emit_act(rt,&event);
        preview=Some(event);
        let mut target_ix = button.as_ref().map(|r| r.ix);
        let (point, description, rect) =
            if let (Input::Node(item, _), Some(mut r)) = (&input, button) {
                let attempt = if r.seq == 0 {
                    Ok((false, "当前使用备用快照，没有可操作的节点引用".into()))
                } else {
                    dev.act(r.seq, "click", r.ix, serde_json::json!({}))
                };
                match attempt {
                    Ok((true, via)) => ((r.x, r.y), format!("{title}（{via}）"), r.rect),
                    failed => {
                        let (reason, uncertain) = match failed {
                            Ok((_, s)) => (s, false),
                            Err(e) => (e, true),
                        };
                        note(
                            &mut step,
                            "节点点击失败",
                            &reason.chars().take(240).collect::<String>(),
                        );
                        if reason == "disabled" {
                            return Err("控件已禁用，未补点".into());
                        }
                        if (uncertain || reason == "timeout") && (sensitive.is_some() || waited) {
                            return Err("授权节点未返回明确结果，为避免重复操作，请重新读屏".into());
                        }
                        let activity = dev.current_activity()?;
                        if activity.is_empty()
                            || (!prev_activity.is_empty() && activity != *prev_activity)
                        {
                            return Err("页面已变化或无法确认，取消坐标兜底，请重新读屏".into());
                        }
                        *prev_activity = activity;
                        if r.seq != 0 {
                            let now = perception::fresh(dev, Budget::new(cancel))?;
                            r = resolve_control(item, last.ok_or("缺少原始控件树")?, &now)?;
                            screen = now;
                            target_ix = Some(r.ix);
                        }
                        if raw_bounds(&screen.nodes[r.ix]).is_none() {
                            return Err("控件边界无效，取消坐标兜底".into());
                        }
                        let rect = r.rect.ok_or("控件没有有效位置，取消坐标兜底")?;
                        if !inside((r.x, r.y), rect) || r.x < 0 || r.y < 0 {
                            return Err("控件位置无效，取消坐标兜底".into());
                        }
                        let p = fallback_point(prev_activity, &screen.nodes, &r);
                        if consent_at(&screen.nodes, p) != sensitive {
                            return Err("坐标命中的授权目标已改变，取消兜底".into());
                        }
                        if p != (r.x, r.y) {
                            note(&mut step, "校正原因", "启动器独立文字标签对应上方图标");
                        }
                        note(&mut step, "修正坐标", &point_text(p));
                        check()?;
                        dev.tap(p.0, p.1)?;
                        (p, format!("{title} · 坐标兜底 {}", point_text(p)), None)
                    }
                }
            } else if let Input::Point(x, y, shot) = input {
                shot_ticket_check(shot, x.into(), y.into())?;
                note(&mut step, "修正坐标", &point_text(original));
                dev.tap(x, y)?;
                (original, title.clone(), None)
            } else {
                unreachable!()
            };
        if !step.detail.contains_key("修正坐标") {
            note(&mut step, "修正坐标", &point_text(point));
        }
        note(&mut step, "最终落点", &point_text(point));
        note(&mut step, "方式", &description);
        emit_act(rt, &ActEvent::tap(point.0, point.1, rect, &title));
        Ok(Sent {
            description,
            before: screen, target: target_ix,
        })
    })();
    step.ms = Some(start.elapsed().as_millis() as u64);
    let output = match dispatch {
        Err(e) => {
            if let Some(mut event)=preview {
                event.phase=Some("cancel");
                emit_act(rt,&event);
            }
            if cancel.load(Ordering::Relaxed) {
                stop = Some("cancelled".into());
            }
            step.status = if stop.is_some() {
                StepState::Rejected
            } else {
                StepState::Failed
            };
            note(&mut step, "原因", &e);
            rt.patch_at(index, |s| *s = step);
            format!("{title}未完成：{e}")
        }
        Ok(sent) => {
            rt.patch_at(index, |s| *s = step);
            let (_, msg) = settle_action_inner(
                rt,
                dev,
                round,
                prev_activity,
                tree_fingerprint(&sent.before.nodes),
                &sent.description,
                None,
                observed,
                Some((index, &sent.before, sent.target)),
            );
            msg
        }
    };
    (output, stop)
}

#[cfg(test)]
mod tests;
