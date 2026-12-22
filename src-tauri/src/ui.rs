//! 无障碍控件的感知通道。
//!
//! 设备侧跑 `com.qgenie.helper/.TreeService`（见 `qgenie/helper/`），
//! 它把裁剪后的控件树以 `SNAP <序号> <耗时>ms nodes=<n> <json>` 的形式打到 logcat。
//! 这里起一个常驻线程读那条日志流，缓存每个 serial 的最新一份树。
//!
//! 主动读屏使用按设备复用的 ADB 转发。后台探活不触发构树，
//! 只有主动通道异常时才使用耗时较长的 uiautomator。

mod budget;
mod channel;
pub use budget::Budget;
pub use channel::{close_forwards, ensure_forward, fetch_within, health, ping, retain_online};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const LOG_TAG: &str = "QGENIE_TREE";
pub const HELPER_PKG: &str = "com.qgenie.helper";
pub const HELPER_SVC: &str = "com.qgenie.helper/.TreeService";

/// 一个控件节点的精简表示，字段名刻意短——一次可能几百个节点。
#[derive(Serialize, Clone, Debug)]
pub struct UiNode {
    /// 类名（末段）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub c: String,
    /// 文本
    #[serde(skip_serializing_if = "String::is_empty")]
    pub t: String,
    /// contentDescription
    #[serde(skip_serializing_if = "String::is_empty")]
    pub d: String,
    /// resource-id
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// 屏幕坐标 [l, t, r, b]
    pub b: [i32; 4],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clk: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub scr: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub edt: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pwd: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub long: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chk: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dis: bool,
}

impl UiNode {
    /// 面积，用于在多个可点击祖先里挑「最贴近的那个」
    fn area(&self) -> i64 {
        let w = (self.b[2] - self.b[0]).max(0) as i64;
        let h = (self.b[3] - self.b[1]).max(0) as i64;
        w * h
    }

    /// a 是否完整包含 b（用来判断谁是谁的祖先）
    fn contains(&self, other: &UiNode) -> bool {
        self.b[0] <= other.b[0]
            && self.b[1] <= other.b[1]
            && self.b[2] >= other.b[2]
            && self.b[3] >= other.b[3]
    }

    // 裁剪后的树没有可靠父指针。只取边界内唯一的静态短标签，不跨独立控件。
    pub(crate) fn child_label<'a>(&self, nodes: &'a [Self]) -> Option<&'a str> {
        if !self.clk || self.scr || self.edt || self.pwd || self.dis
            || !self.t.is_empty() || !self.d.is_empty() || !self.id.is_empty() {
            return None;
        }
        let mut label = None;
        for n in nodes {
            if std::ptr::eq(n, self) || !self.contains(n) || n.area() == 0 { continue; }
            if n.pwd || n.edt || n.clk || n.scr || n.long || n.dis { return None; }
            let text = if n.t.trim().is_empty() { n.d.trim() } else { n.t.trim() };
            if text.is_empty() { continue; }
            if text.chars().count() > 48 || text.contains(['\r','\n']) || label.is_some_and(|s| s != text) {
                return None;
            }
            label = Some(text);
        }
        label
    }

    /// 中心点，直接可以喂给 scrcpy control
    pub fn center(&self) -> (i32, i32) {
        (
            (self.b[0] + self.b[2]) / 2,
            (self.b[1] + self.b[3]) / 2,
        )
    }
    /// 给模型看的短描述
    pub fn label(&self) -> String {
        if !self.t.is_empty() {
            self.t.clone()
        } else if !self.d.is_empty() {
            self.d.clone()
        } else if !self.id.is_empty() {
            self.id.clone()
        } else {
            format!("{}[{}]", self.c, self.b.map(|v| v.to_string()).join(","))
        }
    }
}

/// `find` 的结果：命中的节点，以及真正该点的那个节点。
///
/// 为什么要分开：实测 `ui_find("WLAN")` 会命中 `android:id/summary`
/// （副标题文字，clickable=false），而真正可点的是它的父 LinearLayout。
/// 直接点不可点区域等于什么都没发生，Agent 会误以为操作成功。
pub struct FindHit<'a> {
    /// 文本/描述命中的原始节点
    pub matched: &'a UiNode,
    /// 实际应该点击的节点（可点击祖先，找不到就是 matched 自己）
    pub target: &'a UiNode,
    /// 是否发生过回溯
    pub via_ancestor: bool,
}

/// 某一时刻的完整快照。
#[derive(Serialize, Clone, Debug)]
pub struct UiSnapshot {
    pub serial: String,
    /// 服务侧的第几次重建，用于判断是否拿到新快照
    pub seq: u64,
    /// 服务内部构建耗时（ms）
    pub build_ms: f64,
    /// 仅在助手复用了有效快照时提供，0 也表示命中。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_age_ms: Option<u64>,
    /// 按设备报告的缓存年龄修正的宿主时间（epoch ms）
    pub at_ms: u64,
    pub nodes: Vec<UiNode>,
    /// 被裁剪掉多少（visited > emitted 说明过滤生效）
    pub visited: u32,
    pub truncated: bool,
    /// 设备侧刷新失败、回落到了上次缓存的快照。
    /// 可以给人看，但不能用它做动作——它可能属于另一屏。
    pub stale: bool,
}

impl UiSnapshot {
    /// 按文本/描述/id 找第一个匹配的节点，供 Agent 定位目标
    pub fn find(&self, needle: &str) -> Option<&UiNode> {
        let n = needle.trim();
        if n.is_empty() {
            return None;
        }
        let lower = n.to_lowercase();
        self.nodes
            .iter()
            .find(|x| {
                x.t.to_lowercase() == lower
                    || x.d.to_lowercase() == lower
                    || x.id.to_lowercase() == lower
            })
            .or_else(|| {
                self.nodes.iter().find(|x| {
                    x.t.to_lowercase().contains(&lower)
                        || x.d.to_lowercase().contains(&lower)
                        || x.id.to_lowercase().contains(&lower)
                })
            })
    }

    /// 找命中的节点并解出「该点哪里」。
    ///
    /// 回溯逻辑：命中的节点若不可点击，就在包含它的节点里挑**面积最小**的那个
    /// 可点击祖先（最小 = 最贴近目标，避免点到整屏的根布局）。
    /// 用几何包含而不是层级，是因为树经过裁剪可能丢掉中间层，depth 反而不可靠。
    pub fn find_target(&self, needle: &str) -> Option<FindHit<'_>> {
        let matched = self.find(needle)?;
        if matched.clk && !matched.dis {
            return Some(FindHit {
                matched,
                target: matched,
                via_ancestor: false,
            });
        }
        // 候选祖先：包含 matched、可点击、可用、且不是它自己
        let mut best: Option<&UiNode> = None;
        for cand in self.nodes.iter() {
            if std::ptr::eq(cand, matched) || !cand.clk || cand.dis {
                continue;
            }
            if !cand.contains(matched) {
                continue;
            }
            // 面积相同的（边界完全一致）也算，取第一个即可
            best = match best {
                None => Some(cand),
                Some(b) => {
                    if cand.area() < b.area() {
                        Some(cand)
                    } else {
                        Some(b)
                    }
                }
            };
        }
        match best {
            Some(t) => Some(FindHit {
                matched,
                target: t,
                via_ancestor: true,
            }),
            None => Some(FindHit {
                matched,
                target: matched,
                via_ancestor: false,
            }),
        }
    }
}

/// 每个 serial 一条监听线程 + 一份最新快照。
pub struct UiHub {
    pub latest: Mutex<HashMap<String, UiSnapshot>>,
    /// 每条流的停止标志
    pub stops: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// 全局计数，用于前端判断是否在刷新
    pub updates: AtomicU64,
}

impl UiHub {
    pub fn new() -> Self {
        UiHub {
            latest: Mutex::new(HashMap::new()),
            stops: Mutex::new(HashMap::new()),
            updates: AtomicU64::new(0),
        }
    }

    pub fn stop(&self, serial: &str) {
        if let Ok(mut g) = self.stops.lock() {
            if let Some(f) = g.remove(serial) {
                f.store(true, Ordering::Relaxed);
            }
        }
        if let Ok(mut g) = self.latest.lock() {
            g.remove(serial);
        }
    }

    pub fn get(&self, serial: &str) -> Option<UiSnapshot> {
        self.latest.lock().ok().and_then(|g| g.get(serial).cloned())
    }
}

/// 从一行 logcat 里解析 SNAP 记录。
///
/// 实际格式（`-v brief`）：
///   `I/QGENIE_TREE( 8168): SNAP 5 56.9ms nodes=25 {"ok":true,...}`
/// 也可能夹带别的日志，所以只认包含 `SNAP ` 且后面能解析出 JSON 的行。
pub fn parse_snap_line(line: &str) -> Option<(u64, f64, String)> {
    let idx = line.find("SNAP ")?;
    let rest = &line[idx + 5..];
    let mut parts = rest.splitn(3, ' ');
    let seq: u64 = parts.next()?.trim().parse().ok()?;
    let ms_tok = parts.next()?.trim(); // "56.9ms"
    let build_ms: f64 = ms_tok.trim_end_matches("ms").parse().ok()?;
    let tail = parts.next()?; // "nodes=25 {json}"
    let json_start = tail.find('{')?;
    let json = tail[json_start..].trim().to_string();
    if !json.ends_with('}') {
        return None; // 被截断的行，丢弃
    }
    Some((seq, build_ms, json))
}

/// 把服务侧的 JSON 转成结构化快照。
pub fn decode_snapshot(serial: &str, seq: u64, build_ms: f64, json: &str) -> Option<UiSnapshot> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if !v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
        return None;
    }
    let nodes = v
        .get("nodes")?
        .as_array()?
        .iter()
        .filter_map(|n| {
            let b = n.get("b")?.as_array()?;
            if b.len() != 4 {
                return None;
            }
            let mut bounds = [0i32; 4];
            for i in 0..4 {
                bounds[i] = b[i].as_i64().unwrap_or(0) as i32;
            }
            let pwd=n["pwd"]==true;
            Some(UiNode {
                pwd, long:n["long"]==true,
                progress:n["progress"].as_u64().filter(|v|*v<=100).map(|v|v as u8),
                c: n.get("c").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                t: if pwd {String::new()}else{n["t"].as_str().unwrap_or("").to_owned()},
                d: if pwd {String::new()}else{n["d"].as_str().unwrap_or("").to_owned()},
                id: n.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                b: bounds,
                clk: n.get("clk").and_then(|x| x.as_bool()).unwrap_or(false),
                scr: n.get("scr").and_then(|x| x.as_bool()).unwrap_or(false),
                edt: n.get("edt").and_then(|x| x.as_bool()).unwrap_or(false),
                chk: n.get("chk").and_then(|x| x.as_bool()),
                dis: n.get("dis").and_then(|x| x.as_bool()).unwrap_or(false),
            })
        })
        .collect::<Vec<_>>();
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // 快照自带的序号优先：socket 通道以前用 0 占位，导致「按编号动作」没法校验
    // 编号属于哪一次快照。现在设备侧把 seq 写进 JSON，两条通道都用真实值。
    let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(seq);
    let cache_age_ms = match v.get("cache_age_ms") {
        Some(age) => Some(age.as_u64()?),
        None => None,
    };
    Some(UiSnapshot {
        serial: serial.to_string(),
        seq,
        build_ms: v.get("build_ms").and_then(|x| x.as_f64()).unwrap_or(build_ms),
        cache_age_ms,
        at_ms: at_ms.saturating_sub(cache_age_ms.unwrap_or(0)),
        nodes,
        visited: v.get("visited").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        truncated: v.get("truncated").and_then(|x| x.as_bool()).unwrap_or(false),
        stale: v.get("stale").and_then(|x| x.as_bool()).unwrap_or(false),
    })
}

/* ================= socket 主动通道 =================
   实测结论：这条是主通道。
     · socket 往返 p50 25ms / 稳定后 4.9ms，logcat 通道是 57ms
     · logcat 在 Windows 下中文会乱码，socket 走纯字节 UTF-8 完全正常
     · 最关键：logcat 是被动的，画面静止时缓存会旧到 10 秒以上，那种树不能用
   协议见 helper/TreeServer.kt：1 字节命令 + 4 字节大端长度 + UTF-8 JSON。
*/

/// 设备侧 socket 名，必须和 TreeServer.SOCKET_NAME 一致
pub const SOCKET_NAME: &str = "qgenie_tree";
pub const CMD_GET_TREE: u8 = 0x01;
pub const CMD_PING: u8 = 0x02;
/// 按编号执行动作（命令字节 + 4 字节长度 + JSON 请求体）
pub const CMD_ACT: u8 = 0x03;
const CMD_CACHED_TREE: u8 = 0x04;
const MAX_CACHE_AGE_MS: u64 = 500;

/// 一次 socket 往返：发命令，读回 JSON 文本。
/// `payload` 非空时跟在命令字节后面（4 字节长度 + 内容），用于 CMD_ACT。
fn socket_roundtrip(
    mut s: std::net::TcpStream,
    cmd: u8,
    payload: Option<&str>,
    budget: Budget,
) -> Result<String, String> {
    use std::io::{Read, Write, ErrorKind};
    s.set_write_timeout(Some(budget.remaining()?)).map_err(|e| e.to_string())?;
    s.set_nodelay(true).ok();

    s.write_all(&[cmd]).map_err(|e| format!("发送命令失败: {e}"))?;
    if let Some(p) = payload {
        let bytes = p.as_bytes();
        s.write_all(&(bytes.len() as u32).to_be_bytes())
            .map_err(|e| format!("发送长度失败: {e}"))?;
        s.write_all(bytes).map_err(|e| format!("发送请求体失败: {e}"))?;
    }

    // 分段读也共用同一截止时间；短轮询让取消无需等完整个请求。
    let mut receive = |mut buf: &mut [u8]| -> Result<(), String> {
        while !buf.is_empty() {
            let left = budget.remaining()?.min(std::time::Duration::from_millis(100));
            s.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
            match s.read(buf) {
                Ok(0) => return Err("设备提前断开连接".into()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => continue,
                Err(e) => return Err(format!("读取设备响应失败: {e}")),
            }
        }
        Ok(())
    };
    let mut hdr = [0u8; 4];
    receive(&mut hdr)?;
    let n = u32::from_be_bytes(hdr) as usize;
    if n > 4 * 1024 * 1024 {
        return Err(format!("响应过大: {n} 字节"));
    }
    let mut body = vec![0u8; n];
    receive(&mut body)?;
    String::from_utf8(body).map_err(|e| format!("响应不是 UTF-8: {e}"))
}

/// 主动向设备要一份最新的控件树。这是 Agent 的主感知入口。
/// 每次只发一个请求，是否重试由调用方根据剩余预算决定。
pub fn fetch_tree(adb: &str, serial: &str) -> Result<UiSnapshot, String> {
    fetch_within(adb, serial, true, Budget::default())
}

/* ================= uiautomator dump 应急兜底 =================
   正常情况下走 helper socket 只要 25ms，不该碰 1.5–2s 的 uiautomator；
   但遇到 helper 异常、瞬态空树或某些系统/自绘窗口 helper 漏读时，
   uiautomator dump 作为最后一层安全网能把整屏控件救回来。
   兜底快照 seq=0，宿主按 bounds 走 scrcpy control 坐标点击，不依赖 TreeService 节点引用。 */

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let ent = &after[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Ok(cp) = u32::from_str_radix(&ent[2..], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Ok(cp) = ent[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let pat = format!("{name}=\"");
    let mut idx = 0usize;
    while let Some(pos) = tag[idx..].find(&pat) {
        let abs = idx + pos;
        // 避免匹配到更长属性名的后缀（例如 content-desc 里的 desc）
        let prev_ok = abs == 0
            || tag.as_bytes()[abs - 1].is_ascii_whitespace();
        let val_start = abs + pat.len();
        if prev_ok {
            let val_end = val_start + tag[val_start..].find('"')?;
            return Some(&tag[val_start..val_end]);
        }
        idx = val_start;
    }
    None
}

fn parse_uiauto_bounds(raw: &str) -> Option<[i32; 4]> {
    // 形如 "[0,120][720,240]"
    let inner = raw.strip_prefix('[')?.strip_suffix(']')?;
    let (a, b) = inner.split_once("][")?;
    let (l, t) = a.split_once(',')?;
    let (r, bm) = b.split_once(',')?;
    Some([
        l.trim().parse().ok()?,
        t.trim().parse().ok()?,
        r.trim().parse().ok()?,
        bm.trim().parse().ok()?,
    ])
}

/// 解析 `uiautomator dump` 产出的 XML，按与 TreeDumper 相同的语义规则提取节点列表。
/// 纯函数，不碰设备，便于单测覆盖。
pub fn parse_uiautomator_xml(xml: &str) -> Vec<UiNode> {
    let mut nodes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<node ") {
        let after = &rest[pos + 6..];
        let Some(end) = after.find('>') else { break };
        let tag = &after[..end];
        rest = &after[end + 1..];

        let t = xml_attr(tag, "text")
            .map(|s| unescape_xml(s).trim().to_string())
            .unwrap_or_default();
        let d = xml_attr(tag, "content-desc")
            .map(|s| unescape_xml(s).trim().to_string())
            .unwrap_or_default();
        let id = xml_attr(tag, "resource-id")
            .map(unescape_xml)
            .unwrap_or_default();
        let c = xml_attr(tag, "class")
            .and_then(|s| s.rsplit('.').next())
            .unwrap_or("")
            .to_string();
        let clk = xml_attr(tag, "clickable") == Some("true");
        let scr = xml_attr(tag, "scrollable") == Some("true");
        let checkable = xml_attr(tag, "checkable") == Some("true");
        let chk = if checkable {
            Some(xml_attr(tag, "checked") == Some("true"))
        } else {
            None
        };
        let dis = xml_attr(tag, "enabled") == Some("false");
        let edt = c.contains("EditText") || c.contains("AutoComplete");

        let pwd=xml_attr(tag,"password")==Some("true");
        let long=xml_attr(tag,"long-clickable")==Some("true");
        let (t,d)=if pwd{(String::new(),String::new())}else{(t,d)};
        let meaningful = !t.is_empty() || !d.is_empty() || clk || scr || edt || long || chk.is_some();
        if !meaningful {
            continue;
        }
        let Some(b) = xml_attr(tag, "bounds").and_then(parse_uiauto_bounds) else {
            continue;
        };
        let has_area = b[2] > b[0] && b[3] > b[1];
        if !has_area && !scr {
            continue;
        }
        let key = format!("{c}|{t}|{d}|{},{},{},{}", b[0], b[1], b[2], b[3]);
        if !seen.insert(key) {
            continue;
        }
        nodes.push(UiNode { c, t, d, id, b, clk, scr, edt, chk, dis, pwd, long, progress:None });
        if nodes.len() >= 400 {
            break;
        }
    }
    nodes
}

/// 应急兜底：走 `adb shell uiautomator dump` 拉一屏控件树（只在 helper 失败或异常空树时触发）。
pub fn dump_uiautomator(adb: &str, serial: &str) -> Result<UiSnapshot, String> {
    dump_within(adb, serial, Budget::default())
}

pub fn dump_within(adb: &str, serial: &str, budget: Budget) -> Result<UiSnapshot, String> {
    let t0 = std::time::Instant::now();
    // 不同请求独立临时文件，超时退出的旧 dump 不会覆盖新快照。
    let out = budget.output(crate::host::background(adb).args([
        "-s", serial, "shell",
        "f=/data/local/tmp/qgenie_$$.xml; trap 'rm -f $f' EXIT; uiautomator dump $f >/dev/null 2>&1 && cat $f",
    ]))?;
    let xml = String::from_utf8_lossy(&out);
    if !xml.contains("<hierarchy") || !xml.contains("</hierarchy>") {
        return Err("uiautomator 未返回完整控件树".into());
    }
    let nodes = parse_uiautomator_xml(&xml);
    if nodes.is_empty() {
        return Err("uiautomator 返回空控件树".into());
    }
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok(UiSnapshot {
        serial: serial.to_string(),
        seq: 0, // 0 表示来自兜底通道，宿主点击时走坐标通道
        build_ms: t0.elapsed().as_millis() as f64,
        cache_age_ms: None,
        at_ms,
        visited: nodes.len() as u32,
        truncated: nodes.len() >= 400,
        stale: false,
        nodes,
    })
}

/// 一个动作的执行结果。
pub struct ActReply {
    pub ok: bool,
    /// 成功时是 node / ancestor / text / scroll；失败时是原因
    pub detail: String,
}

/// 按编号执行动作。
///
/// `seq` 必须来自「解析这个编号时用的那份快照」——设备侧会拒绝序号不符的请求，
/// 因为序号不符意味着两次快照之间界面重建过，同一个编号可能已经指向别的控件。
pub fn act(
    adb: &str,
    serial: &str,
    seq: u64,
    op: &str,
    node_ref: usize,
    extra: serde_json::Value,
) -> Result<ActReply, String> {
    let mut req = serde_json::json!({
        "seq": seq,
        "op": op,
        "ref": node_ref,
    });
    if let (Some(dst), Some(src)) = (req.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let body = channel::action(
        adb, serial, &req.to_string(),
        Budget { end: std::time::Instant::now() + std::time::Duration::from_secs(8), ..Budget::default() },
    )?;
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("动作响应不是 JSON: {e}"))?;
    let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
    let detail = if ok {
        v.get("via").and_then(|x| x.as_str()).unwrap_or("?").to_string()
    } else {
        v.get("error").and_then(|x| x.as_str()).unwrap_or("unknown").to_string()
    };
    Ok(ActReply { ok, detail })
}

/// 校验一段字节是不是 PNG（按文件头魔数判断）。
///
/// 抽成独立函数是为了能脱离设备单测：合法头通过，缺字节或魔数不对都拒绝。
fn validate_png(data: &[u8]) -> Result<(), String> {
    const MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if data.len() < MAGIC.len() {
        return Err(format!(
            "截图数据为空或过短（{} 字节），不是有效的 PNG",
            data.len()
        ));
    }
    if data[..MAGIC.len()] != MAGIC {
        return Err("截图数据不是 PNG 格式（文件头魔数不匹配）".to_string());
    }
    Ok(())
}

/// 抓一张设备截图，返回**原始 PNG 字节**（供多模态模型请求直接当图片发出）。
///
/// 注意：全程只走字节，绝不做 UTF-8 转换——Windows 上 `adb exec-out` 吐的是
/// 原始二进制，任何 String 中转都会把 0x0A/0x0D 之类改坏。已有实测：
/// `adb exec-out screencap -p > file.png` 可直接得到合法 PNG。
pub fn screenshot(adb: &str, serial: &str, budget: Budget) -> Result<Vec<u8>, String> {
    let buf = budget.output(crate::host::background(adb).args(["-s", serial, "exec-out", "screencap", "-p"]))?;
    validate_png(&buf)?;
    Ok(buf)
}

/// 起一条常驻 logcat 监听。幂等：同一 serial 重复调用不会起第二条。
pub fn start_watch(hub: Arc<UiHub>, adb: String, serial: String) {
    {
        let mut g = match hub.stops.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if g.contains_key(&serial) {
            return; // 已在监听
        }
        g.insert(serial.clone(), Arc::new(AtomicBool::new(false)));
    }
    let stop = hub
        .stops
        .lock()
        .ok()
        .and_then(|g| g.get(&serial).cloned())
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

    std::thread::spawn(move || {
        // -T 1 只读新日志，避免启动时把历史全灌进来
        let child = crate::host::background(&adb)
            .args([
                "-s", &serial, "logcat", "-v", "brief", "-T", "1", "-s", LOG_TAG,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child: Child = match child {
            Ok(c) => c,
            Err(_) => {
                if let Ok(mut g) = hub.stops.lock() {
                    if g.get(&serial).is_some_and(|current| Arc::ptr_eq(current, &stop)) {
                        g.remove(&serial);
                    }
                }
                return;
            }
        };

        if let Some(out) = child.stdout.take() {
            let _service = crate::host::Service::own(child);
            let reader = BufReader::new(out);
            for line in reader.lines() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let line = match line {
                    Ok(l) => l,
                    Err(_) => break,
                };
                if let Some((seq, ms, json)) = parse_snap_line(&line) {
                    if let Some(snap) = decode_snapshot(&serial, seq, ms, &json) {
                        if let Ok(mut g) = hub.latest.lock() {
                            g.insert(serial.clone(), snap);
                        }
                        hub.updates.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        if let Ok(mut g) = hub.stops.lock() {
            if g.get(&serial).is_some_and(|current| Arc::ptr_eq(current, &stop)) {
                g.remove(&serial);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 慢响应按总时间截止且分段到达的正常响应可读() {
        use std::io::Write;
        use std::time::{Duration, Instant};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            for ms in [150, 300] {
                let (mut s, _) = listener.accept().unwrap();
                s.write_all(&2u32.to_be_bytes()).unwrap();
                std::thread::sleep(Duration::from_millis(ms));
                let _ = s.write_all(b"ok");
            }
        });
        let connect = || std::net::TcpStream::connect(("127.0.0.1",port)).unwrap();
        assert_eq!(socket_roundtrip(connect(), CMD_GET_TREE, None, Budget::default()).unwrap(), "ok");
        let t = Instant::now();
        let e = socket_roundtrip(connect(), CMD_GET_TREE, None, Budget::default().cap(80)).unwrap_err();
        assert!(e.contains("超时") && t.elapsed() < Duration::from_millis(270), "{e}");
        worker.join().unwrap();
    }

    #[test]
    fn 设备子进程读满管道也可取消和按时回收() {
        use std::time::{Duration, Instant};
        let mut cmd = crate::host::background("node");
        cmd.args(["-e", "process.stdout.write('a'.repeat(131072));process.stderr.write('b'.repeat(131072))"]);
        assert_eq!(Budget::default().output(&mut cmd).unwrap().len(), 131072);
        let mut slow = crate::host::background("node");
        slow.args(["-e", "setTimeout(()=>{},10000)"]);
        let t = Instant::now();
        assert!(Budget::default().cap(120).output(&mut slow).unwrap_err().contains("超时"));
        let cancel = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            assert!(Budget::new(&cancel).output(&mut slow).unwrap_err().contains("取消"));
        });
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn parses_brief_line() {
        let line = r#"I/QGENIE_TREE( 8168): SNAP 5 56.9ms nodes=2 {"ok":true,"nodes":[{"c":"TextView","t":"WLAN","b":[0,0,10,10],"clk":true}]}"#;
        let (seq, ms, json) = parse_snap_line(line).expect("should parse");
        assert_eq!(seq, 5);
        assert!((ms - 56.9).abs() < 0.01);
        let snap = decode_snapshot("emulator-5554", seq, ms, &json).expect("decode");
        assert_eq!(snap.nodes.len(), 1);
        assert_eq!(snap.nodes[0].t, "WLAN");
        assert!(snap.nodes[0].clk);
        assert_eq!(snap.nodes[0].center(), (5, 5));
    }

    #[test]
    fn ignores_other_lines() {
        assert!(parse_snap_line("I/QGENIE_TREE( 1): connected").is_none());
        assert!(parse_snap_line("random log").is_none());
    }

    #[test]
    fn ignores_truncated_json() {
        let line = r#"I/QGENIE_TREE( 1): SNAP 2 10.0ms nodes=1 {"ok":true,"nodes":[{"c":"X""#;
        assert!(parse_snap_line(line).is_none());
    }

    /// PNG 魔数校验：合法头通过，错误魔数/空数据被拒（不需要设备）
    #[test]
    fn validates_png_magic() {
        let good = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        // 合法魔数（后面随便带点数据也应通过，只看头 8 字节）
        let mut ok = good.to_vec();
        ok.extend_from_slice(&[0, 1, 2, 3]);
        assert!(validate_png(&ok).is_ok());

        // 错误魔数：把首字节改掉
        let mut bad = good;
        bad[0] = 0x00;
        assert!(validate_png(&bad).is_err());

        // 空数据被拒
        assert!(validate_png(&[]).is_err());
    }

    fn mk(t: &str, b: [i32; 4], clk: bool) -> UiNode {
        UiNode {
            c: "View".into(),
            t: t.into(),
            d: String::new(),
            id: String::new(),
            b,
            clk,
            scr: false,
            edt: false,
            pwd:false, long:false, progress:None,
            chk: None,
            dis: false,
        }
    }

    fn snap(nodes: Vec<UiNode>) -> UiSnapshot {
        UiSnapshot {
            serial: "s".into(),
            seq: 1,
            build_ms: 1.0,
            cache_age_ms: None,
            at_ms: 0,
            nodes,
            visited: 0,
            truncated: false,
            stale: false,
        }
    }

    #[test]
    fn clickable_node_is_used_directly() {
        let s = snap(vec![mk("WLAN", [0, 0, 100, 50], true)]);
        let hit = s.find_target("WLAN").expect("found");
        assert!(!hit.via_ancestor);
        assert_eq!(hit.target.center(), (50, 25));
    }

    /// 真实场景：文本节点 clickable=false，可点的是它的父容器
    #[test]
    fn falls_back_to_clickable_ancestor() {
        let s = snap(vec![
            mk("", [0, 0, 1080, 2400], false),      // 根布局，大但不可点
            mk("", [0, 700, 1080, 900], true),      // 可点的行容器
            mk("WLAN", [100, 750, 500, 800], false), // 命中的文字
        ]);
        let hit = s.find_target("WLAN").expect("found");
        assert!(hit.via_ancestor);
        assert_eq!(hit.target.b, [0, 700, 1080, 900]);
        assert_eq!(hit.target.center(), (540, 800));
    }

    /// 有多个可点祖先时，选面积最小的（最贴近目标的）
    #[test]
    fn picks_closest_clickable_ancestor() {
        let s = snap(vec![
            mk("", [0, 0, 1080, 2400], true),   // 巨大的可点根，不该选
            mk("", [0, 700, 1080, 900], true),  // 紧贴的容器，应选这个
            mk("WLAN", [100, 750, 500, 800], false),
        ]);
        let hit = s.find_target("WLAN").expect("found");
        assert_eq!(hit.target.b, [0, 700, 1080, 900]);
    }

    /// 没有可点祖先时，退回命中节点本身（宁可点不准也别不返回）
    #[test]
    fn no_clickable_ancestor_returns_match() {
        let s = snap(vec![mk("纯文本", [10, 10, 50, 50], false)]);
        let hit = s.find_target("纯文本").expect("found");
        assert!(!hit.via_ancestor);
        assert_eq!(hit.target.b, [10, 10, 50, 50]);
    }

    #[test]
    fn uiautomator兜底能解析控件与转义文本() {
        let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy rotation="0">
  <node index="0" text="" resource-id="" class="android.widget.FrameLayout" content-desc="" clickable="false" enabled="true" scrollable="false" bounds="[0,0][720,1280]">
    <node index="1" text="DeepSeek &amp; B站" resource-id="tv.danmaku.bili:id/title" class="android.widget.TextView" content-desc="" clickable="true" enabled="true" scrollable="false" bounds="[20,200][700,280]" />
    <node index="2" text="" resource-id="tv.danmaku.bili:id/search" class="android.widget.EditText" content-desc="搜索视频" clickable="true" enabled="true" scrollable="false" bounds="[40,60][680,140]" />
    <node index="3" text="零面积隐藏项" resource-id="" class="android.widget.TextView" content-desc="" clickable="false" enabled="true" scrollable="false" bounds="[0,0][0,0]" />
  </node>
</hierarchy>"#;
        let nodes = parse_uiautomator_xml(xml);
        assert_eq!(nodes.len(), 2, "无语义根和零面积节点应被过滤");
        assert_eq!(nodes[0].t, "DeepSeek & B站");
        assert_eq!(nodes[0].c, "TextView");
        assert_eq!(nodes[0].b, [20, 200, 700, 280]);
        assert!(nodes[0].clk);
        assert_eq!(nodes[1].d, "搜索视频");
        assert!(nodes[1].edt);
    }
}
