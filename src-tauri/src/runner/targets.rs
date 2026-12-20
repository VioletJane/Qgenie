//! Device targets are data. Exact matches only, never rank and click an ambiguous result.
use super::*;
use serde_json::{json, Value};

pub(super) fn describe(specs: &mut Value) {
    for spec in specs.as_array_mut().unwrap() {
        let f = &mut spec["function"];
        let tap = f["name"] == "tap";
        if !tap && f["name"] != "type" && f["name"] != "scroll" && f["name"] != "gesture" {
            continue;
        }
        let p = &mut f["parameters"]["properties"];
        p["id"]["minimum"] = json!(1);
        p[if tap { "text" } else { "label" }] =
            json!({"type":"string","description":"目标文字，精确匹配。编号或语义定位二选一。"});
        p["description"] = json!({"type":"string","description":"无障碍描述"});
        p["resource_id"] = json!({"type":"string","description":"完整资源 ID 或末段"});
        p["near"] = json!({"type":"string","description":"同一行内的唯一文字锚点"});
    }
}

pub(super) fn resource(n: &Value, s: &str) -> bool {
    let id = n["id"].as_str().unwrap_or("");
    !s.is_empty() && (id == s || id.rsplit('/').next() == Some(s))
}

pub(super) fn condition(a: &Value) -> String {
    if let Some(s) = a["condition"].as_str() {
        return s.trim().into();
    }
    let k = a["kind"].as_str().unwrap_or("");
    match a["value"].as_str() {
        Some(v) => format!("{k}:{v}"),
        None => k.to_owned(),
    }
}

#[derive(Clone)]
pub(super) struct Selector {
    label: Option<String>,
    desc: Option<String>,
    resource: Option<String>,
    near: Option<String>,
    editable: bool,
    scroll: bool,
}
impl Selector {
    pub fn parse(name: &str, a: &Value) -> Result<Option<Self>, String> {
        if name=="gesture" && a.get("from").is_some() {return Ok(None);}
        let field = |key: &str| a[key].as_str().map(str::trim).map(str::to_owned);
        let sel = Self {
            label: field(if name == "tap" { "text" } else { "label" }),
            desc: field("description"),
            resource: field("resource_id"),
            near: field("near"),
            editable: name == "type",
            scroll: name == "scroll",
        };
        if [&sel.label, &sel.desc, &sel.resource, &sel.near]
            .into_iter()
            .flatten()
            .any(|v| v.is_empty())
        {
            return Err("定位字段不能为空".into());
        }
        if sel.label.is_none() && sel.desc.is_none() && sel.resource.is_none() && sel.near.is_none()
        {
            if a["id"].is_null() && !sel.scroll {
                return Err(format!(
                    "请指定 id、{}、description 或 resource_id",
                    if name == "tap" { "text" } else { "label" }
                ));
            }
            return Ok(None);
        }
        if !a["id"].is_null() {
            return Err("编号 id 和语义定位只能选一种".into());
        }
        if !sel.editable
            && !sel.scroll
            && sel.label.is_none()
            && sel.desc.is_none()
            && sel.resource.is_none()
        {
            return Err("near 需配合文字、描述或资源 ID 使用".into());
        }
        Ok(Some(sel))
    }
    pub fn find(&self, sc: &Screen, items: &[ScreenItem]) -> Result<usize, String> {
        let mut hits = Vec::new();
        let mut anchors = Vec::new();
        for it in items {
            let n = &sc.nodes[it.ix];
            let eq = |key: &str, s: &str| n[key].as_str().is_some_and(|t| t.trim() == s);
            if !it.password && self.near.as_ref().is_some_and(|s| eq("t", s) || eq("d", s)) {
                anchors.push(it);
            }
            if self.editable && !it.editable || self.scroll && !it.scrollable {
                continue;
            }
            if self
                .label
                .as_ref()
                .is_some_and(|s| it.password || !eq("t", s))
                || self
                    .desc
                    .as_ref()
                    .is_some_and(|s| it.password || !eq("d", s))
            {
                continue;
            }
            if let Some(s) = &self.resource {
                if !resource(n, s) {
                    continue;
                }
            }
            hits.push(it);
        }
        if self.near.is_some() {
            if anchors.len() != 1 {
                return Err(candidates("同一行的锚点缺失或不唯一", sc, &hits));
            }
            let (_, top, _, bottom) =
                click::raw_bounds(&sc.nodes[anchors[0].ix]).ok_or("锚点位置不可用")?;
            hits.retain(|it| {
                click::raw_bounds(&sc.nodes[it.ix]).is_some_and(|(_, y, _, b)| {
                    let center = y + (b - y) / 2;
                    center >= top && center <= bottom
                })
            });
        }
        match hits.as_slice() {
            [it] => Ok(it.ix),
            [] => Err(candidates(
                "未找到匹配目标",
                sc,
                &items
                    .iter()
                    .filter(|it| (!self.editable || it.editable) && (!self.scroll || it.scrollable))
                    .collect::<Vec<_>>(),
            )),
            _ => Err(candidates("多个目标匹配，请按编号选择", sc, &hits)),
        }
    }
}

fn candidates(reason: &str, sc: &Screen, hits: &[&ScreenItem]) -> String {
    let mut text = format!("{reason}，未执行。当前候选（最多 6 项）：");
    for it in hits.iter().take(6) {
        let pos = click::raw_bounds(&sc.nodes[it.ix])
            .map(|(x, y, _, _)| format!(" @({x},{y})"))
            .unwrap_or_default();
        text.push_str(&format!(
            "\n[{}] {} {}{}",
            it.id,
            it.role,
            it.label
                .chars()
                .take(48)
                .collect::<String>()
                .replace(['\n', '\r'], " "),
            pos
        ));
    }
    if hits.is_empty() {
        text.push_str("无，请重新 screen 检查页面。");
    }
    text
}

pub(super) fn pick(
    call: &ToolCall,
    dev: &dyn Device,
    cancel: &AtomicBool,
    screen: &mut Option<Screen>,
    items: &mut Vec<ScreenItem>,
) -> Result<Option<ScreenItem>, String> {
    let selector = Selector::parse(&call.name, &call.args)?;
    let item = if let Some(sel) = selector {
        if screen.is_none() {
            let sc = perception::fresh(dev, Budget::new(cancel))?;
            *items = format_screen(&sc.nodes).items;
            *screen = Some(sc);
        }
        let ix = sel.find(screen.as_ref().unwrap(), items)?;
        let mut it = items.iter().find(|it| it.ix == ix).unwrap().clone();
        it.selector = Some(sel);
        it
    } else if let Some(id) = call.args["id"].as_u64() {
        let sc = screen
            .as_ref()
            .ok_or("还没读过屏幕。先调用 screen 获取编号。")?;
        items
            .iter()
            .find(|i| i.id as u64 == id)
            .cloned()
            .ok_or_else(|| candidates("编号已失效", sc, &items.iter().collect::<Vec<_>>()))?
    } else {
        return Ok(None);
    };
    if call.name == "scroll" && !item.scrollable {
        return Err("该目标不可滚动，未执行整屏滑动。".into());
    }
    if call.name == "type" && !item.editable {
        return Err("目标不是输入框，请选择可编辑控件。".into());
    }
    Ok(Some(item))
}
