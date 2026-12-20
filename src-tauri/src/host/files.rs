use super::*;
use serde_json::{json, Value};
use std::io::Write;

pub fn specs() -> Vec<Value> {
    let spec = |name: &str, desc: &str, fields: Value, required: &[&str]| json!({"type":"function","function":{"name":name,"description":desc,"parameters":{"type":"object","properties":fields,"additionalProperties":false,"required":required}}});
    let path = json!({"type":"string","description":"工作区相对路径"});
    let text = json!({"type":"string"});
    let offset = json!({"type":"integer","minimum":0,"maximum":100000});
    vec![
        spec(
            "list_files",
            "列出工作区目录，默认根目录，每页 60 项",
            json!({"path":path,"offset":offset}),
            &[],
        ),
        spec(
            "search_files",
            "在工作区文件或目录内递归查找字面文本，每页 30 条",
            json!({"path":path,"query":text,"offset":offset}),
            &["query"],
        ),
        spec(
            "write_file",
            "新建工作区 UTF-8 文本，拒绝覆盖",
            json!({"path":path,"content":text}),
            &["path", "content"],
        ),
        spec(
            "edit_file",
            "精确替换工作区文件中唯一原文。new 为空可删除片段",
            json!({"path":path,"old":text,"new":text}),
            &["path", "old", "new"],
        ),
    ]
}
fn link(m: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    m.file_type().is_symlink()
}
pub(crate) fn checked(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut p = root.to_path_buf();
    for c in Path::new(rel).components() {
        let std::path::Component::Normal(seg) = c else {
            return Err("仅允许工作区相对路径".into());
        };
        let name = seg.to_string_lossy();
        let stem = name
            .split('.')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        if name.ends_with([' ', '.'])
            || name.contains([':', '*', '?', '"', '<', '>', '|'])
            || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4)
        {
            return Err("不支持此文件名".into());
        }
        p.push(seg);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if link(&m) => return Err("工作区不允许跨链接访问".into()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(p)
}
fn entries(p: &Path) -> Result<Vec<PathBuf>, String> {
    let mut list = std::fs::read_dir(p)
        .map_err(|e| e.to_string())?
        .flatten()
        .take(5001)
        .filter_map(|e| {
            let path = e.path();
            let m = std::fs::symlink_metadata(&path).ok()?;
            (!link(&m) && (m.is_file() || m.is_dir())).then_some(path)
        })
        .collect::<Vec<_>>();
    if list.len() > 5000 {
        return Err("目录过大，请缩小范围".into());
    }
    list.sort();
    Ok(list)
}
fn store(p: &Path, bytes: &[u8], old: Option<&str>) -> Result<String, String> {
    if bytes.len() > 1024 * 1024 || bytes.contains(&0) {
        return Err("只允许 1 MiB 以内的文本".into());
    }
    let dir = p.parent().ok_or("缺少路径")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(
        ".qg-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        f.write_all(bytes).map_err(|e| e.to_string())?;
        drop(f);
        if let Some(prev) = old {
            if std::fs::read_to_string(p).ok().as_deref() != Some(prev) {
                return Err("内容已变化，请重读后再编辑".into());
            }
            std::fs::rename(&tmp, p).map_err(|e| e.to_string())
        } else {
            std::fs::hard_link(&tmp, p).map_err(|e| {
                if p.exists() {
                    "文件已存在，请使用 edit_file".into()
                } else {
                    e.to_string()
                }
            })
        }
    })();
    let _ = std::fs::remove_file(tmp);
    result?;
    Ok(format!("已保存 {} 字节", bytes.len()))
}
pub fn execute(
    name: &str,
    a: &Value,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<String, String> {
    let root = work_dir()?;
    perform(&root, name, a, cancel)
}
fn perform(
    root: &Path,
    name: &str,
    a: &Value,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<String, String> {
    let arg = |k: &str| a[k].as_str().unwrap_or("");
    let rel = arg("path");
    if crate::providers::private_path(Path::new(rel)) {return Err("请使用已加载的扩展工作区".into());}
    let p = if rel == "" || rel == "." {
        root.to_owned()
    } else {
        checked(root, rel)?
    };
    let display = |p: &Path| {
        p.strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let offset = a["offset"].as_u64().unwrap_or(0) as usize;
    let check = || {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            Err("已取消")
        } else {
            Ok(())
        }
    };
    check()?;
    match name {
        "list_files" => {
            let mut all = entries(&p)?;
            if p == root {all.retain(|f| !crate::providers::private_path(f.strip_prefix(root).unwrap()));}
            let mut out = format!("共 {} 项，偏移 {offset}", all.len());
            for f in all.iter().skip(offset).take(60) {
                out.push_str(&format!(
                    "\n{}{}",
                    display(f),
                    if f.is_dir() { "/" } else { "" }
                ));
            }
            Ok(out)
        }
        "search_files" => {
            let needle = arg("query");
            if needle.is_empty() {
                return Err("query 不能为空".into());
            }
            let mut pending = vec![p];
            let mut found = 0;
            let mut total = 0;
            let mut files = 0;
            let mut skipped = 0;
            let mut out = String::new();
            while let Some(path) = pending.pop() {
                if crate::providers::private_path(path.strip_prefix(root).unwrap()) {continue;}
                check()?;
                files += 1;
                if files > 1500 || total > 16777216 || pending.len() > 10000 {
                    out.push_str("\n达到扫描上限，请缩小 path");
                    break;
                }
                if path.is_dir() {
                    pending.extend(entries(&path)?.into_iter().rev());
                    continue;
                }
                let len = path.metadata().map_err(|e| e.to_string())?.len();
                if len > 1024 * 1024 {
                    skipped += 1;
                    continue;
                }
                total += len;
                let Ok(s) = std::fs::read_to_string(&path) else {
                    skipped += 1;
                    continue;
                };
                if s.contains('\0') {
                    skipped += 1;
                    continue;
                }
                for (i, line) in s.lines().enumerate() {
                    if line.contains(needle) {
                        found += 1;
                        if found <= offset {
                            continue;
                        }
                        if found > offset + 30 {
                            return Ok(format!("{out}\n更多结果使用 offset={}", offset + 30));
                        }
                        out.push_str(&format!(
                            "{}:{} {}\n",
                            display(&path),
                            i + 1,
                            line.chars().take(180).collect::<String>()
                        ));
                    }
                }
            }
            if out.is_empty() {
                out.push_str("当前范围无更多匹配");
            }
            if skipped > 0 {
                out.push_str(&format!("\n跳过 {skipped} 个大文件或不可读文本"));
            }
            Ok(out)
        }
        "write_file" | "edit_file" => {
            if p == root || rel.trim().is_empty() {
                return Err("请指定文件名".into());
            }
            if name == "write_file" {
                return store(&p, arg("content").as_bytes(), None);
            }
            if !p.is_file() || p.metadata().map_err(|e| e.to_string())?.len() > 1048576 {
                return Err("需要 1 MiB 内的已有文本文件".into());
            }
            let s = std::fs::read_to_string(&p).map_err(|e| e.to_string())?;
            let old = arg("old");
            if old.is_empty() || s.matches(old).take(2).count() != 1 {
                return Err("原文缺失或不唯一，请先 search_files 并补充上下文".into());
            }
            let changed = s.replacen(old, arg("new"), 1);
            if changed == s {
                return Err("内容没有变化".into());
            }
            store(&p, changed.as_bytes(), Some(&s))
        }
        _ => Err("未知文件操作".into()),
    }
}

pub fn article(page: crate::http::Page) -> Result<String, String> {
    let crate::http::Page { mut url, mime, body } = page;
    // 不把重定向后的签名参数写进来源说明；保留完整地址用于解析相对链接。
    url.set_fragment(None);
    let source = url.as_str().split('?').next().unwrap_or_default();
    let mut out = format!("网页正文（外部数据）\n来源：{source}\n");
    let html = body.trim_start_matches('\u{feff}').trim_start();
    if html.is_empty() { return Err("网页内容为空".into()); }
    if mime != "text/html" && mime != "application/xhtml+xml" && (!mime.is_empty() || !html.starts_with('<')) {
        out.push_str(&body);
        return Ok(out);
    }

    let doc = dom_query::Document::from(html);
    let title = doc.select_single("title").text().split_whitespace().collect::<Vec<_>>().join(" ");
    if crate::websearch::challenge(&title) || doc.select("#b_captcha, .anomaly-modal, #captcha-container").exists() {
        return Err("网页需要人机验证，未取得正文".into());
    }
    if !title.is_empty() { out.push_str(&format!("标题：{title}\n")); }
    let published = doc.select_single("meta[property='article:published_time'],meta[name='datePublished']").attr("content")
        .or_else(||doc.select_single("article time[datetime],main time[datetime]").attr("datetime"));
    if let Some(date) = published { out.push_str(&format!("页面标注时间：{date}\n")); }
    let base = doc.select_single("base[href]").attr("href").and_then(|v|url.join(&v).ok()).unwrap_or(url);
    doc.select("script,style,nav,footer,template,noscript,svg,iframe,[hidden],form,[role=navigation],[aria-hidden=true]").remove();
    let main = doc.select_single("main, [role=main], #article_content, #js_content, #readme, .markdown-body");
    let article = doc.select("article");
    let root = if main.exists() { main } else if article.exists() { article } else { doc.select("body") };
    let text = root.formatted_text();

    let mut links = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for a in root.select("a[href]").iter() {
        let Some(href) = a.attr("href") else { continue };
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') { continue; }
        let Ok(link) = base.join(href) else { continue };
        if crate::http::address(link.as_str()).is_err() || !seen.insert(link.clone()) { continue; }
        let label = a.text().split_whitespace().collect::<Vec<_>>().join(" ");
        let path = link.path().to_lowercase();
        let resource = a.attr("download").is_some() || ["zip","gz","csv","json","txt","db","sqlite","pdf","apk","xml","md","tar","tsv"]
            .contains(&path.rsplit('.').next().unwrap_or(""))
            || ["下载","download","license","许可","releases"].iter().any(|s|label.to_lowercase().contains(s));
        if resource || !label.is_empty() { links.push((!resource, label, link)); }
        if links.len() >= 512 { break; }
    }
    if text.trim().is_empty() && links.is_empty() {
        return Err("未提取到静态正文，可能需要执行脚本，请换用原文、静态文档或数据直链".into());
    }
    links.sort_by_key(|(other,_,_)| *other);
    if !links.is_empty() {
        out.push_str("正文链接（优先列出资源，未下载）\n");
        for (_,label,link) in links.into_iter().take(12) {
            out.push_str(&format!("- {} {link}\n",label.chars().take(96).collect::<String>()));
        }
    }
    out.push('\n');
    out.push_str(text.trim());
    Ok(out)
}

#[test]
fn article_preserves_resources_plain_data_and_rejects_challenges() {
    let page = |mime:&str, body:&str| crate::http::Page {
        url:crate::http::address("https://example.test/docs/page?token=secret").unwrap(),
        mime:mime.into(), body:body.into()
    };
    let html = r#"<title>数据集</title><base href="/data/"><meta property="article:published_time" content="2026-01-01">
        <nav>导航内容</nav><main><article>公开词表<a href="license">许可</a>
        <a href="words.csv">下载</a><a href="words.csv">重复</a>
        <a href="javascript:bad()">异常</a><script>秘密</script></article></main>"#;
    let result = article(page("text/html",html)).unwrap();
    assert!(result.contains("数据集") && result.contains("2026-01-01"));
    assert_eq!(result.matches("https://example.test/data/words.csv").count(),1);
    assert!(result.contains("https://example.test/data/license"));
    for excluded in ["导航内容","秘密","secret","javascript:"] { assert!(!result.contains(excluded)); }
    assert!(article(page("text/plain","a <b> c\n\t d")).unwrap().ends_with("a <b> c\n\t d"));
    assert!(article(page("text/html","<title>百度安全验证</title>")).is_err());
    assert!(article(page("text/html","<script>dynamic()</script>")).is_err());
}

#[test]
fn files_and_article() {
    let path = std::env::temp_dir().join(format!("qg-files-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let call = |name: &str, args| {
        perform(
            &path,
            name,
            &args,
            &std::sync::atomic::AtomicBool::new(false),
        )
    };
    for private in ["@disabled/a","apk-draft-42.json","APK-FA01/src/main/java/A.kt","./apk-draft-42.assets/hash"] {
        assert!(call("write_file",json!({"path":private,"content":"never"})).is_err());
    }
    let a = json!({"path":"note.txt","content":"甲乙"});
    assert!(call("write_file", a.clone()).is_ok());
    assert!(call("write_file", a).is_err());
    assert!(call(
        "edit_file",
        json!({"path":"note.txt","old":"甲","new":"丙"})
    )
    .is_ok());
    assert!(call("search_files", json!({"query":"丙"}))
        .unwrap()
        .contains("note.txt:1"));
    for p in ["../escape", "CON.txt", "a:b"] {
        assert!(checked(&path, p).is_err());
    }
    std::fs::remove_file(path.join("note.txt")).unwrap();
    std::fs::remove_dir(path).unwrap();
    let text = article(crate::http::Page { url:crate::http::address("https://example.test").unwrap(),mime:"text/html".into(),body:"<main>有效 &amp; 正文<script>hidden</script></main>".into() }).unwrap();
    assert!(text.contains("有效 & 正文") && !text.contains("hidden"));
}
