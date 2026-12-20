//! Shared lifecycle boundary for the desktop, WebUI and plugin API.
//! Device traffic and agent session ownership stay with the caller.
use crate::{avd, cast_log, preinstall, adb_run_quiet, tail_lines, platform::pid_alive};
use std::{collections::HashMap, process::{Child,Stdio}, sync::Mutex};
type Processes = Mutex<HashMap<String, Child>>;
pub(crate) struct Instances<'a>(pub &'a avd::SdkPaths);

impl Instances<'_> {
    pub fn list(&self)->Result<Vec<avd::AvdInfo>,String>{ avd::list_avds(self.0) }
    pub fn create(&self,spec:&avd::NewAvdSpec)->Result<String,String>{
        let _guard=crate::downloads::android::AVD.lock().unwrap();
        avd::create_avd(self.0,spec)
    }
    pub fn update(&self,spec:&avd::NewAvdSpec)->Result<(),String>{
        let _guard=avd::snapshots::Guard::take(&spec.name)?;
        avd::update_avd(self.0,spec)
    }
    pub fn remove_local(&self,name:&str)->Result<(),String>{
        avd::delete_avd(self.0,name)
    }
    pub fn stop(&self, processes:&Processes, name:String, expected:Option<String>)->Result<String,String>{
        let guard=avd::snapshots::Guard::take(&name)?;
        let sdk=self.0;
        if let Some(remote)=avd::find_remote(&name){
            ensure_target(expected.as_deref(), &remote.addr)?;
            avd::disconnect_remote(&sdk.adb,&remote.addr);
            return Ok(remote.addr);
        }
        let (target, serial) = resolve(&avd::list_devices(sdk)?, &name, expected.as_deref())?;
        if target == Target::Wireless {
            avd::disconnect_remote(&sdk.adb,&serial);
        } else if target == Target::Local {
            request_avd_stop(&sdk.adb,&name,&serial)?;
            if let Some(child)=processes.lock().unwrap().remove(&name){
                let sdk=sdk.clone();
                std::thread::spawn(move||{
                    let _hold=guard;
                    wait_for_snapshot(vec![(name,child)],Some(&sdk));
                });
            }
        }
        Ok(serial)
    }
    pub fn start(&self, processes:&Processes, name:String, cold:Option<bool>)->Result<String,String>{
        if !avd::valid_name(&name) {return Err("无效的实例名称".into());}
        let mut note = String::new();

        let _operation = avd::snapshots::Guard::take(&name)?;
        /* 先确认它没在跑，再动快照。
           顺序反过来的话，对一个正在运行的实例点启动会先把它的快照删掉，
           然后才返回「该实例已经在运行」——快照白丢一次。 */
        {
            let mut procs = processes.lock().unwrap();
            if let Some(c) = procs.get_mut(&name) {
                if let Ok(None) = c.try_wait() {
                    return Err("该实例已经在运行".into());
                }
            }
            procs.remove(&name);
        }

        let (emu, root, avd_home, gpu, permissive, cold_boot, snapshot_missing, image_dir) = {
            let sdk = self.0;

            check_avd_owner(sdk, &name)?;
            avd::refresh_index(sdk, &name)?;
            let image_dir = avd::images::external_dir(sdk, &name)?;
            /* 启动前先看一眼快照：
               - 写坏的就地丢掉并强制冷启动；
               - 无快照（新建实例首次启动）或 config.ini 写了 fastboot.forceColdBoot=yes
                 同样会走完整冷启动（常见 30–60 秒，期间 adb 一直 offline），
                 必须把冷启动状态与说明传给前端，避免 22 秒时被自愈误判为卡死而强杀。 */
            let mut cold_boot = cold.unwrap_or(false);
            let mut snapshot_missing = false;
            let health = avd::snapshot_health(sdk, &name);
            cast_log::event("snapshot_check", serde_json::json!({"avd":name,"health":format!("{health:?}"),
                "dirty":avd::snapshot_dir(sdk,&name).join("ram.img.dirty").exists()}));
            match health {
                avd::SnapshotHealth::Corrupt => {
                    avd::drop_snapshot(sdk, &name);
                    cold_boot = true;
                    note = "快照未通过完整性检查，已丢弃并改为冷启动".into();
                }
                avd::SnapshotHealth::Missing => {
                    cold_boot = true;
                    snapshot_missing = true;
                    if note.is_empty() {
                        note = "首次冷启动（无快照，通常需 30–60 秒）".into();
                    }
                }
                avd::SnapshotHealth::Ok => {
                    if !cold_boot && avd::force_cold_boot(sdk, &name) {
                        cold_boot = true;
                        note = "配置变更后冷启动（通常需 30–60 秒）".into();
                    }
                }
            }
            if cold_boot && note.is_empty() {
                note = "冷启动".into();
            }

            // GPU 与 SELinux 都从这台 AVD 自己的配置里取。
            // 以前这里写死 `-gpu host`，命令行参数会覆盖 config.ini，
            // 导致「兼容性测试」预设选的 swiftshader 从未生效。
            (
                sdk.emulator.clone(),
                sdk.root.clone(),
                sdk.avd_home.clone(),
                avd::gpu_arg(sdk, &name),
                avd::selinux_permissive(sdk, &name),
                cold_boot,
                snapshot_missing,
                image_dir,
            )
        };

        let mut cmd = crate::host::background(&emu);
        cmd.arg("-avd")
            .arg(&name)
            .arg("-no-window")
            .arg("-no-audio")
            .arg("-no-boot-anim")
            .arg("-gpu")
            .arg(&gpu);
        if let Some(dir) = image_dir { cmd.arg("-sysdir").arg(dir); }
        if cold_boot {
            // 不加载 quick boot 快照，从 userdata 正常启动
            cmd.arg("-no-snapshot-load");
        }
        if permissive {
            cmd.arg("-selinux").arg("permissive");
        }
        /* 让模拟器自己走宿主机代理（仅 HTTP/HTTPS；emulator -http-proxy 不支持 socks）。
           注意给的是宿主地址（127.0.0.1:7897），设备内部才需要换成 10.0.2.2。 */
        if let Some((proxy, _)) = crate::host::active_proxy() {
            let low = proxy.to_ascii_lowercase();
            if low.starts_with("http://") || low.starts_with("https://") || !low.contains("://") {
                let trimmed = proxy.trim_end_matches('/');
                if !trimmed.is_empty() {
                    cmd.arg("-http-proxy").arg(trimmed);
                }
            }
        }
        /* 残留锁：强杀（taskkill）之后进程没了但锁还在，
           emulator 会直接 FATAL 退出："Running multiple emulators with the same AVD"。
           表现是"点启动没反应、设备一直 offline"，而且看不到任何错误。

           但**不能盲清**：用户可能自己在别处起了一台，锁是活的。
           那种情况下清锁会诱导双开（两个实例共用 userdata，会把数据写坏）。
           所以先看锁里的 pid 还在不在：活着就明确拒绝，死了才清。 */
        let avd_dir = std::path::Path::new(&avd_home).join(format!("{name}.avd"));
        // 兜底：若实例首次启动（无快照且从未跑过初始化/预装），也补写待执行标记
        if snapshot_missing && !avd_dir.join(preinstall::DONE_MARKER).exists() {
            preinstall::mark_pending(&avd_dir);
        }
        if snapshot_missing && !avd_dir.join(preinstall::FIRST_BOOT_DONE_MARKER).exists() {
            preinstall::mark_first_boot_pending(&avd_dir);
        }
        // 首次启动前若配置了语言/时区，直接通过模拟器启动参数在 init 阶段预置，
        // 尽可能一次开机直接到位，减少二次重载框架概率。
        if preinstall::is_first_boot_pending(&avd_dir) {
            let fb = preinstall::effective_first_boot_opts(&avd_dir);
            if fb.language != "keep" {
                cmd.arg("-prop")
                    .arg(format!("persist.sys.locale={}", fb.language));
            }
            if fb.timezone != "keep" {
                cmd.arg("-timezone").arg(&fb.timezone);
            }
        }
        check_avd_owner(self.0, &name)?;
        for lock in ["multiinstance.lock", "hardware-qemu.ini.lock"] {
            let lp = avd_dir.join(lock);
            if lp.is_dir() {
                // hardware-qemu.ini.lock 是个目录（里面放 pid），不能按文件删
                let _ = std::fs::remove_dir_all(&lp);
            } else if lp.exists() {
                let _ = std::fs::remove_file(&lp);
            }
        }

        /* 日志落盘：以前是 Stdio::null()，模拟器一句 FATAL 就退出，
           界面只看到"点了没反应"——排查时完全没线索（我自己就因此绕了一大圈）。
           现在写到临时目录，起不来时把最后几行原样带出去。 */
        let log_dir = crate::paths::logs();
        let _ = std::fs::create_dir_all(&log_dir);
        let log_path = log_dir.join(format!("emulator-{name}.log"));
        let log_file = std::fs::File::create(&log_path).ok();
        let mut cmd2 = cmd
            .env("ANDROID_EMULATOR_WAIT_TIME_BEFORE_KILL", "90")
            .env("ANDROID_AVD_HOME", &avd_home)
            .env("ANDROID_HOME", &root)
            .env("ANDROID_SDK_ROOT", &root);
        match log_file {
            Some(f) => {
                let f2 = f.try_clone().ok();
                cmd2 = cmd2.stdout(Stdio::from(f));
                if let Some(f2) = f2 {
                    cmd2 = cmd2.stderr(Stdio::from(f2));
                }
            }
            None => {
                cmd2 = cmd2.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        let mut child = cmd2.spawn().map_err(|e| format!("启动失败: {e}"))?;

        // 模拟器因为锁/配置问题会在一秒内就退出；给一点时间好把原因抓出来
        std::thread::sleep(std::time::Duration::from_millis(1200));
        if let Ok(Some(status)) = child.try_wait() {
            let tail = tail_lines(&log_path, 6);
            let _ = std::fs::remove_file(&log_path);
            return Err(format!(
                "模拟器启动后立刻退出了（{status}）{}",
                if tail.is_empty() {
                    String::new()
                } else {
                    format!("：\n{tail}")
                }
            ));
        }

        processes.lock().unwrap().insert(name, child);
        Ok(note)
    }
}

#[derive(Debug, PartialEq)]
enum Target { Local, Wireless, Usb }

fn resolve(devices: &[avd::DeviceInfo], name: &str, expected: Option<&str>) -> Result<(Target,String),String> {
    if name.is_empty() { return Err("请选择实例".into()); }
    let mut matches = devices.iter().filter(|d| d.state == "device" &&
        (d.avd == name || d.session_key == name));
    let device = matches.next().ok_or("实例尚未上线，暂无法安全停止")?;
    if matches.next().is_some() { return Err("设备名称不唯一，请重新选择".into()); }
    ensure_target(expected, &device.serial)?;
    let target = match device.kind.as_str() {
        "emulator" if device.serial.starts_with("emulator-") && device.avd == name => Target::Local,
        "wifi" if avd::is_wireless_serial(&device.serial) => Target::Wireless,
        "usb" => Target::Usb,
        _ => return Err("设备类型或远程绑定已变化，请重新选择".into()),
    };
    Ok((target,device.serial.clone()))
}

fn ensure_target(expected:Option<&str>,actual:&str)->Result<(),String>{
    if expected.is_some_and(|s| !s.is_empty() && s!=actual){return Err("实例连接已变化，请重新选择".into())}
    Ok(())
}

pub(crate) fn check_avd_owner(sdk: &avd::SdkPaths, name: &str) -> Result<(), String> {
    let path = std::path::Path::new(&sdk.avd_home).join(format!("{name}.avd")).join("hardware-qemu.ini.lock").join("pid");
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("无法读取实例锁，请稍后重试".into()),
    };
    let pid = text.trim().parse::<u32>().map_err(|_| "实例锁尚未就绪，请稍后重试")?;
    if pid_alive(pid) {
        return Err(format!("实例正在运行或保存快照（PID {pid}），请稍后重试"));
    }
    Ok(())
}

// 模拟器自身有 90 秒保存窗口。普通退出超时只记录，不强杀仍在写盘的进程。
pub(crate) fn wait_for_snapshot(mut children: Vec<(String, Child)>, sdk: Option<&avd::SdkPaths>) {
    let started = std::time::Instant::now();
    while !children.is_empty() {
        children.retain_mut(|(name, child)| {
            let result = match child.try_wait() {
                Ok(None) if started.elapsed().as_secs() < 95 => return true,
                Ok(None) => "still_running",
                Ok(Some(status)) if status.success() => "exited",
                Ok(Some(_)) => "abnormal_exit",
                Err(_) => "unknown",
            };
            let health = sdk.map(|sdk| format!("{:?}", avd::snapshot_health(sdk, name)));
            cast_log::event("snapshot_exit", serde_json::json!({
                "avd":name, "result":result, "health":health, "wait_ms":started.elapsed().as_millis()
            }));
            false
        });
        if !children.is_empty() { std::thread::sleep(std::time::Duration::from_millis(200)); }
    }
}


pub(crate) fn request_avd_stop(adb: &str, name: &str, serial: &str) -> Result<(), String> {
    // 端口可能已被另一个实例复用，关机前再向模拟器确认一次。
    let owner = adb_run_quiet(adb, serial, &["emu", "avd", "name"])?;
    if !owner.status.success() || String::from_utf8_lossy(&owner.stdout).lines().next().map(str::trim) != Some(name) {
        return Err("实例绑定已变化或设备尚未上线，暂无法安全停止".into());
    }
    let out = adb_run_quiet(adb, serial, &["emu", "kill"])?;
    let accepted = out.status.success() && !out.stdout.starts_with(b"KO");
    cast_log::event("snapshot_stop", serde_json::json!({"avd":name, "accepted":accepted}));
    if !accepted { return Err("模拟器未接受关机请求，请稍后重试".into()); }
    Ok(())
}


#[test]
fn lifecycle_resolves_only_unambiguous_online_targets() {
    let mut d = avd::DeviceInfo { avd:"test".into(), state:"device".into(),
        kind:"emulator".into(), serial:"emulator-5554".into(), ..Default::default() };
    let local = [d.clone()];
    assert_eq!(resolve(&local,"test",None).unwrap().0,Target::Local);
    assert!(resolve(&local,"test",Some("emulator-5556")).is_err());
    d.kind = "usb".into();
    d.serial = "usb-id".into();
    d.session_key = "physical-id".into();
    assert!(resolve(&[local[0].clone(),d.clone()],"test",None).is_err());
    assert_eq!(resolve(&[d.clone()],"physical-id",None).unwrap().0,Target::Usb);
    d.state = "offline".into();
    assert!(resolve(&[d],"test",None).is_err());
}

#[test]
fn stale_binding_is_not_stopped(){
    assert!(ensure_target(Some("emulator-5554"),"emulator-5556").is_err());
    assert!(ensure_target(Some("remote:5555"),"remote:5556").is_err());
    assert!(ensure_target(None,"emulator-5554").is_ok());
}
