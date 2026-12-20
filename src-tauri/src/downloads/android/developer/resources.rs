//! Only data and pinned library aliases cross the Gradle boundary.
use super::app::Sources;
use std::{fs, path::Path};
pub(crate) const DEPS: &str = "dependencies.json";
pub(crate) const MARK: &str = "res/drawable/mark.xml";
use super::catalog::libraries;

pub fn valid(name:&str) -> bool {
    if matches!(name, DEPS|"app.json") { return true; }
    let Some((folder,file)) = name.strip_prefix("res/").and_then(|s|s.split_once('/')) else {return false};
    let Some(stem) = file.strip_suffix(".xml") else {return false};
    matches!(folder,"values"|"values-night"|"layout"|"drawable"|"color"|"anim"|"menu"|"xml")
        && stem.len()<=64 && stem.starts_with(|c:char|c.is_ascii_lowercase())
        && stem.bytes().all(|c|c.is_ascii_lowercase()||c.is_ascii_digit()||c==b'_')
        && !matches!(stem,"con"|"aux"|"prn"|"nul"|"icon")
        && !(stem.len()==4 && (stem.starts_with("com")||stem.starts_with("lpt")) && stem.as_bytes()[3].is_ascii_digit())
}
pub fn path(name:&str) -> Result<String,String> {
    if name=="PROJECT.md" {return Ok(name.into());}
    if valid(name) {
        Ok(if matches!(name,DEPS|"app.json") {name.into()} else {format!("src/main/{name}")})
    } else if super::app::source_name(name) { Ok(format!("src/main/java/{name}")) }
    else { Err("无效工程路径".into()) }
}
pub fn check(name:&str,body:&str) -> Result<(),String> {
    if !valid(name) || body.len()>96*1024 || body.trim().is_empty() {return Err("请使用有效的资源路径，单份文本限 96 KiB".into());}
    if name=="app.json" {return super::app::config::parse(body).map(|_|());}
    if name==DEPS { return libraries(body).map(|_|()); }
    let mut xml = quick_xml::Reader::from_str(body);
    xml.config_mut().expand_empty_elements = true;
    let (mut depth,mut roots)=(0,0);
    use quick_xml::events::Event;
    loop {
        match xml.read_event().map_err(|e|format!("{name} XML 格式错误：{e}"))? {
            Event::Start(e)|Event::Empty(e) => {
                if depth==0 {
                    roots+=1;
                    if name==MARK && e.name().as_ref()!="vector" { return Err("启动图标需要 vector 根元素".into()); }
                }
                for a in e.attributes() { a.map_err(|e|format!("XML 属性错误：{e}"))?; }
                depth+=1;
                if depth>64 {return Err("XML 嵌套过深".into());}
            }
            Event::End(_) => depth-=1,
            Event::DocType(_) => return Err("资源不允许 DTD".into()),
            Event::Eof => break,
            _=>{}
        }
    }
    if roots!=1 || depth!=0 {return Err(format!("{name} 需要单个完整 XML 根元素"));}
    Ok(())
}
pub fn stage(work:&Path, files:&Sources)->Result<bool,String>{
    let mut paths = Vec::new();
    let mut online = false;
    for (name,body) in files.iter().filter(|(n,_)|valid(n)) {
        check(name,body)?;
        let file = work.join(path(name)?);
        fs::create_dir_all(file.parent().unwrap()).map_err(super::io)?;
        fs::write(file,body).map_err(super::io)?;
        paths.push(name);
        if name==DEPS {
            let deps = libraries(body)?;
            if !deps.lines.is_empty() {
                let path = work.join("build.gradle");
                let script = fs::read_to_string(&path).map_err(super::io)?;
                fs::write(path, deps.apply(script)?).map_err(super::io)?;
                online=true;
            }
        }
    }
    if !paths.is_empty() {fs::write(work.join("resources.json"),serde_json::to_vec(&paths).unwrap()).map_err(super::io)?;}
    Ok(online)
}
#[test]
fn pinned_plugins_and_compatibility(){
    let dir=std::env::temp_dir().join(crate::store::new_turn_id());
    fs::create_dir(&dir).unwrap();
    let gradle=dir.join("build.gradle");
    fs::write(&gradle,super::catalog::gradle("dev.qgenie.probe",false).unwrap()).unwrap();
    let files=Sources::from([(DEPS.into(),r#"["room","serialization","okhttp","media3","camerax"]"#.into())]);
    assert!(stage(&dir,&files).unwrap());
    let script=fs::read_to_string(&gradle).unwrap();
    for name in ["com.google.devtools.ksp","room-compiler","plugin.serialization","camera-lifecycle","media3-ui","okhttp"]{assert!(script.contains(name));}
    let files=Sources::from([(DEPS.into(),r#"["navigation"]"#.into())]);
    assert!(stage(&dir,&files).is_err());
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn bounded_resource_inputs() {
    assert!(check(MARK,"<vector><path/></vector>").is_ok());
    for xml in ["<vector>","<vector/><vector/>","<!DOCTYPE vector><vector/>","<shape/>"] {assert!(check(MARK,xml).is_err());}
    for bad in ["res/values/icon.xml","res/layout/../secret.xml","res/drawable/aux.xml","src/main/AndroidManifest.xml","build.gradle"] {assert!(!valid(bad));}
    assert!(libraries(r#"["core","coroutines"]"#).unwrap().lines.contains("1.13.1"));
    assert!(libraries(r#"["xx:unknown:1"]"#).is_err());
}
