use super::{normalize_ws, SearchHit};
use crate::http::address;
use reqwest::Url;
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Engine { Bing, Baidu, Duck }

impl Engine {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Bing => "Bing",
            Self::Baidu => "百度",
            Self::Duck => "DuckDuckGo",
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Bing => "https://www.bing.com/search",
            Self::Baidu => "https://www.baidu.com/s",
            Self::Duck => "https://html.duckduckgo.com/html/",
        }
    }

    pub(super) fn url(self, query: &str) -> Result<Url,String> {
        let mut url = address(self.endpoint())?;
        url.query_pairs_mut().append_pair(if self == Self::Baidu { "wd" } else { "q" }, query);
        if self == Self::Bing {
            url.query_pairs_mut().append_pair("setlang","zh-CN").append_pair("cc","CN");
        }
        Ok(url)
    }

    pub(super) fn parse(self, html: &str, limit: usize) -> Vec<SearchHit> {
        let (row, anchor, summary) = match self {
            Self::Bing => ("li.b_algo", "h2 a[href]", "p"),
            Self::Baidu => ("#content_left .result, #content_left .result-op, #content_left .c-container",
                "h3 a[href]", ".c-abstract, .c-line-clamp3, [class*=content-right], [class*=abstract], p"),
            Self::Duck => (".result:not(.result--ad)", "a.result__a[href]", ".result__snippet"),
        };
        let doc = dom_query::Document::from(html);
        let mut hits = Vec::new();
        let mut seen = HashSet::new();
        for item in doc.select(row).iter() {
            if hits.len() == limit { break; }
            let link = item.select_single(anchor);
            let Some(href) = link.attr("href") else { continue };
            let preferred = item.attr("mu").filter(|_|self == Self::Baidu);
            let Some(url) = preferred.as_deref().and_then(clean_url).or_else(||clean_url(&href)) else { continue };
            let title = normalize_ws(&link.text());
            if title.is_empty() || !seen.insert(url.clone()) { continue; }
            let snippet = normalize_ws(&item.select_single(summary).text());
            hits.push(SearchHit { title, url, snippet });
        }
        hits
    }
}

fn clean_url(raw: &str) -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let mut url = if raw.starts_with("//") { address(&format!("https:{raw}")).ok()? }
        else if raw.starts_with("/l/?") { address(&format!("https://duckduckgo.com{raw}")).ok()? }
        else { address(raw).ok()? };
    let param = |key: &str| url.query_pairs().find(|(k,_)| k == key).map(|(_,v)|v.into_owned());
    let target = match (url.host_str()?,url.path()) {
        ("duckduckgo.com" | "html.duckduckgo.com", "/l/") => Some(param("uddg")?),
        ("www.bing.com" | "bing.com", "/ck/a") => {
            let value = param("u")?;
            let bytes = URL_SAFE_NO_PAD.decode(value.strip_prefix("a1")?.trim_end_matches('=')).ok()?;
            Some(String::from_utf8(bytes).ok()?)
        }
        _ => None,
    };
    if let Some(dest) = target { url = address(&dest).ok()?; }
    url.set_fragment(None);
    Some(url.to_string())
}

pub(super) fn han(c: char) -> bool {
    matches!(c, '㐀'..='鿿')
}

// 中文按相邻二字，其他语言按词。避免英语仅命中两个字母就被误判为相关。
pub(super) fn terms(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for word in text.split(|c: char| !c.is_alphanumeric() || han(c)) {
        let w = word.to_lowercase();
        if !matches!(w.as_str(), ""|"a"|"an"|"in"|"of"|"the"|"and"|"to"|"for"|"is"|"on"|"site"|"https"|"www"|"com") {
            out.insert(w);
        }
    }
    for part in text.split(|c| !han(c)).filter(|s| !s.is_empty()) {
        let mut chars = part.chars();
        let mut prev = chars.next().unwrap();
        if chars.as_str().is_empty() { out.insert(part.to_owned()); }
        for c in chars {
            let term = format!("{prev}{c}");
            if !matches!(term.as_str(), "最新"|"什么"|"时候"|"如何"|"怎么"|"是否") {
                out.insert(term);
            }
            prev = c;
        }
    }
    out
}
