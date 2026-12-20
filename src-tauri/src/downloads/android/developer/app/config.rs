use super::*;
use serde_json::{json,Value};
use std::collections::BTreeSet;
const FEATURES:&[(&str,&str)]=&[
    ("internet","INTERNET"),("notifications","POST_NOTIFICATIONS"),("camera","CAMERA"),
    ("microphone","RECORD_AUDIO"),("vibrate","VIBRATE"),("network_state","ACCESS_NETWORK_STATE"),
    ("alarms","SCHEDULE_EXACT_ALARM"),("wake_lock","WAKE_LOCK"),
];
#[derive(serde::Deserialize,Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub name:Option<String>,
    version:Option<String>,
    #[serde(default)] features:BTreeSet<String>,
    #[serde(default)] icon:Icon,
}
#[derive(serde::Deserialize,Default)]
#[serde(deny_unknown_fields)]
struct Icon { background:Option<String>, shape:Option<String> }
pub(crate) fn parse(raw:&str)->Result<Config,String>{
    let cfg:Config=serde_json::from_str(raw).map_err(|e|format!("app.json 格式错误：{e}"))?;
    if cfg.version.as_ref().is_some_and(|v|v.is_empty()||v.len()>40||!v.bytes().all(|b|b.is_ascii_alphanumeric()||b".-_".contains(&b))){
        return Err("版本名限 1–40 个英文、数字、点、短横线和下划线".into());
    }
    if cfg.name.as_ref().is_some_and(|s|validate(s,"class MainActivity").is_err()){return Err("无效应用名".into());}
    if cfg.icon.background.as_ref().is_some_and(|s|s.len()!=7||!s.starts_with('#')||!s.bytes().skip(1).all(|b|b.is_ascii_hexdigit())){return Err("图标背景需要 #RRGGBB".into());}
    if cfg.icon.shape.as_ref().is_some_and(|s|!matches!(s.as_str(),"timer"|"wallet"|"notes"|"chart"|"play"|"heart"|"leaf"|"check"|"star"|"layers")){return Err("不支持该图标形状".into());}
    for f in &cfg.features {
        if !FEATURES.iter().any(|(k,_)|k==f){return Err(format!("未知应用能力 {f}"));}
    }
    Ok(cfg)
}
impl Config {
    pub fn apply(&self,work:&Path,code:u64,args:&mut Value)->Result<(),String>{
        let version=self.version.clone().unwrap_or_else(||format!("1.0.{}",code-1));
        let path=work.join("build.gradle");
        let gradle=fs::read_to_string(&path).map_err(io)?.replacen("defaultConfig {",
            &format!("defaultConfig {{ versionCode {code}; versionName '{version}';"),1);
        fs::write(path,gradle).map_err(io)?;
        let manifest=work.join("src/main/AndroidManifest.xml");
        let mut tags=String::new();
        for (key,perm) in FEATURES {
            if self.features.contains(*key){tags.push_str(&format!("<uses-permission android:name=\"android.permission.{perm}\"/>\n"));}
        }
        for (key,hw) in [("camera","camera"),("microphone","microphone")]{
            if self.features.contains(key){tags.push_str(&format!("<uses-feature android:name=\"android.hardware.{hw}\" android:required=\"false\"/>\n"));}
        }
        let xml=fs::read_to_string(&manifest).map_err(io)?.replacen("<application",&format!("{tags}<application"),1);
        fs::write(manifest,xml).map_err(io)?;
        if let Some(v)=&self.icon.background{args["color"]=json!(v);}
        if let Some(v)=&self.icon.shape{args["icon"]=json!(v);}
        args["version"]["versionName"]=json!(version);
        args["version"]["versionCode"]=json!(code);
        args["version"]["features"]=json!(self.features);
        Ok(())
    }
}
// Reserve numbers independently of the evictable Gradle cache. Failed builds may leave gaps.
pub fn reserve(package:&str)->Result<u64,String>{
    let dir=root().join("versions");
    fs::create_dir_all(&dir).map_err(io)?;
    let path=dir.join(package);
    let old=if path.try_exists().map_err(io)?{
        fs::read_to_string(&path).map_err(io)?.trim().parse::<u64>().map_err(|_|"版本计数文件损坏")?
    }else{0};
    let code=old.max(crate::workshop::latest_code(package)?).checked_add(1).filter(|n|*n<=2_100_000_000).ok_or("应用版本号已耗尽")?;
    let tmp=path.with_extension("tmp");
    fs::write(&tmp,code.to_string()).map_err(io)?;
    fs::rename(tmp,path).map_err(io)?;
    Ok(code)
}
pub fn inspect(apk:&Path,package:&str,meta:&mut Value)->Result<Vec<String>,String>{
    let mut cmd=crate::host::background(destination("build-tools").join(crate::platform::executable("aapt2")));
    cmd.args(["dump","badging"]).arg(apk);
    let raw=crate::ui::Budget::default().output(&mut cmd)?;
    let text=String::from_utf8_lossy(&raw);
    let line=text.lines().find(|s|s.starts_with("package: ")).ok_or("无法解析 APK 版本")?;
    for (key,value) in [("name",package.to_string()),("versionCode",meta["versionCode"].to_string()),("versionName",meta["versionName"].as_str().unwrap_or("").into())]{
        if !line.contains(&format!("{key}='{value}'")){return Err(format!("APK {key} 与配置不符"));}
    }
    let perms:BTreeSet<_>=text.lines().filter(|s|s.starts_with("uses-permission")).map(|s|
        s.split_once("name='").and_then(|(_,s)|s.split_once('\'')).map(|p|p.0.to_string()).ok_or("APK 权限无法识别")
    ).collect::<Result<_,_>>()?;
    for (key,perm) in FEATURES {
        if meta["features"].as_array().is_some_and(|fs|fs.iter().any(|s|s==key))&&!perms.contains(&format!("android.permission.{perm}")){
            return Err(format!("APK 缺少声明的权限 {perm}"));
        }
    }
    meta["permissions"]=json!(perms);
    // Never trust an editable project.json as evidence of permission approval.
    let previous=meta["parent"].as_str()
        .filter(|id| (2..=32).contains(&id.len()) && id.bytes().all(|c|c.is_ascii_hexdigit()))
        .and_then(|id|fs::read(root().join("versions").join(format!("{package}-{id}.json"))).ok())
        .and_then(|v|serde_json::from_slice::<BTreeSet<String>>(&v).ok()).unwrap_or_default();
    Ok(perms.into_iter().filter(|p|p!=&format!("{package}.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION")
        && !previous.contains(p)).collect())
}
pub fn receipt(package:&str,id:&str,meta:&Value)->Result<(),String>{
    let dest=root().join("versions").join(format!("{package}-{id}.json"));
    fs::write(dest,meta["permissions"].to_string()).map_err(io)
}
#[test]
fn config_rejects_scripts(){
    for raw in [r#"{"version":"a' }"}"#,r#"{"features":["all"]}"#,r#"{"permissions":["root"]}"#]{assert!(parse(raw).is_err());}
    assert!(parse(r##"{"version":"1.2.0","features":["camera"],"icon":{"background":"#223344"}}"##).is_ok());
}
