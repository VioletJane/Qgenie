//! Lightweight Kotlin navigation. All edits still require exact source matches.
use super::project::Project;
use serde_json::{json, Value};

#[derive(Debug)]
pub(super) struct Symbol {
    pub name: String,
    pub start: usize,
    pub end: usize,
}
fn mask(line: &str, block: &mut usize, triple: &mut bool) -> String {
    let mut out = String::new();
    let mut s = line;
    let mut quote = None;
    while !s.is_empty() {
        if *block > 0 {
            if s.starts_with("*/") {
                *block -= 1;
                s = &s[2..];
                continue;
            }
            if s.starts_with("/*") {
                *block += 1;
                s = &s[2..];
                continue;
            }
        } else if *triple {
            if s.starts_with("\"\"\"") {
                *triple = false;
                s = &s[3..];
                continue;
            }
        } else if let Some(q) = quote {
            if s.starts_with('\\') {
                s = &s[1..];
            } else if s.starts_with(q) {
                quote = None;
            }
        } else if s.starts_with("//") {
            break;
        } else if s.starts_with("/*") {
            *block = 1;
            s = &s[2..];
            out.push(' ');
            continue;
        } else if s.starts_with("\"\"\"") {
            *triple = true;
            s = &s[3..];
            out.push('_');
            continue;
        } else if s.starts_with(['"', '\'']) {
            quote = s.chars().next();
            out.push('_');
        } else {
            out.push(s.chars().next().unwrap());
        }
        if let Some(c) = s.chars().next() {
            s = &s[c.len_utf8()..];
        }
    }
    out
}
fn declaration(text: &str) -> Option<String> {
    let mut s = text.trim();
    while s.starts_with('@') {
        s = s.split_once(char::is_whitespace)?.1.trim_start();
    }
    let mut words = s.split_whitespace();
    let kind = loop {
        let w = words.next()?;
        if matches!(w, "fun" | "class" | "interface" | "object") {
            break w;
        }
        if !matches!(
            w,
            "public"
                | "private"
                | "protected"
                | "internal"
                | "abstract"
                | "data"
                | "sealed"
                | "enum"
                | "override"
                | "suspend"
                | "inline"
                | "operator"
                | "open"
                | "actual"
                | "expect"
                | "infix"
                | "tailrec"
                | "value"
                | "inner"
                | "annotation"
                | "final"
        ) {
            return None;
        }
    };
    let rest = s.split_once(kind)?.1.trim_start();
    let name = if kind == "fun" {
        rest.split('(')
            .next()?
            .split_whitespace()
            .last()?
            .rsplit('.')
            .next()?
    } else {
        rest.split([' ', ':', '(', '{', '<']).next()?
    };
    let name = name.trim_matches('`');
    (!name.is_empty() && name.chars().all(|c| c == '_' || c.is_alphanumeric()))
        .then(|| name.to_owned())
}
pub(super) fn symbols(text: &str) -> Vec<Symbol> {
    let (mut block, mut triple) = (0, false);
    let mut result = Vec::new();
    let mut stack: Vec<Option<usize>> = vec![];
    let mut pending = None;
    let mut parens = 0usize;
    for (i, line) in text.lines().enumerate() {
        let clean = mask(line, &mut block, &mut triple);
        if clean.trim().is_empty() {
            continue;
        }
        if let Some(name) = declaration(&clean) {
            pending = Some(result.len());
            parens = 0;
            result.push(Symbol {
                name,
                start: i + 1,
                end: i + 1,
            });
        } else if pending.is_some()
            && parens == 0
            && !clean.trim_start().starts_with(['{', ':', ')', '('])
        {
            pending = None;
        }
        if let Some(n) = pending {
            result[n].end = i + 1;
        }
        for ch in clean.chars() {
            match ch {
                '(' => parens += 1,
                ')' => parens = parens.saturating_sub(1),
                '{' => stack.push(if parens == 0 { pending.take() } else { None }),
                '}' => {
                    if let Some(Some(n)) = stack.pop() {
                        result[n].end = i + 1;
                    }
                }
                _ => {}
            }
        }
    }
    result
}
pub(super) fn range(text: &str, name: &str) -> Result<(usize, usize), String> {
    let hits = symbols(text)
        .into_iter()
        .filter(|s| s.name == name)
        .collect::<Vec<_>>();
    match hits.as_slice() {
        [s] => Ok((s.start, s.end)),
        [] => Err("索引中无此符号，请用 search_files 查找原文".into()),
        _ => Err(format!(
            "符号重名，请按行读取或指定 start，候选行：{:?}",
            hits.iter().take(8).map(|s| s.start).collect::<Vec<_>>()
        )),
    }
}
pub(super) fn snippet(text: &str, start: usize, end: usize) -> String {
    text.lines()
        .enumerate()
        .skip(start.saturating_sub(1))
        .take(end.saturating_sub(start) + 1)
        .map(|(i, s)| format!("{} {}", i + 1, s.chars().take(220).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n")
}
impl Project {
    pub(super) fn overview(&self, filter: Option<&str>) -> Value {
        let mut left = if filter.is_some() { 128 } else { 60 };
        let mut out = Vec::new();
        for (file, text) in &self.files {
            if filter.is_some_and(|n| if n.ends_with('/') {!file.starts_with(n)} else {n != file}) {
                continue;
            }
            let symbols = if file.ends_with(".kt"){symbols(text)}else{Vec::new()};
            let names = symbols
                .iter()
                .take(if filter.is_some_and(|n|!n.ends_with('/')) {left} else {left.min(12)})
                .map(|s| {
                    format!(
                        "{}:{}-{}",
                        s.name.chars().take(60).collect::<String>(),
                        s.start,
                        s.end
                    )
                })
                .collect::<Vec<_>>();
            left -= names.len();
            out.push(json!({"file":file,"lines":text.lines().count(),"omitted":symbols.len()-names.len(),"symbols":names}));
        }
        json!(out)
    }
}
#[test]
fn declarations_ignore_literals() {
    let text="/* fun ignored() {} */\nclass A {\n @Composable fun Main() {\n val s=\"}\"\n // }\n }\n}\nfun other() = 1";
    assert_eq!(range(text, "Main").unwrap(), (3, 6));
    assert_eq!(range(text, "A").unwrap(), (2, 7));
    assert!(range(text, "ignored").is_err());
    assert!(range("fun a(){}\nfun a(i:Int){}", "a").is_err());
}
