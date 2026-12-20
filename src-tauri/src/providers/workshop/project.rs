//! Bounded, task-local Kotlin sources. Model paths never reach the host filesystem.
use super::index;
use crate::downloads::android::developer::app::{check_source, Sources, MAIN};
use serde_json::{json, Value};
use std::fs;
use crate::workshop::assets::DRAFT_LOCK;

#[derive(Default, Clone)]
pub(super) struct Project {
    pub files: Sources,
    pub assets: crate::workshop::assets::Assets,
    plan: Vec<String>,
    done: usize,
    pub builds: usize,
    pub errors: String,
    pub feedback: String,
    draft: String,
    previous: Option<[u8; 32]>,
    pub request: String,
    pub parent: Option<String>,
    pub only: bool,
    pub label: String,
    pub package: String,
    pub compose: bool,
}

fn field<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args[key].as_str().ok_or_else(|| format!("缺少 {key}"))
}
impl Project {
    pub fn new(base: Option<&crate::workshop::Base>) -> Self {
        let resume = base.and_then(|b| b.resume.as_ref());
        let mut project = Self {
            assets: base.map(|b| b.assets.clone()).unwrap_or_default(),
            files: base.map(|b| b.files.clone()).unwrap_or_default(),
            compose: base.is_some_and(|b| b.compose),
            package: base.map(|b| b.package.clone()).unwrap_or_default(),
            parent: resume.and_then(|d|d.progress.parent.clone()),
            request: resume.map(|d|d.progress.request.clone()).unwrap_or_default(),
            label: base.map(|b| b.label.clone()).unwrap_or_default(),
            draft: resume
                .map(|d| d.name.clone())
                .unwrap_or_else(|| format!("apk-draft-{}.json", crate::store::new_turn_id())),
            previous: resume.map(|d| d.digest),
            plan: resume.map(|d| d.progress.plan.clone()).unwrap_or_default(),
            done: resume.map_or(0, |d| d.progress.done),
            errors: resume.map(|d| d.errors.clone()).unwrap_or_default(),
            ..Default::default()
        };
        project.error_context();
        project
    }

    // The first failing lines are enough for many local patches. No source in the UI trace.
    pub fn error_context(&mut self) {
        let mut shown = std::collections::HashSet::new();
        let snippets = self
            .errors
            .lines()
            .filter_map(|diagnostic| {
                let mut parts = diagnostic.split(':');
                let file = parts.next()?;
                let line = parts.next()?.trim().parse::<usize>().ok()?;
                if line == 0 || !shown.insert((file, line)) {
                    return None;
                }
                let code = self.files.get(file)?;
                let first = line.saturating_sub(2).max(1);
                let owner = index::symbols(code)
                    .into_iter()
                    .rev()
                    .find(|s| s.start <= line && s.end >= line)
                    .map(|s| s.name)
                    .unwrap_or_default();
                let part = index::snippet(code, first, line.saturating_add(2));
                if part.is_empty() {
                    return None;
                }
                Some(format!("{file}:{line} {owner}\n{part}"))
            })
            .take(3)
            .collect::<Vec<_>>();
        self.feedback = snippets.join("\n");
    }

    pub fn snapshot(&self) -> Value {
        json!({"plan":self.plan,"done":self.done,"files":self.files.keys().collect::<Vec<_>>(),"builds":self.builds,"asset_count":self.assets.len()})
    }

    pub fn detach(&mut self) {
        self.previous = None;
        self.draft = format!("apk-draft-{}.json", crate::store::new_turn_id());
    }
    pub fn read(&self, arg: &Value) -> Result<String, String> {
        let file=field(arg,"file")?;
        let text=if file=="REQUEST.md" {&self.request} else {self.files.get(file).ok_or("未找到文件")?};
        let (first, last) = match arg["symbol"].as_str() {
            Some(name) => index::range(text, name)?,
            None => (1, text.lines().count()),
        };
        let start = arg["start"]
            .as_u64()
            .unwrap_or(first as u64)
            .clamp(1, 100000) as usize;
        if start < first || start > last {
            return Err(format!("请在 {first}–{last} 行范围内读取"));
        }
        let lines = arg["lines"].as_u64().unwrap_or(160).clamp(1, 500) as usize;
        let total = text.lines().count();
        let lines = lines.min(last - start + 1);
        let mut result = String::new();
        let mut end = start - 1;
        let column = arg["column"].as_u64().unwrap_or(1).clamp(1,262_144) as usize;
        let mut remaining = 10_000;
        for (i, line) in text.lines().enumerate().skip(start - 1).take(lines) {
            let skip = if i + 1 == start { column - 1 } else { 0 };
            let mut chars = line.chars().skip(skip);
            let part: String = chars.by_ref().take(remaining).collect();
            result.push_str(&format!("{} {part}\n", i + 1));
            let copied = part.chars().count();
            end = i + 1;
            if chars.next().is_some() {
                return Ok(format!("下一段 from={end}, column={}\n{result}",skip + copied + 1));
            }
            remaining = remaining.saturating_sub(copied + 8);
            if remaining == 0 { break; }
        }
        let more = if end < last {
            format!("，下一段 from={}", end + 1)
        } else {
            String::new()
        };
        Ok(format!(
            "第 {start}–{end} 行，共 {total} 行{more}\n{result}"
        ))
    }
    pub fn sync_plan(&mut self, plan: &Value) {
        if let Some(items) = plan["steps"].as_array() {
            self.plan = items
                .iter()
                .filter_map(|s| s["title"].as_str().map(String::from))
                .collect();
            self.done = items.iter().filter(|s| s["status"] == "completed").count();
        }
    }
    pub fn patch(&mut self, args: &Value) -> Result<String, String> {
        let edits = args["edits"]
            .as_array()
            .filter(|v| (1..=12).contains(&v.len()))
            .ok_or("请提交 1–12 个修改")?;
        let mut next = self.clone();
        for (i, e) in edits.iter().enumerate() {
            next.act("edit_file", e)
                .map_err(|err| format!("第 {} 处失败，整批未应用。{err}", i + 1))?;
        }
        *self = next;
        Ok(format!("已应用 {} 处修改", edits.len()))
    }
    pub fn search(&mut self, args: &Value) -> Result<String, String> {
        let query = field(args, "query")?.trim();
        if query.is_empty() {
            return Err("请输入搜索内容".into());
        }
        let filter = args["file"].as_str();
        if filter.is_some_and(|f| !self.files.contains_key(f)) {
            return Err("未找到文件".into());
        }
        let ctx = args["context"].as_u64().unwrap_or(0).min(4) as usize;
        let offset = args["offset"].as_u64().unwrap_or(0).min(500000) as usize;
        let mut count = 0;
        self.feedback.clear();
        for (file, text) in &self.files {
            if args["folder"].as_str().is_some_and(|s|!file.starts_with(s)) {continue;}
            if filter.is_some_and(|f| f != file) {
                continue;
            }
            let lines = text.lines().collect::<Vec<_>>();
            for (i, line) in lines.iter().enumerate() {
                let Some(pos) = line.find(query) else {
                    continue;
                };
                if count < offset {
                    count += 1;
                    continue;
                }
                if count - offset >= 30 || self.feedback.len() >= 12000 {
                    self.feedback.push_str(&format!("下一页 offset={count}"));
                    return Ok("已搜索工程".into());
                }
                count += 1;
                let first = i.saturating_sub(ctx);
                for j in first..=(i + ctx).min(lines.len() - 1) {
                    let skip = if i == j {
                        line[..pos].chars().count().saturating_sub(80)
                    } else {
                        0
                    };
                    let part = lines[j].chars().skip(skip).take(220).collect::<String>();
                    self.feedback.push_str(&format!(
                        "{file}:{} {} {part}\n",
                        j + 1,
                        if i == j { ">" } else { " " }
                    ));
                }
            }
        }
        if self.feedback.is_empty() {
            self.feedback = "未找到更多匹配".into();
        }
        Ok("已搜索工程".into())
    }
    pub fn act(&mut self, name: &str, args: &Value) -> Result<String, String> {
        let file = field(args, "file")?;
        let old = self.files.get(file);
        let (code, verb) = match name {
            "write_file" => {
                if old.is_some() {
                    return Err("文件已存在，请用 edit_file 局部修改".into());
                }
                (field(args, "code")?.replace("\r\n", "\n"), "创建")
            }
            "edit_file" => {
                let text = old.ok_or("未找到文件")?;
                let before = field(args, "old")?.replace("\r\n", "\n");
                let after = field(args, "code")?.replace("\r\n", "\n");
                if before.trim().is_empty() {
                    return Err("原文不能为空".into());
                }
                let (first, last) = match args["symbol"].as_str() {
                    Some(n) => index::range(text, n)?,
                    None => (1, text.lines().count()),
                };
                let at = args["start"].as_u64();
                let mut matches = Vec::new();
                let mut line = 1;
                let mut prev = 0;
                let extra = before
                    .strip_suffix('\n')
                    .unwrap_or(&before)
                    .bytes()
                    .filter(|b| *b == b'\n')
                    .count();
                let mut cursor = 0;
                while let Some(hit) = text[cursor..].find(&before) {
                    let i = cursor + hit;
                    cursor = i + before.chars().next().unwrap().len_utf8();
                    line += text[prev..i].bytes().filter(|b| *b == b'\n').count();
                    prev = i;
                    if line >= first && line + extra <= last && at.is_none_or(|n| n == line as u64)
                    {
                        matches.push((i, line));
                        if matches.len() == 6 {
                            break;
                        }
                    }
                }
                let [(pos, _)] = matches.as_slice() else {
                    let needle = before
                        .lines()
                        .find(|s| !s.trim().is_empty())
                        .unwrap_or("")
                        .trim();
                    let hint = matches
                        .first()
                        .map(|m| m.1)
                        .or_else(|| text.lines().position(|l| l.contains(needle)).map(|i| i + 1))
                        .unwrap_or(first);
                    let rows = matches.iter().map(|m| m.1).collect::<Vec<_>>();
                    return Err(format!("原文需精确且唯一匹配，候选起始行 {rows:?}。可用 from 或 symbol 限定范围。\n{}",index::snippet(text,hint.saturating_sub(1).max(1),hint+2)));
                };
                if before == after {
                    return Err("修改前后内容相同".into());
                }
                {
                    let mut result = text.clone();
                    result.replace_range(*pos..*pos + before.len(), &after);
                    (result, "修改")
                }
            }
            _ => return Err("只允许使用当前工程工具".into()),
        };
        check_source(&self.files, file, &code)?;
        self.files.insert(file.into(), code);
        self.errors.clear();
        self.feedback.clear();
        Ok(format!("已{verb} {file}"))
    }

    fn unchanged(&self, path: &std::path::Path) -> bool {
        match self.previous {
            Some(hash) => fs::read(path).is_ok_and(|data| crate::workshop::digest(&data) == hash),
            None => !path.exists(),
        }
    }

    pub fn checkpoint(&mut self) -> Result<(), String> {
        self.save(None)
    }

    pub fn save(&mut self, old: Option<&crate::workshop::assets::Assets>) -> Result<(), String> {
        let _guard = DRAFT_LOCK.lock().unwrap();
        let path = crate::host::path_in_work(&self.draft)?;
        if !self.unchanged(&path) {
            return Err("草稿已由另一任务更新，请在工坊重新选择。".into());
        }
        crate::workshop::assets::save_draft(&path,&self.assets)?;
        let tmp = path.with_extension(format!("{}.tmp", crate::store::new_turn_id()));
        let mut progress = self.snapshot();
        if self.request.len()>128*1024{return Err("工程需求超过 128 KiB，请精简后再保存".into());}
        progress["parent"]=json!(self.parent);
        progress["request"] = json!(self.request);
        progress["compose"] = json!(self.compose);
        progress["only"] = json!(self.only);
        let bytes = serde_json::to_vec(&json!({"progress":progress,"sources":self.files,"assets":self.assets,"package":self.package,"label":self.label,"errors":self.errors}))
            .map_err(|e| e.to_string())?;
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        let result = file.write_all(&bytes);
        drop(file);
        if let Err(e) = result.and_then(|_| fs::rename(&tmp, &path)) {
            let _ = fs::remove_file(tmp);
            return Err(format!("保存开发草稿失败：{e}"));
        }
        if let Some(old) = old { crate::workshop::assets::prune(&path,old,&self.assets); }
        self.previous = Some(crate::workshop::digest(&bytes));
        Ok(())
    }
    pub fn saved_id(&self) -> Option<&str> {
        self.previous?;
        self.draft.strip_prefix("apk-")?.strip_suffix(".json")
    }
    pub fn finish(&self, success: bool) -> String {
        let Ok(path) = crate::host::path_in_work(&self.draft) else {
            return String::new();
        };
        if success {
            let _guard = DRAFT_LOCK.lock().unwrap();
            if self.previous.is_some() && self.unchanged(&path) {
                if fs::remove_file(&path).is_ok() {
                    crate::workshop::assets::prune(&path,&self.assets,&Default::default());
                }
            }
            return String::new();
        }
        if path.is_file() {
            format!("\n\n[定位开发草稿](workspace://{})", self.draft)
        } else {
            String::new()
        }
    }
    pub fn prepare(&mut self, args: &Value) -> Result<(), String> {
        if let Some(code) = args["code"].as_str().filter(|s| !s.trim().is_empty()) {
            if self.files.keys().any(|k|k.ends_with(".kt")) {
                return Err(
                    "已有工程不接受整份源码覆盖。请用 edit_file 修改，再不带 code 构建。".into(),
                );
            }
            self.act("write_file", &json!({"file":MAIN,"code":code}))?;
        }
        if !self.files.contains_key(MAIN) {
            return Err("请创建 MainActivity.kt 后再构建".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbol_read_and_scoped_edit() {
        let mut p = Project::new(None);
        p.files.insert(
            "A.kt".into(),
            "fun x(){\n println(1)\n}\nfun y(){\n println(1)\n}".into(),
        );
        assert!(p
            .read(&json!({"file":"A.kt","symbol":"y"}))
            .unwrap()
            .starts_with("第 4–6"));
        let mut edit = json!({"file":"A.kt","old":"println(1)","code":"println(2)"});
        assert!(p.act("edit_file", &edit).unwrap_err().contains("[2, 5]"));
        edit["symbol"] = json!("y");
        p.act("edit_file", &edit).unwrap();
        assert!(p.files["A.kt"].starts_with("fun x(){\n println(1)"));
        assert!(p.files["A.kt"].contains("println(2)"));
        p.files.insert("B.kt".into(), "val n=1\n".repeat(34));
        p.search(&json!({"query":"n=","file":"B.kt","context":1}))
            .unwrap();
        assert!(p.feedback.contains("offset=30"));
        p.search(&json!({"query":"n=","file":"B.kt","offset":30}))
            .unwrap();
        assert!(p.feedback.starts_with("B.kt:31"));
    }
    #[test]
    fn atomic_search_patch() {
        let mut p = Project::new(None);
        p.act("write_file", &json!({"file":"A.kt","code":"val a=4"}))
            .unwrap();
        p.search(&json!({"query":"a="})).unwrap();
        assert!(p.feedback.contains("A.kt:1"));
        p.files.insert("B.kt".into(), "val s=\"aaa\"".into());
        assert!(p
            .act(
                "edit_file",
                &json!({"file":"B.kt","old":"aa","code":"b"})
            )
            .is_err());
        p.act(
            "edit_file",
            &json!({"file":"B.kt","old":"aaa","code":"b"}),
        )
        .unwrap();
        let mut changes = json!({"edits":[{"file":"A.kt","old":"4","code":"5"},{"file":"A.kt","old":"6","code":"7"}]});
        assert!(p.patch(&changes).is_err());
        assert_eq!(p.files["A.kt"], "val a=4");
        changes["edits"][1]["old"] = json!("5");
        p.patch(&changes).unwrap();
        assert_eq!(p.files["A.kt"], "val a=7");
    }
    #[test]
    fn independent_asset_snapshots_and_draft_export() {
        use crate::workshop::assets::*;
        let root = crate::host::work_dir().unwrap().canonicalize().unwrap();
        let src = format!("{}.csv",crate::store::new_turn_id());
        let path = root.join(&src);
        fs::write(&path,"apple,苹果").unwrap();
        let mut p = Project::new(None);
        let target = "assets/data/words.csv";
        let add = json!({"source":src,"target":target});
        change(&mut p.assets,&add,&root).unwrap();
        let hash = p.assets[target].sha256.clone();
        p.checkpoint().unwrap();
        fs::write(&path,"pear,梨").unwrap();
        let id = p.saved_id().unwrap().to_owned();
        let restored = crate::workshop::base(&id).unwrap();
        assert_eq!(restored.assets[target].sha256,hash);
        let mut next = Project::new(Some(&restored));
        assert!(change(&mut next.assets,&add,&root).is_err());
        assert!(change(&mut next.assets,&json!({"action":"replace","target":target,"source":src,"sha256":hash}),&root).is_err());
        change(&mut next.assets,&json!({"action":"replace","target":target,"source":src}),&root).unwrap();
        next.save(Some(&p.assets)).unwrap();
        assert_ne!(crate::workshop::base(&id).unwrap().assets[target].sha256,hash);
        assert!(p.checkpoint().is_err());
        let zip = crate::workshop::export(&root,&id,&root).unwrap();
        let mut archive = zip::ZipArchive::new(fs::File::open(&zip).unwrap()).unwrap();
        assert_eq!(archive.len(),2);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_index(1).unwrap(), &mut bytes).unwrap();
        assert_eq!(bytes,"pear,梨".as_bytes());
        drop(archive);
        fs::remove_file(zip).unwrap();
        let old = next.assets.clone();
        change(&mut next.assets,&json!({"action":"remove","target":target}),&root).unwrap();
        next.act("write_file",&json!({"file":MAIN,"code":"class MainActivity"})).unwrap();
        next.save(Some(&old)).unwrap();
        assert!(!root.join(&next.draft).with_extension("assets").exists());
        assert!(crate::workshop::base(&id).unwrap().assets.is_empty());
        next.finish(true);
        assert_eq!(fs::read_to_string(&path).unwrap(),"pear,梨");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn isolated_patch_and_checkpoint() {
        let base = crate::workshop::Base {
            compose: false,
            label: "原版".into(),
            package: "dev.qgenie.aabcd".into(),
            resume: None,
            assets: Default::default(),
            files: Sources::from([
                (MAIN.into(), "class MainActivity".into()),
                ("Data.kt".into(), "val a=1\nval b=1".into()),
            ]),
        };
        let mut p = Project::new(Some(&base));
        p.sync_plan(&json!({"steps":[{"title":"更换数值","status":"in_progress"},{"title":"编译","status":"pending"}]}));
        assert!(p.prepare(&json!({})).is_ok());
        assert!(p.prepare(&json!({"code":"class MainActivity"})).is_err());
        assert!(p
            .act(
                "edit_file",
                &json!({"file":"Data.kt","old":"=1","code":"=2"})
            )
            .is_err());
        assert!(p
            .act(
                "edit_file",
                &json!({"file":"Data.kt","old":"a=1","code":"a=1"})
            )
            .is_err());
        let first = p.read(&json!({"file":"Data.kt","lines":1})).unwrap();
        assert!(first.contains("下一段 from=2") && !first.contains("val b"));
        assert_eq!(
            p.read(&json!({"file":"Data.kt","start":2})).unwrap(),
            "第 2–2 行，共 2 行\n2 val b=1\n"
        );
        p.act(
            "edit_file",
            &json!({"file":"Data.kt","old":"b=1","code":"b=2","completed":1}),
        )
        .unwrap();
        assert!(p.feedback.is_empty());
        p.sync_plan(&json!({"steps":[{"title":"更换数值","status":"completed"},{"title":"编译","status":"pending"}]}));
        assert_eq!(p.snapshot()["done"], 1);
        assert_eq!(p.files["Data.kt"], "val a=1\nval b=2");
        assert_eq!(p.files[MAIN], base.files[MAIN]);
        assert!(base.files["Data.kt"].ends_with("b=1"));
        p.prepare(&json!({})).unwrap();
        p.request = "修改数值".into();
        p.parent=Some("abcd".into());
        p.act("write_file",&json!({"file":"PROJECT.md","code":"记录用户选择"})).unwrap();
        p.act("write_file",&json!({"file":"ui/Home.kt","code":"class Home"})).unwrap();
        p.only = true;
        p.errors = "Data.kt:2:3: test".into();
        p.checkpoint().unwrap();
        assert!(p.finish(false).contains("workspace://apk-draft-"));
        let id = p
            .draft
            .strip_prefix("apk-")
            .unwrap()
            .strip_suffix(".json")
            .unwrap();
        let restored = crate::workshop::base(id).unwrap();
        assert_eq!(restored.package, base.package);
        let info = &restored.resume.as_ref().unwrap().progress;
        assert!(info.only && info.done == 1 && info.request == "修改数值");
        let mut concurrent = Project::new(Some(&restored));
        assert!(concurrent.feedback.contains("val b=2"));
        assert_eq!(concurrent.parent,p.parent);
        assert_eq!(concurrent.request,p.request);
        assert!(concurrent.read(&json!({"file":"REQUEST.md"})).unwrap().contains("修改数值"));
        assert_eq!(p.files, concurrent.files);
        assert!(concurrent.prepare(&json!({})).is_ok());
        p.sync_plan(&json!({"steps":[{"title":"更换数值","status":"completed"},{"title":"编译","status":"completed"}]}));
        p.checkpoint().unwrap();
        let path = crate::host::path_in_work(&p.draft).unwrap();
        let draft: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(concurrent.checkpoint().is_err());
        concurrent.finish(true);
        assert!(path.exists());
        assert_eq!(draft["progress"]["done"], 2);
        assert_eq!(draft["sources"]["Data.kt"], p.files["Data.kt"]);
        p.finish(true);
        assert!(!path.exists());
    }

    #[test]
    fn enforce_source_limits() {
        let mut p = Project::new(None);
        for name in [
            "../X.kt",
            "CON.kt",
            "com1.kt",
            "gradle.kts",
            "mainactivity.kt",
            "C:\\A.kt",
            "a/../B.kt",
        ] {
            assert!(p
                .act("write_file", &json!({"file":name,"code":"class A"}))
                .is_err());
        }
        for i in 0..128 {
            p.act(
                "write_file",
                &json!({"file":format!("A{i}.kt"),"code":format!("class A{i}")}),
            )
            .unwrap();
        }
        assert!(p
            .act(
                "write_file",
                &json!({"file":"More.kt","code":"class More"})
            )
            .is_err());
        assert!(check_source(&p.files, "A1.kt", &"A".repeat(256 * 1024 + 1)).is_err());
        assert!(check_source(&p.files, "A1.kt", "package other").is_err());
        assert!(p
            .act(
                "write_file",
                &json!({"file":"A1.kt","code":"class Other"})
            )
            .is_err());
    }
}
