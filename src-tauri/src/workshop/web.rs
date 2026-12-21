//! Only called after checking the WebUI session, server opt-in and plugin state.
use super::*;
use crate::{bridge::{AppHandle, async_runtime::block_on}, downloads::{self, android}};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) enum Reply {
    Data(Value),
    File(String, fs::File),
}

pub(crate) fn handles(cmd: &str) -> bool {
    matches!(cmd, "workshop_list" | "workshop_memory" | "workshop_preview" | "workshop_prepare"
        | "workshop_file" | "developer_status" | "developer_plan" | "developer_install"
        | "component_status" | "component_stop" | "workshop_install" | "workshop_open" | "workshop_check")
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    avd: String,
    serial: String,
    id: String,
    #[serde(default)]
    preview: bool,
}

fn on_device(app: &AppHandle, cmd: &str, args: Value) -> Result<Value, String> {
    use crate::bridge::Manager;
    let Target { avd, serial, id, preview } = serde_json::from_value(args).map_err(|_|"实例参数无效")?;
    if !crate::service::configured()?.iter().any(|s| serial == format!("127.0.0.1:{}",15554+s)) {
        return Err("请选择本机 ReDroid 实例".into());
    }
    let state = app.state::<crate::AppState>();
    let sdk = crate::checked_device(state,&avd,&serial)?;
    let (item,dir) = entry(&root()?,&id).ok_or("构建不存在")?;
    let apk = dir.join("app-debug.apk");
    if item.version.is_none() || !fs::symlink_metadata(&apk).is_ok_and(|m|m.is_file()) {
        return Err("缺少可验证的构建，请重新生成".into());
    }
    match cmd {
        "workshop_install" => block_on(workshop_install(state,avd,serial,id))?,
        "workshop_open" => {
            check_file(&item,&apk)?;
            check_installed(&item,&sdk.adb,&serial)?;
            block_on(workshop_open(state,avd,serial,id))?;
        }
        "workshop_check" => return block_on(workshop_check(app.clone(),Some(preview),None,None,None,avd,serial,id)).map(Value::String),
        _ => return Err("未知设备操作".into()),
    }
    Ok(Value::Null)
}

fn owner(session: &str, ticket: &str) -> String {
    Sha256::digest(format!("{session}:{ticket}")).iter().map(|b|format!("{b:02x}")).collect()
}

pub(crate) fn dispatch(app: &AppHandle, cmd: &str, body: &[u8], session: &str) -> Result<Reply,String> {
    if body.len() > 4096 { return Err("参数过长".into()); }
    let args: Value = serde_json::from_slice(body).map_err(|_|"参数无效")?;
    let field = |key: &str| args[key].as_str().ok_or_else(||format!("缺少 {key}"));
    let data = match cmd {
        "workshop_install" | "workshop_open" | "workshop_check" => on_device(app,cmd,args)?,
        "developer_status" => {
            let s = android::developer::developer_status();
            json!({"ready":s["ready"],"missing":s["missing"]})
        }
        "developer_plan" => block_on(android::developer::developer_plan())?,
        "developer_install" => {
            android::android_install(app.clone(),"developer".into(),field("accepted")?.into())?;
            Value::Null
        }
        "component_status" => {
            let mut s = json!(downloads::component_status());
            if s["target"] != "developer" { return Ok(Reply::Data(Value::Null)); }
            s.as_object_mut().unwrap().remove("output");
            s
        }
        "component_stop" => {
            if json!(downloads::component_status())["target"] != "developer" { return Err("没有环境任务".into()); }
            downloads::component_stop(args["cancel"].as_bool().ok_or("需要指定停止方式")?)?;
            Value::Null
        }
        "workshop_list" => json!(block_on(workshop_list())?),
        "workshop_memory" => memory(field("id")?)?,
        "workshop_preview" => json!(workshop_preview(field("id")?.into())?),
        "workshop_prepare" => {
            let id = field("id")?.to_owned();
            let mode = field("mode")?.to_owned();
            if !matches!(mode.as_str(),"debug"|"draft"|"source"|"create"|"reuse") {
                return Err("交付类型无效".into());
            }
            let password = args["password"].as_str().unwrap_or_default().to_owned();
            let ticket = format!("{}{}",crate::webui::generate_token(),crate::webui::generate_token());
            let grant = crate::providers::Grant::get(crate::plugin::WORKSHOP);
            jobs::start(owner(session,&ticket), move |dest| {
                if !grant.valid() { return Err("应用工坊已停用".into()); }
                let root = root()?;
                if mode == "draft" && id.starts_with("draft-") {
                    return export(&root,&id,dest).map(PathBuf::from);
                }
                let (item,dir) = entry(&root,&id).ok_or("构建不存在")?;
                let apk = dir.join("app-debug.apk");
                if item.version.is_none() || !fs::symlink_metadata(&apk).is_ok_and(|m|m.is_file()) {
                    return Err("缺少可验证的构建，请重新生成".into());
                }
                check_file(&item,&apk)?;
                if mode == "debug" {
                    let file = PathBuf::from(export(&root,&id,dest)?);
                    check_file(&item,&file)?;
                    return Ok(file);
                }
                android::developer::delivery::web_deliver(&dir,&item.package,&id,dest,&mode,&password)
            })?;
            json!({"ticket":ticket})
        }
        "workshop_file" => {
            if let Some((name,file)) = jobs::take(&owner(session,field("ticket")?))? {
                return Ok(Reply::File(name,file));
            }
            Value::Null
        }
        _ => return Err("未知工坊操作".into()),
    };
    Ok(Reply::Data(data))
}
