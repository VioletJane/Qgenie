//! Linux-only adapter. Android access stays in the unprivileged service.
use crate::{access, avd, paths, preinstall, redroid_client as client};
use serde_json::{json, Value};
use std::{sync::Mutex, time::{Duration, Instant}};

static JOB: Mutex<Option<Value>> = Mutex::new(None);

fn memory() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo").ok()?.lines()
        .find_map(|s| s.strip_prefix("MemAvailable:"))?
        .split_whitespace().next()?.parse::<u64>().ok().map(|n| n / 1024)
}

pub fn slots() -> Vec<u16> {
    (1..=8).filter(|n| std::path::Path::new(&format!("/etc/qgenie/redroid-{n}.id")).is_file()).collect()
}

fn inventory() -> Result<Value, String> {
    let mut v = client::request(&json!({"action":"list"}), |_| {})?;
    v["available_mb"] = json!(memory());
    v["job"] = job();
    Ok(v)
}

fn job() -> Value {
    JOB.lock().unwrap().clone().unwrap_or(Value::Null)
}

fn note(text: &str) {
    if let Some(j) = JOB.lock().unwrap().as_mut() { j["message"] = json!(text); }
}

pub fn dispatch(sdk: Option<avd::SdkPaths>, req: Value) -> Result<Value, String> {
    let action = req["action"].as_str().ok_or("缺少操作")?;
    if action == "job" { return Ok(job()); }
    if !client::available() { return Err("未启用本机实例管理服务".into()); }
    if action == "list" { return inventory(); }
    if !matches!(action,"create"|"start"|"stop"|"restart"|"update"|"delete"|"pull"|"remove_image") {
        return Err("未知管理操作".into());
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = SEQ.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
    let mut guard = JOB.lock().unwrap();
    if guard.as_ref().is_some_and(|v| v["busy"] == true) { return Err("已有实例管理任务，请稍后重试".into()); }
    let state = json!({"id":id,"busy":true,"action":action,"message":"准备中…"});
    *guard = Some(state.clone());
    drop(guard);
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(|| apply(sdk, &req)).unwrap_or_else(|_| Err("管理任务异常中止".into()));
        if let Some(j) = JOB.lock().unwrap().as_mut() {
            j["busy"] = json!(false);
            match result {
                Err(e) => j["error"] = json!(e),
                Ok(_) => j["message"] = json!("已完成"),
            }
        }
    });
    Ok(state)
}

fn apply(sdk: Option<avd::SdkPaths>, req: &Value) -> Result<(), String> {
    let action = req["action"].as_str().unwrap();
    if matches!(action,"pull"|"remove_image") {
        return client::request(&json!({"action":action,"image":req["image"]}), note).map(|_| ());
    }
    let sdk = sdk.ok_or("缺少 ADB")?;
    let slot = req["slot"].as_u64().filter(|s| (1..=8).contains(s)).ok_or("无效实例编号")?;
    let addr = format!("127.0.0.1:{}",15554+slot);
    let name = req["name"].as_str().ok_or("缺少名称")?.trim();
    if name.is_empty() { return Err("缺少名称".into()); }
    let mut op = json!({"action":action,"slot":slot,"id":req["id"],"spec":req["spec"],"image":req["image"]});
    if let Some(value) = req.get("bluetooth") {
        op["bluetooth"] = value.clone();
    }
    if action == "create" {
        if !avd::valid_remote_name(name) || avd::find_remote(name).is_some() || avd::avd_exists(&sdk,name)
            || avd::remote_name_by_addr(&addr).is_some() { return Err("名称或实例编号已被占用，请刷新".into()); }
        let opts:preinstall::FirstBootOpts = serde_json::from_value(req["first_boot"].clone()).map_err(|_|"初始化选项无效")?;
        note("正在创建容器…");
        client::request(&op, note)?;
        let probe=avd::RemoteProbe {
            addr:addr.clone(), width:req["spec"]["width"].as_u64().unwrap_or_default() as u32,
            height:req["spec"]["height"].as_u64().unwrap_or_default() as u32,
            dpi:req["spec"]["dpi"].as_u64().unwrap_or_default() as u32,
            api:String::new(), model:"ReDroid".into(), root:false, ms:0,
        };
        avd::bind_remote(Some(&sdk),name,&addr,None,Some(&probe))?;
        let data = inventory()?;
        let row = data["instances"].as_array().and_then(|ls|ls.iter().find(|r|r["slot"]==slot)).ok_or("容器未就绪，请刷新")?;
        op["id"] = row["id"].clone();
        let dir = init_dir(&op)?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        preinstall::write_first_boot_override(&dir,&opts.normalized());
        preinstall::mark_first_boot_pending(&dir);
        if req["helper"] == true {
            std::fs::write(dir.join("helper"),b"").map_err(|e|e.to_string())?;
        }
        if req["launch"] != true { return Ok(()); }
        op = json!({"slot":slot,"id":op["id"],"action":"start"});
    }
    if avd::remote_name_by_addr(&addr).as_deref()!=Some(name) { return Err("设备绑定已变更，请刷新".into()); }
    let dir = init_dir(&op)?;
    note("正在更新容器…");
    client::request(&op, note)?;
    // Docker stopping leaves an offline TCP transport in the shared adb server.
    if matches!(action, "stop" | "delete" | "restart") {
        let _ = crate::ui::Budget::default().cap(3000).output_with_status(
            crate::host::background(&sdk.adb).args(["disconnect", &addr]));
    }
    if action=="delete" {
        if avd::remote_name_by_addr(&addr).as_deref()==Some(name) { avd::unbind_remote(name)?; }
        return Ok(());
    }
    if !matches!(op["action"].as_str(),Some("start"|"restart")) { return Ok(()); }
    note("等待 Android 启动…");
    let deadline = Instant::now()+Duration::from_secs(100);
    loop {
        if Instant::now()>=deadline { return Err("容器已启动，Android 尚未就绪，请稍后重试".into()); }
        if avd::remote_name_by_addr(&addr).as_deref()!=Some(name) { return Err("设备绑定已变更".into()); }
        if let Ok(probe) = avd::probe_remote_device(&sdk.adb,&addr) {
            let ready = crate::ui::Budget::default().cap(2500).output_with_status(
                crate::host::background(&sdk.adb).args(["-s",&addr,"shell","getprop","sys.boot_completed"]));
            if ready.is_ok_and(|o|o.status.success() && String::from_utf8_lossy(&o.stdout).trim()=="1") {
                avd::update_remote_probe(name,&probe);
                break;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let marker = format!("/etc/qgenie/redroid-{slot}.id");
    if std::fs::read_to_string(marker).unwrap_or_default().trim()!=op["id"].as_str().unwrap() {
        return Err("容器已变化，取消初始化".into());
    }
    sync_bluetooth(slot as u16, &op["id"])?;
    if dir.join("helper").is_file() {
        note("安装感知助手…");
        access::configure(&sdk.adb,&addr,access::Action::InstallAndEnable)?;
        std::fs::remove_file(dir.join("helper")).map_err(|e|e.to_string())?;
    }
    if preinstall::is_first_boot_pending(&dir) {
        preinstall::run_first_boot_setup(&sdk.adb,&addr,name,&dir,false,|s,_| note(s));
    }
    Ok(())
}

pub fn sync_bluetooth(slot: u16, id: &Value) -> Result<(), String> {
    client::request(&json!({"action":"sync_bluetooth","slot":slot,"id":id}), |_| {}).map(|_| ())
}

fn init_dir(req:&Value) -> Result<std::path::PathBuf,String> {
    let id=req["id"].as_str().filter(|s| s.len()==64 && s.bytes().all(|b| b.is_ascii_hexdigit())).ok_or("实例标识无效")?;
    Ok(paths::instances().join("redroid").join(id))
}
