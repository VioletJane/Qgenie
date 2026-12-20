//! 普通时间线只存固定标签和数量。调试原文仅存在显式开启的本地会话中。
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub(super) struct Step {
    pub visible: usize,
    pub clickable: usize,
    pub image: bool,
    pub action: String,
    pub result: String,
    pub first: usize,
    pub count: usize,
}

pub(super) struct Session {
    generation: u64,
    records: VecDeque<(u64, Capture)>,
}

pub(super) struct Capture {
    generation: u64,
    model: String,
    remaining: usize,
    requests: Vec<Value>,
    clipped: bool,
}

fn public_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, hidden)) = rest.split_once("<think>") {
        out.push_str(before);
        let Some((_, tail)) = hidden.split_once("</think>") else {
            return out;
        };
        rest = tail;
    }
    out.push_str(rest);
    out
}

impl Capture {
    pub fn feedback(&mut self, step: usize, text: &str) {
        if self.clipped {
            return;
        }
        if let Some(row) = self.requests.last_mut().filter(|r| r["step"] == step) {
            let text = public_text(text);
            let size = text.len() + 16;
            if size > self.remaining {
                self.clipped = true;
                return;
            }
            row["result"] = json!(text);
            self.remaining -= size;
        }
    }

    pub fn request(
        &mut self,
        step: usize,
        cap: u32,
        messages: &[Value],
        reply: &Result<Completion, String>,
    ) {
        if self.clipped {
            return;
        }
        // 只选取对话文字。图片、传输头、模型配置、思考字段和服务端错误原文不进入调试缓存。
        let input: Vec<_> = messages
            .iter()
            .map(|m| {
                let content = &m["content"];
                let text = if let Some(items) = content.as_array() {
                    items
                        .iter()
                        .map(|part| part["text"].as_str().unwrap_or("[已附图，未保存图片]"))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    content.as_str().unwrap_or("").to_string()
                };
                json!({"role":m["role"],"text":public_text(&text)})
            })
            .collect();
        let mut row = json!({"step":step,"cap":cap,"input":input});
        match reply {
            Ok(resp) => row["output"] = json!(public_text(&resp.text)),
            Err(e) => row["error"] = json!(crate::token_trace::category(e)),
        }
        let size = row.to_string().len();
        if size > self.remaining {
            self.clipped = true;
            return;
        }
        self.remaining -= size;
        self.requests.push(row);
    }
}

impl Arbiter {
    pub fn clear_debug(&self, id: Option<&str>) {
        let mut st = self.state.lock().unwrap();
        if let Some(id) = id {
            st.debug.remove(id);
        } else {
            st.debug.clear();
        }
    }

    pub fn debug_view(
        &self,
        id: &str,
        enabled: Option<bool>,
        entry: Option<u64>,
    ) -> Result<Value, String> {
        let mut st = self.state.lock().unwrap();
        if let Some(on) = enabled {
            if on {
                st.debug.entry(id.to_string()).or_insert_with(|| Session {
                    generation: self.next_lease_id.fetch_add(1, Ordering::Relaxed),
                    records: VecDeque::new(),
                });
            } else {
                st.debug.remove(id);
            }
        }
        let Some(session) = st.debug.get(id) else {
            return Ok(json!({"enabled":false,"ids":[]}));
        };
        if let Some(key) = entry {
            let (_, record) = session
                .records
                .iter()
                .find(|(k, _)| *k == key)
                .ok_or("调试记录已清除或过期")?;
            return Ok(
                json!({"enabled":true,"model":record.model,"requests":record.requests,"clipped":record.clipped}),
            );
        }
        Ok(
            json!({"enabled":true,"ids":session.records.iter().map(|(key,_)|*key).collect::<Vec<_>>()}),
        )
    }

    pub(super) fn start_capture(&self, id: &str, model: &str) -> Option<Capture> {
        let st = self.state.lock().unwrap();
        let session = st.debug.get(id)?;
        Some(Capture {
            generation: session.generation,
            model: model.into(),
            remaining: 512 * 1024,
            requests: vec![],
            clipped: false,
        })
    }
}

impl Session {
    pub fn save(&mut self, key: u64, capture: Capture) {
        if self.generation != capture.generation
            || (capture.requests.is_empty() && !capture.clipped)
        {
            return;
        }
        self.records.push_front((key, capture));
        self.records.truncate(10);
    }
    pub fn evict(&mut self, key: u64) {
        self.records.retain(|(k, _)| *k != key);
    }
}
