//! 搜索只负责发现网页。网络、空结果和页面结构变化分别返回给调用者。
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod sources;
use sources::Engine;
use std::sync::Mutex;
use std::collections::{HashMap, VecDeque};
use sha2::{Sha256, Digest};

const ENGINES: [Engine; 3] = [Engine::Bing, Engine::Baidu, Engine::Duck];
const TTL: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct Results {
    pub hits: Vec<SearchHit>,
    pub source: String,
    pub cached: bool,
    pub attempts: Vec<String>,
}

#[derive(Default)]
struct Memory {
    entries: VecDeque<([u8;32], Instant, Results)>,
    cooldown: HashMap<([u8;32], Engine), Instant>,
}
static MEMORY: std::sync::LazyLock<Mutex<Memory>> = std::sync::LazyLock::new(Default::default);

/// 一条搜索结果。
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

impl SearchHit {
    fn to_line(&self, idx: usize) -> String {
        format!("{idx}. {} — {}\n   {}", self.title.trim(), self.url.trim(), self.snippet.trim())
    }
}

pub fn search(query: &str, timeout: u64, cancel: &AtomicBool) -> Result<Results, String> {
    let end = Instant::now() + Duration::from_secs(timeout.min(15));
    let route = crate::http::web_route();
    let key = Sha256::digest(serde_json::to_vec(&route).unwrap()).into();
    let run=|q:&str| lookup(&MEMORY,key,q,end,cancel,|engine,left|{
        let page=crate::http::get(engine.url(q)?,None,left,cancel,route.clone())?;
        Ok(page.body)
    });
    let initial=run(query);
    let Err(reason)=&initial else {return initial};
    if cancel.load(Ordering::Relaxed) || end.saturating_duration_since(Instant::now())<Duration::from_secs(1) {return initial;}
    if reason.contains("未找到相关条目") || reason.contains("没有匹配结果") {
        if let Some(short)=short_query(query) {
            if let Ok(mut page)=run(&short) {
                page.source.push_str(&format!(" · 精简查询「{short}」"));
                page.attempts.insert(0,reason.clone());
                return Ok(page);
            }
        }
        return Err(format!("{reason}。换用项目名和两三个关键词，或直接读取已知来源。"));
    }
    if reason.contains("超时") || reason.contains("暂停请求") || reason.contains("连接失败") {
        return Err(format!("{reason}。请换可访问的公开来源，不必检查手机网络。"));
    }
    initial
}

fn short_query(query:&str)->Option<String> {
    let words=query.split_whitespace().collect::<Vec<_>>();
    if words.len()<5 || query.contains(['"',':','|']) || words.iter().any(|s|s.starts_with('-')) {return None;}
    Some(words[..4].join(" "))
}

// 只缓存公开搜索的有效条目。锁不跨越网络访问，缓存键不保留明文搜索词或代理凭据。
fn lookup(
    memory: &Mutex<Memory>, route: [u8;32], query: &str, end: Instant, cancel: &AtomicBool,
    mut fetch: impl FnMut(Engine, Duration) -> Result<String,String>,
) -> Result<Results,String> {
    if query.trim().is_empty() || query.len() > 2048 {
        return Err("搜索词不能为空或超过 2048 字节".into());
    }
    if cancel.load(Ordering::Relaxed) { return Err("已取消".into()); }
    let key: [u8;32] = Sha256::new().chain_update(route).chain_update(query.as_bytes()).finalize().into();
    {
        let mut cache = memory.lock().unwrap();
        cache.entries.retain(|(_,t,_)| t.elapsed() < TTL);
        cache.cooldown.retain(|_,until| *until > Instant::now());
        if let Some((_,_,saved)) = cache.entries.iter().find(|(k,_,_)| *k == key) {
            let mut result = saved.clone();
            result.cached = true;
            result.attempts.clear();
            return Ok(result);
        }
    }

    let mut engines = ENGINES;
    if !query.chars().any(sources::han) { engines.swap(1,2); }
    let mut attempts = Vec::new();
    for engine in engines {
        if cancel.load(Ordering::Relaxed) { return Err("已取消".into()); }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() { attempts.push("搜索总时限已到".into()); break; }
        let name = engine.name();
        if memory.lock().unwrap().cooldown.get(&(route,engine)).is_some_and(|t|*t > Instant::now()) {
            attempts.push(format!("{name} 暂停请求"));
            continue;
        }
        let page = fetch(engine, left.min(Duration::from_secs(5)));
        if cancel.load(Ordering::Relaxed) { return Err("已取消".into()); }
        let (reason, cool) = match page {
            Err(e) => (e, true),
            Ok(html) => {
                let hits = engine.parse(&html, 16);
                if hits.is_empty() {
                    let (reason, pause) = empty_reason(&html);
                    (reason.to_string(), pause)
                } else {
                    let hits = filter_relevant(query,hits);
                    if !hits.is_empty() {
                        let result = Results { hits, source:name.into(), cached:false, attempts };
                        let mut cache = memory.lock().unwrap();
                        cache.cooldown.remove(&(route,engine));
                        let size: usize = result.hits.iter().map(|h|h.title.len()+h.url.len()+h.snippet.len()).sum();
                        if size <= 64 * 1024 {
                            if cache.entries.len() >= 32 { cache.entries.pop_front(); }
                            cache.entries.push_back((key,Instant::now(),result.clone()));
                        }
                        return Ok(result);
                    }
                    ("未找到相关条目".into(),false)
                }
            }
        };
        if cool {
            memory.lock().unwrap().cooldown.insert((route,engine), Instant::now()+Duration::from_secs(60));
        }
        attempts.push(format!("{name} {reason}"));
    }
    Err(attempts.join("；"))
}

pub(crate) fn challenge(html: &str) -> bool {
    ["captcha-container", "verify you are human", "请完成验证", "验证你是真人", "百度安全验证", "anomaly-modal", "b_captcha"]
        .iter().any(|mark|html.contains(mark))
}

fn empty_reason(html: &str) -> (&'static str, bool) {
    if challenge(html) {
        ("搜索引擎要求验证，未获得结果", true)
    } else if ["class=\"b_no\"", "没有找到相关结果", "There are no results for", "result--no-result"]
        .iter().any(|s| html.contains(s)) {
        ("没有匹配结果，可换用更具体的关键词", false)
    } else {
        ("搜索页未识别到结果结构，不能据此认定没有相关资料", true)
    }
}

// 先按主题相关性排序，保留引擎对同分条目的顺序。
fn filter_relevant(query: &str, hits: Vec<SearchHit>) -> Vec<SearchHit> {
    let terms = sources::terms(query);
    let mut scored = Vec::new();
    for hit in hits {
        // 排序只看前段，保留交付给模型的完整标题、链接和摘要。
        let title = sources::terms(&hit.title.chars().take(512).collect::<String>());
        let snippet = sources::terms(&hit.snippet.chars().take(2048).collect::<String>());
        let count = terms.intersection(&title).count();
        let matched = count + terms.difference(&title).filter(|t|snippet.contains(*t)).count();
        let relevant = if terms.is_empty() {
            hit.title.to_lowercase().contains(&query.to_lowercase())
        } else {
            matched >= terms.len().div_ceil(4).min(4)
        };
        if relevant {
            scored.push((matched + count, hit));
        }
    }
    scored.sort_by_key(|(score,_)| std::cmp::Reverse(*score));
    scored.into_iter().take(5).map(|(_,h)|h).collect()
}

#[cfg(test)]
fn parse_html(html: &str, limit: usize) -> Vec<SearchHit> {
    Engine::Bing.parse(html, limit)
}

/// 把一串结果压成给模型看的文本。空结果返回 None，让调用方走「没搜到」分支。
pub fn render_hits(hits: &[SearchHit]) -> Option<String> {
    if hits.is_empty() {
        return None;
    }
    let mut out = String::new();
    for (i, h) in hits.iter().enumerate() {
        out.push_str(&h.to_line(i + 1));
        out.push('\n');
    }
    Some(out.trim_end().to_string())
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bing 的真实结构（简化）：li.b_algo > h2 > a，后面跟一个 <p> 摘要
    const SAMPLE: &str = r#"
<ol id="b_results">
<li class="b_algo"><div><h2><a href="https://example.com/a" target="_blank">第一个<b>结果</b></a></h2>
<div class="b_caption"><p>这是第一个结果的摘要，含 &amp; 实体。</p></div></div></li>
<li class="b_algo"><div><h2><a href="https://example.com/b" target="_blank">第二个结果</a></h2>
<div class="b_caption"><p>第二个结果的摘要。</p></div></div></li>
</ol>
"#;

    const BAIDU: &str = r#"<div id="content_left"><div class="result c-container" mu="https://example.net/dict">
        <h3><a href="https://www.baidu.com/link?url=abc">英语词典</a></h3>
        <div class="c-abstract">开放词库</div></div></div>"#;
    const DUCK: &str = r#"<div class="result result--ad"><a class="result__a" href="https://ad.test/">广告</a></div>
        <div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.net%2Fdictionary">Dictionary</a>
        <a class="result__snippet">English words</a></div>"#;

    #[test]
    fn alternate_engines_extract_original_urls() {
        let baidu = Engine::Baidu.parse(BAIDU,5);
        assert_eq!(baidu[0].url, "https://example.net/dict");
        assert_eq!(baidu[0].snippet, "开放词库");
        let duck = Engine::Duck.parse(DUCK,5);
        assert_eq!(duck.len(),1);
        assert_eq!(duck[0].url,"https://example.net/dictionary");
        assert_eq!(duck[0].snippet,"English words");
        assert_eq!(Engine::Baidu.url("测试 ?").unwrap().query_pairs().next().unwrap().0,"wd");
        let html = r#"<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9h">测试</a></h2></li>
            <li class="b_algo"><h2><a href="https://example.com/a#title">重复</a></h2></li>"#;
        let hits = Engine::Bing.parse(html,5);
        assert_eq!(hits.len(),1);
        assert_eq!(hits[0].title,"测试");
        assert_eq!(hits[0].url,"https://example.com/a");
    }

    #[test]
    fn irrelevant_fallback_cache_expiry_and_route_isolation() {
        let memory = Mutex::new(Memory::default());
        let cancel = AtomicBool::new(false);
        let end = Instant::now()+Duration::from_secs(15);
        let mut calls = Vec::new();
        let result = lookup(&memory,[0;32],"英语词典",end,&cancel,|source,duration|{
            calls.push(source);
            assert!(duration<=Duration::from_secs(5));
            Ok(if source == Engine::Bing { SAMPLE } else { BAIDU }.into())
        }).unwrap();
        assert_eq!(calls,[Engine::Bing,Engine::Baidu]);
        assert_eq!(result.source,"百度");
        assert_eq!(result.attempts.len(),1);
        assert!(lookup(&memory,[0;32],"英语词典",end,&cancel,|_,_|panic!()).unwrap().cached);
        assert!(!lookup(&memory,[1;32],"英语词典",end,&cancel,|_,_|Ok(BAIDU.into())).unwrap().cached);
        memory.lock().unwrap().entries[0].1 -= TTL;
        assert!(!lookup(&memory,[0;32],"英语词典",end,&cancel,|_,_|Ok(BAIDU.into())).unwrap().cached);
        cancel.store(true,Ordering::Relaxed);
        assert!(lookup(&memory,[0;32],"英语词典",end,&cancel,|_,_|panic!()).is_err());
    }

    #[test]
    fn blocked_provider_cools_down_and_cancellation_stops_fallback() {
        let memory = Mutex::new(Memory::default());
        let cancel = AtomicBool::new(false);
        let end = Instant::now()+Duration::from_secs(15);
        let mut called = Vec::new();
        for word in ["dictionary","English words"] {
            lookup(&memory,[0;32],word,end,&cancel,|source,_|{
                called.push(source);
                Ok(if source == Engine::Bing {"b_captcha"} else {DUCK}.into())
            }).unwrap();
        }
        assert_eq!(called,[Engine::Bing,Engine::Duck,Engine::Duck]);
        assert!(lookup(&memory,[1;32],"x",Instant::now(),&cancel,|_,_|panic!()).is_err());
        let error = lookup(&memory,[1;32],"x",end,&cancel,|_,_|{
            cancel.store(true,Ordering::Relaxed);
            Err("timeout".into())
        }).unwrap_err();
        assert_eq!(error,"已取消");
    }

    #[test]
    fn simplify_only_unstructured_long_queries(){
        assert_eq!(short_query("GitHub 开源 英语 词库 音标 例句").unwrap(),"GitHub 开源 英语 词库");
        for q in ["one two", "site:test a b c d", "a b c d -e"] {assert!(short_query(q).is_none());}
    }

    #[test]
    fn unicode_and_isolated_snippets() {
        for pad in 0..4 {
            let html = format!(r#"<li class="b_algo"><h2><a href="https://a.test">中文</a></h2></li>
                <li class="extra b_algo"><h2><a href="https://b.test">第二</a></h2><p>{}{}</p></li>"#,
                " ".repeat(pad), "中文🌍".repeat(800));
            let hits = parse_html(&html, 5);
            assert_eq!(hits.len(), 2);
            assert!(hits[0].snippet.is_empty());
            assert_eq!(hits[1].snippet, "中文🌍".repeat(800));
        }
        assert!(empty_reason("b_captcha").0.contains("验证"));
        assert!(empty_reason("<html>").0.contains("结构"));
    }

    #[test]
    fn parses_title_url_and_snippet() {
        let hits = parse_html(SAMPLE, 5);
        assert_eq!(hits.len(), 2, "应当解析出两条：{hits:?}");
        assert_eq!(hits[0].title, "第一个结果");
        assert_eq!(hits[0].url, "https://example.com/a");
        assert!(hits[0].snippet.contains("第一个结果的摘要"), "摘要没取到：{:?}", hits[0]);
        // 实体要解开
        assert!(hits[0].snippet.contains('&'), "&amp; 应当还原成 &：{}", hits[0].snippet);
        assert_eq!(hits[1].url, "https://example.com/b");
        assert_eq!(hits[1].snippet, "第二个结果的摘要。");
    }

    #[test]
    fn respects_limit() {
        let hits = parse_html(SAMPLE, 1);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn empty_html_yields_nothing() {
        assert!(parse_html("", 5).is_empty());
        assert!(parse_html("<html><body>no results</body></html>", 5).is_empty());
    }

    #[test]
    fn skips_non_http_links() {
        // Bing 会混进 javascript: 之类的空壳，不能当结果
        let html = r#"<li class="b_algo"><h2><a href="javascript:void(0)">垃圾</a></h2></li>
                      <li class="b_algo"><h2><a href="https://real.example">真结果</a></h2><p>摘要</p></li>"#;
        let hits = parse_html(html, 5);
        assert_eq!(hits.len(), 1, "非 http 链接应当被丢：{hits:?}");
        assert_eq!(hits[0].url, "https://real.example/");
    }

    #[test]
    fn hit_without_snippet_still_usable() {
        // 有些结果没有 <p>，标题和链接仍然有价值
        let html = r#"<li class="b_algo"><h2><a href="https://only-title.example">只有标题</a></h2></li>"#;
        let hits = parse_html(html, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "只有标题");
        assert_eq!(hits[0].snippet, "");
    }

    #[test]
    fn render_returns_none_for_empty() {
        assert_eq!(render_hits(&[]), None);
    }

    #[test]
    fn render_numbers_each_hit() {
        let hits = vec![
            SearchHit { title: "A".into(), url: "https://a".into(), snippet: "sa".into() },
            SearchHit { title: "B".into(), url: "https://b".into(), snippet: "sb".into() },
        ];
        let out = render_hits(&hits).expect("应当有内容");
        assert!(out.contains("1. A"));
        assert!(out.contains("2. B"));
    }

    #[test]
    fn preserves_long_links() {
        let url=format!("https://example.org/{}", "a".repeat(260));
        let hit=SearchHit{title:"test".into(),url:url.clone(),snippet:"".into()};
        assert!(hit.to_line(1).contains(&url));
    }

    #[test]
    fn filter_drops_unrelated_hits() {
        // 实测踩到：查「最新科技新闻」返回「比亚迪E6」「标准电阻E6」，全是无关的
        let hits = vec![
            SearchHit { title: "比亚迪E6_百度百科".into(), url: "https://a".into(), snippet: "电动车".into() },
            SearchHit { title: "最新科技新闻汇总".into(), url: "https://b".into(), snippet: "AI 芯片".into() },
        ];
        let kept = filter_relevant("最新科技新闻", hits);
        assert_eq!(kept.len(), 1, "无关条目应当被过滤");
        assert!(kept[0].title.contains("科技新闻"));
    }

    #[test]
    fn unrelated_results_require_another_source() {
        let hits = vec![
            SearchHit { title: "完全无关的东西".into(), url: "https://a".into(), snippet: "".into() },
        ];
        let kept = filter_relevant("最新科技新闻", hits);
        assert!(kept.is_empty());
    }

    #[test]
    fn filter_keeps_all_when_query_matches() {
        let hits = vec![
            SearchHit { title: "Rust 教程".into(), url: "https://a".into(), snippet: "入门".into() },
            SearchHit { title: "Rust 语言".into(), url: "https://b".into(), snippet: "官方".into() },
        ];
        assert_eq!(filter_relevant("Rust", hits).len(), 2, "都相关就该都留下");
    }

    #[test]
    fn filter_is_loose_enough_for_partial_match() {
        // 只要标题里出现了查询词的任意 2 字片段就保留，宁可多留也不要全杀
        let hits = vec![SearchHit {
            title: "今天科技圈发生了什么".into(),
            url: "https://a".into(),
            snippet: "".into(),
        }];
        assert_eq!(filter_relevant("科技新闻", hits).len(), 1, "含「科技」应当保留");
    }

    #[test]
    fn invalid_query_stops_before_network() {
        // 不发网络请求，直接短路
        assert!(search("", 5, &AtomicBool::new(false)).is_err());
        assert!(search(&"词".repeat(1024), 5, &AtomicBool::new(false)).is_err());
    }


}
