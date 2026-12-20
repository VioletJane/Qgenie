//! Keep execution separate from evidence. Successful plain text needs no extra envelope.
use super::*;
#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    Executed,
    Changed,
    Unconfirmed,
    Partial,
    Failed,
    Rejected,
    Nonzero,
    Unknown,
}

pub(super) struct Report {
    pub state: Outcome,
    pub verified_action: bool,
    pub body: String,
}

impl Report {
    pub fn new(steps: &[Step], body: String) -> Self {
        let verified_action = steps
            .last()
            .is_some_and(|s| matches!(s.kind, StepKind::Verify));
        let state = match steps.last().map(|s| &s.status) {
            Some(StepState::Done) if verified_action => Outcome::Changed,
            Some(StepState::Done) => Outcome::Executed,
            Some(StepState::Unconfirmed) => Outcome::Unconfirmed,
            Some(StepState::Failed) => Outcome::Failed,
            Some(StepState::Rejected) => Outcome::Rejected,
            Some(StepState::Nonzero) => Outcome::Nonzero,
            Some(StepState::Partial) => Outcome::Partial,
            _ => Outcome::Unknown,
        };
        Self {
            state,
            verified_action,
            body,
        }
    }
    pub fn success(&self) -> bool {
        matches!(self.state, Outcome::Executed | Outcome::Changed)
    }
    pub fn render(self) -> String {
        let tag = match self.state {
            Outcome::Rejected => "已拒绝",
            Outcome::Failed => "失败",
            Outcome::Partial => "部分结果",
            Outcome::Nonzero => "非零退出",
            Outcome::Unconfirmed => "效果未确认",
            _ => return self.body,
        };
        if self.body.contains(tag) {
            self.body
        } else {
            format!("【{tag}】{}", self.body)
        }
    }
}

pub fn line(it: &ScreenItem, n: &serde_json::Value) -> String {
    let mut s = format!("[{}] {} {}", it.id, it.role, it.label);
    // 输入框显示当前内容（密码除外），否则模型无法判断"已经填过了"
    if it.editable && !it.password {
        if let Some(t) = n
            .get("t")
            .and_then(|x| x.as_str())
            .filter(|t| !t.is_empty())
        {
            s = format!("[{}] {} \"{}\"", it.id, it.role, t);
        }
    }
    if it.editable && it.password {
        s.push_str("（不可代填，需人工）");
    }
    if let Some(v) = n.get("chk").and_then(|x| x.as_bool()) {
        s.push_str(if v { " · 开" } else { " · 关" });
    }
    if n["long"] == true {
        s.push_str(" · 可长按");
    }
    if let Some(v) = n["progress"].as_i64() {
        s.push_str(&format!(" · {v}%"));
    }
    if it.scrollable {
        s.push_str(" · 可滚动");
    }
    if n.get("dis").and_then(|x| x.as_bool()).unwrap_or(false) {
        s.push_str(" · 不可用");
    }
    if it.label == "（无文字）" {
        if let Some((x, y, right, bottom)) = click::raw_bounds(n) {
            s.push_str(&format!(" · 左上({x},{y}) {}×{}", right - x, bottom - y));
        }
    }
    if !it.password {
        for (k, name) in [("d", "描述"), ("id", "ID")] {
            if let Some(v) = n[k].as_str().filter(|v| !v.is_empty() && *v != it.label) {
                let v = if k == "id" {
                    v.rsplit('/').next().unwrap_or(v)
                } else {
                    v
                };
                s.push_str(&format!(
                    " · {name} {}",
                    v.chars().take(50).collect::<String>()
                ));
            }
        }
    }

    s.replace(['\n', '\r'], " ")
}

// Return a small, actionable view. Keep IDs identical to the full view.
pub fn preview(before: &[ScreenItem], sc: &Screen, view: &ScreenView) -> String {
    if view.items.is_empty() {
        return "\n当前没有可编号的控件。".into();
    }
    let known: std::collections::HashSet<_> = before.iter().map(|i| i.fp.as_str()).collect();
    let mut lines: Vec<_> = view.items.iter().collect();
    if lines.len() > 10 {
        lines.sort_by_key(|it| (known.contains(it.fp.as_str()), it.role == "文本"));
    }
    let count = view.items.len();
    let mut msg = format!(
        "\n当前编号（共 {count} 项{}）：",
        if count > 10 { "，节选" } else { "" }
    );
    for it in lines.into_iter().take(10) {
        let line = line(it, &sc.nodes[it.ix]);
        msg.push('\n');
        msg.extend(line.chars().take(96));
        if line.chars().count() > 96 {
            msg.push('…');
        }
    }
    msg
}
