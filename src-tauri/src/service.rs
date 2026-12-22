//! Standalone WebUI service. No window, tray, debug bridge or desktop control port.
use crate::{paths, webui, bridge::AppHandle};
use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool,Ordering}}};

const HELP: &str = "qgenie-server [--home ABSOLUTE_PATH] [--port 1024..65535] [--lan] [--stop-on-eof]
Defaults to loopback. Use QGENIE_WEB_TOKEN (at least 24 characters) for --lan.
Without a token, local mode generates one in data/config/webui.json.
Linux x86_64 only: --apk-kit plan or --apk-kit TICKET (accept listed licenses, install and verify).";

#[derive(Default)]
struct Options {
    home: Option<PathBuf>,
    port: Option<u16>,
    lan: bool,
    eof: bool,
    kit: Option<String>,
}

fn parse(args: impl IntoIterator<Item=String>) -> Result<Options,String> {
    let mut opts = Options::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--apk-kit" if cfg!(all(target_os="linux",target_arch="x86_64")) =>
                opts.kit = Some(it.next().ok_or(HELP)?),
            "--lan" => opts.lan = true,
            "--stop-on-eof" => opts.eof = true,
            "--port" => opts.port = Some(it.next().and_then(|s|s.parse().ok())
                .filter(|n|*n>=1024).ok_or("端口范围为 1024–65535")?),
            "--home" => opts.home = Some(it.next().map(PathBuf::from)
                .filter(|p|p.is_absolute()).ok_or("--home 需要绝对路径")?),
            _ => return Err(HELP.into()),
        }
    }
    Ok(opts)
}

fn config(mut cfg:webui::WebUiConfig, opts:&Options, token:Option<String>)
    -> Result<webui::WebUiConfig,String> {
    cfg.enabled = true;
    cfg.bind_mode = if opts.lan { "lan" } else { "local" }.into();
    if let Some(port) = opts.port { cfg.port = port; }
    cfg.external_enabled = false;
    cfg.external_allow_install = false;
    cfg.external_allow_shell = false;
    cfg.mcp_enabled = false;
    if let Some(value) = token {
        if !(24..=128).contains(&value.len()) || !value.bytes().all(|b|b.is_ascii_graphic()) {
            return Err("QGENIE_WEB_TOKEN 需要 24–128 个非空白 ASCII 字符".into());
        }
        cfg.token = value;
    } else if opts.lan {
        return Err("--lan 必须显式设置 QGENIE_WEB_TOKEN".into());
    }
    Ok(cfg)
}

static STOP: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
extern "C" fn stop(_:libc::c_int) { STOP.store(true,Ordering::Relaxed); }

pub fn server(token: Option<String>) -> Result<(),String> {
    #[cfg(target_os="linux")]
    if std::env::args().nth(1).as_deref()==Some("--apply-update") {
        return crate::update::helper();
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|s|s=="--help" || s=="-h") { println!("{HELP}"); return Ok(()); }
    let opts = parse(args)?;
    let slots = configured()?;
    let home = opts.home.clone().or_else(|| std::env::var_os("QGENIE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|p|PathBuf::from(p).join("qgenie")))
        .or_else(|| std::env::var_os("HOME").map(|p|PathBuf::from(p).join(".local/share/qgenie")))
        .filter(|p| p.is_absolute()).ok_or("请使用 --home 指定独立的数据目录")?;
    #[cfg(unix)]
    {
        rustls::crypto::ring::default_provider().install_default().map_err(|_|"TLS 初始化失败")?;
        // Process-wide policy for this standalone service, before any worker is created.
        unsafe {
            libc::umask(0o077);
            for sig in [libc::SIGTERM,libc::SIGINT] {
                if libc::signal(sig,stop as *const () as libc::sighandler_t)==libc::SIG_ERR {
                    return Err("无法安装退出通知".into());
                }
            }
        }
    }
    paths::init_with_home(home)?;
    let mut open = std::fs::OpenOptions::new();
    open.create(true).truncate(false).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.share_mode(0);
    }
    let _lock = open.open(paths::data().join("server.lock"))
        .map_err(|e|format!("无法独占服务数据目录：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // Keep the file descriptor alive until all shutdown hooks complete.
        if unsafe { libc::flock(_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("该数据目录已由其他服务使用".into());
        }
    }
    if let Some(ticket) = &opts.kit {
        return crate::downloads::prepare_kit(ticket, &STOP);
    }
    let mut cfg = config(webui::load_config(), &opts, token)?;
    if cfg.token.is_empty() {
        cfg.token = format!("{}{}",webui::generate_token(),webui::generate_token());
        let mut saved = webui::load_config();
        saved.token = cfg.token.clone();
        webui::save_config(&saved)?;
        eprintln!("访问令牌已保存至 {}",webui::config_path().display());
    }
    let app = AppHandle(Arc::new(crate::init_state()));
    crate::prepare_services();
    let status = webui::apply_config(app.clone(),cfg,false)?;
    if !status.running { return Err(status.error); }
    crate::start_services(&app);
    if !slots.is_empty() {
        if let Some(sdk) = app.0.sdk.lock().unwrap().clone() {
            for slot in slots {
                let sdk = sdk.clone();
                std::thread::spawn(move || attach(&sdk, slot));
            }
        } else {
            eprintln!("ReDroid: 请安装 adb，再重启服务");
        }
    }
    eprintln!("Qgenie WebUI listening on {}",status.bind_addr);
    #[cfg(target_os="linux")]
    if std::env::var_os("NOTIFY_SOCKET").is_some() {
        let ready=std::process::Command::new("/usr/bin/systemd-notify").arg("--ready").status();
        if !ready.is_ok_and(|s|s.success()){return Err("systemd 就绪通知失败".into());}
    }
    if opts.eof {
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            STOP.store(true,Ordering::Relaxed);
        });
    }
    while !STOP.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    for agent in app.0.agent.lock().unwrap().values() {
        if let Some(flag) = agent.cancel.lock().unwrap().as_ref() {
            flag.store(true,Ordering::Release);
        }
    }
    crate::stop_services(&app);
    Ok(())
}

// Only explicitly provisioned local endpoints. No Docker socket or system privileges.
fn slots(raw: &str) -> Result<Vec<u16>,String> {
    let mut ids = Vec::new();
    if raw.trim().is_empty() { return Ok(ids); }
    for item in raw.split(',') {
        let id = item.trim().parse::<u16>().ok().filter(|i| (1..=8).contains(i))
            .ok_or("QGENIE_REDROID_SLOTS 只允许 1–8 的编号，以逗号分隔")?;
        if !ids.contains(&id) { ids.push(id); }
    }
    Ok(ids)
}

pub(crate) fn configured() -> Result<Vec<u16>, String> {
    #[cfg(target_os="linux")]
    if crate::redroid_client::available() { return Ok(crate::redroid::slots()); }
    slots(&std::env::var("QGENIE_REDROID_SLOTS").unwrap_or_default())
}

fn endpoint(slot: u16) -> String {
    format!("127.0.0.1:{}", 15554 + slot)
}

// No Docker credentials. A listening ADB port does not imply Android is ready.
pub(crate) fn status(name: &str) -> Result<serde_json::Value, String> {
    let rem = crate::avd::find_remote(name).ok_or("绑定已变更，请刷新")?;
    let id = configured()?.into_iter().find(|&i| endpoint(i) == rem.addr)
        .ok_or("此设备不是服务配置的 ReDroid 实例")?;
    let addr = std::net::SocketAddr::from(([127,0,0,1], 15554 + id));
    let listening = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(600)).is_ok();
    Ok(serde_json::json!({"slot":id,"listening":listening,"address":rem.addr}))
}

fn attach(sdk: &crate::avd::SdkPaths, slot:u16) {
    use crate::avd;
    let addr = endpoint(slot);
    let name = format!("Redroid-{slot}");
    // Never change another binding. Provisioning is idempotent across service restarts.
    if avd::remote_name_by_addr(&addr).is_none() {
        if let Err(e) = avd::bind_remote(Some(sdk),&name,&addr,None,None) {
            eprintln!("ReDroid {slot}: {e}");
            return;
        }
    }
    for delay in [0,1,2,4,8,12,15] {
        std::thread::sleep(std::time::Duration::from_secs(delay));
        let Some(owner) = avd::remote_name_by_addr(&addr) else { return };
        if STOP.load(Ordering::Relaxed) { return; }
        if let Ok(probe) = avd::probe_remote_device(&sdk.adb,&addr) {
            if avd::remote_name_by_addr(&addr).as_deref()==Some(&owner) {
                avd::update_remote_probe(&owner,&probe);
                #[cfg(target_os="linux")]
                if crate::redroid_client::available() {
                    if let Ok(id) = std::fs::read_to_string(format!("/etc/qgenie/redroid-{slot}.id")) {
                        if let Err(e) = crate::redroid::sync_bluetooth(slot, &serde_json::json!(id.trim())) {
                            eprintln!("ReDroid {slot}: {e}");
                        }
                    }
                }
                eprintln!("ReDroid {slot}: connected");
            }
            return;
        }
    }
    eprintln!("ReDroid {slot}: 暂未上线，请在 WebUI 中手动连接");
}

#[test]
fn redroid_endpoints_are_bounded_and_opt_in() {
    assert_eq!(endpoint(1),"127.0.0.1:15555");
    assert!(status("unknown").is_err());
    assert!(slots("").unwrap().is_empty());
    assert_eq!(slots("1, 2,1").unwrap(),vec![1,2]);
    for bad in ["0","9","1,","127.0.0.1:1234","a"] { assert!(slots(bad).is_err()); }
}

#[test]
fn server_scope_is_explicit() {
    if cfg!(all(target_os="linux",target_arch="x86_64")) {
        assert!(parse(["--apk-kit".into()]).is_err());
        assert_eq!(parse(["--apk-kit".into(),"plan".into()]).unwrap().kit.as_deref(),Some("plan"));
    }
    let mut cfg = webui::WebUiConfig::default();
    cfg.bind_mode = "lan".into();
    cfg.mcp_enabled = true;
    let local = config(cfg.clone(),&Options::default(),None).unwrap();
    assert_eq!(local.bind_ip(),"127.0.0.1");
    assert!(!local.external_enabled && !local.mcp_enabled);
    let lan = parse(["--lan".into(),"--port".into(),"9111".into()]).unwrap();
    assert!(config(cfg.clone(),&lan,None).is_err());
    assert!(config(cfg.clone(),&lan,Some("short".into())).is_err());
    assert_eq!(config(cfg,&lan,Some("x".repeat(32))).unwrap().port,9111);
    assert!(parse(["--home".into(),"relative".into()]).is_err());
    assert!(parse(["--port".into(),"65536".into()]).is_err());
}
