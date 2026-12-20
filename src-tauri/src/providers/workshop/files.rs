//! Private working tree. Only validated sources cross into a clean Gradle build.
use super::{Project, Value, json};
use std::{fs, path::PathBuf};
use crate::downloads::android::developer::app::{source_name, Sources};

use crate::downloads::android::developer::resources;
const ROOT: &str = "@android";
const JAVA: &str = "@android/src/main/java/";

pub(super) fn source(path: &str) -> Result<&str,String> {
    let name = path.strip_prefix("@android/src/main/").unwrap_or_default();
    if name.starts_with("res/") && resources::valid(name) { return Ok(name); }
    if path == "@android/PROJECT.md" {return Ok("PROJECT.md");}
    if path == "@android/app.json" {return Ok("app.json");}
    if path == "@android/dependencies.json" {return Ok(resources::DEPS);}
    path.strip_prefix(JAVA).filter(|s|source_name(s))
        .ok_or_else(||"请使用 @android/src/main/java/Name.kt、@android/src/main/res/目录/名称.xml 或 @android/dependencies.json".into())
}
fn translate(item: &mut Value, name: &str) -> Result<(),String> {
    let path = item["path"].as_str().unwrap_or_default().trim_end_matches('/');
    if matches!(name,"copy_file"|"remove_file") && path.starts_with("@android/src/main/assets/") {
        let target = path.strip_prefix("@android/src/main/").ok_or("请选择 src/main/assets 下的文件")?;
        item["target"] = json!(target);
        item["action"] = json!(if name=="remove_file" {"remove"} else if item["replace"]==true {"replace"} else {"add"});
        return Ok(());
    }
    if name == "list_files" && (path == "@android/src/main/assets" || path.starts_with("@android/src/main/assets/")) {
        item["prefix"] = json!(path.strip_prefix("@android/src/main/").unwrap());
        return Ok(());
    }
    if matches!(name,"list_files"|"search_files") && (path=="@android/src/main/res" || (path.starts_with("@android/src/main/res/") && !path.ends_with(".xml"))) {
        item["folder"]=json!(format!("{}/",path.trim_start_matches("@android/src/main/")));
        return Ok(());
    }
    if matches!(name,"list_files"|"search_files") && matches!(path, ROOT|"@android/src"|"@android/src/main"|"@android/src/main/java") {
        return Ok(());
    }
    if matches!(name,"list_files"|"search_files") && path.starts_with(JAVA) && !path.ends_with(".kt") {
        let dir=&path[JAVA.len()..];
        if !source_name(&format!("{dir}/Probe.kt")) {return Err("无效源码目录".into());}
        item["folder"]=json!(format!("{dir}/"));
        return Ok(());
    }
    if path=="@android/REQUEST.md" {
        if name!="read"{return Err("原始需求只支持 read；迭代说明请写入 @android/PROJECT.md".into());}
        item["file"]=json!("REQUEST.md");
    } else {
        item["file"] = json!(source(path)?);
    }
    item["start"] = item["from"].take();
    if matches!(name,"write_file"|"edit_file") {
        item["code"] = item[if name=="write_file" {"content"} else {"new"}].take();
    }
    Ok(())
}
pub(super) fn args(name:&str, raw:&Value) -> Result<Value,String> {
    let mut v = raw.clone();
    if let Some(batch) = v.get_mut("edits").and_then(Value::as_array_mut) {
        for item in batch { translate(item,name)?; }
    } else { translate(&mut v,name)?; }
    Ok(v)
}

pub(super) struct Tree(PathBuf);
impl Tree {
    pub fn create(p: &Project, reuse_assets: Option<&Tree>) -> Result<Self,String> {
        let parent = crate::paths::agent().join("projects");
        fs::create_dir_all(&parent).map_err(|e|e.to_string())?;
        let root = parent.join(format!("android-{}",crate::store::new_turn_id()));
        fs::create_dir(&root).map_err(|e|e.to_string())?;
        let tree = Tree(root);
        let main = tree.0.join("src/main");
        fs::create_dir_all(main.join("java")).map_err(|e|e.to_string())?;
        for (name,body) in &p.files {
            let file = tree.0.join(resources::path(name)?);
            fs::create_dir_all(file.parent().unwrap()).map_err(|e|e.to_string())?;
            fs::write(file,body).map_err(|e|e.to_string())?;
        }
        if let Some(old) = reuse_assets {
            // Source-only revisions share unchanged, read-only resource files.
            for name in p.assets.keys() {
                let src = crate::host::files::checked(&old.0.join("src/main"),name)?;
                let dst = crate::host::files::checked(&main,name)?;
                fs::create_dir_all(dst.parent().unwrap()).map_err(|e|e.to_string())?;
                fs::hard_link(&src,&dst).or_else(|_|fs::copy(&src,&dst).map(|_|())).map_err(|e|e.to_string())?;
            }
        } else {
            crate::workshop::assets::materialize(&main,&p.assets)?;
        }
        Ok(tree)
    }
    pub fn sources(&self,p:&Project) -> Result<Sources,String> {
        let mut files = Sources::new();
        for (name,expected) in &p.files {
            let path = crate::host::files::checked(&self.0,&resources::path(name)?)?;
            if fs::metadata(&path).map_err(|e|e.to_string())?.len()!=expected.len() as u64 {
                return Err("工程文件已变化，请重新打开".into());
            }
            let body = fs::read_to_string(path).map_err(|e|e.to_string())?;
            if body!=*expected { return Err("工程文件已变化，请重新打开".into()); }
            files.insert(name.clone(),body);
        }
        Ok(files)
    }
}
#[test]
fn nested_sources_and_private_notes() {
    let mut p=Project::new(None);
    p.request="最初目标".into();
    for (path,content) in [("@android/src/main/java/ui/home/View.kt","class View"),
        ("@android/src/main/java/data/Item.kt","class Item"),("@android/PROJECT.md","设计记录")]{
        let write=args("write_file",&json!({"path":path,"content":content})).unwrap();
        p.act("write_file",&write).unwrap();
    }
    let tree=Tree::create(&p,None).unwrap();
    assert_eq!(tree.sources(&p).unwrap(),p.files);
    let list=args("list_files",&json!({"path":"@android/src/main/java/ui"})).unwrap();
    let items=p.overview(list["folder"].as_str());
    assert_eq!(items.as_array().unwrap().len(),1);
    assert_eq!(items[0]["file"],"ui/home/View.kt");
    assert!(!items[0]["symbols"].as_array().unwrap().is_empty());
    let request=json!({"path":"@android/REQUEST.md"});
    assert!(p.read(&args("read",&request).unwrap()).unwrap().contains("最初目标"));
    assert!(args("edit_file",&request).is_err());
    assert!(args("write_file",&request).is_err());
    assert!(args("remove_file",&request).is_err());
    assert!(args("list_files",&json!({"path":"@android/src/main/java/../data"})).is_err());
}
#[test]
fn mounted_tree_is_private_and_detects_unexpected_changes() {
    let mut p = Project::new(None);
    let path = "@android/src/main/java/Demo.kt";
    let write = args("write_file",&json!({"path":path,"content":"val hello = 123"})).unwrap();
    p.act("write_file",&write).unwrap();
    let tree = Tree::create(&p,None).unwrap();
    let root = tree.0.clone();
    let file = root.join("src/main/java/Demo.kt");
    assert_eq!(tree.sources(&p).unwrap()["Demo.kt"], "val hello = 123");
    let batch = args("edit_file",&json!({"edits":[{"path":path,"old":"123","new":"456"}]})).unwrap();
    p.patch(&batch).unwrap();
    assert!(tree.sources(&p).is_err());
    assert_eq!(fs::read_to_string(file).unwrap(),"val hello = 123");
    for bad in ["@android/../A.kt","@android/build.gradle","@android/src/main/java/CON.kt","@other/src/main/java/Demo.kt"] {
        assert!(source(bad).is_err());
    }
    drop(tree);
    assert!(!root.exists());
}
impl Drop for Tree {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}
