//! Standalone WebUI service. No window, tray, debug bridge or desktop control port.
use crate::{paths, webui, bridge::AppHandle};
use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool,Ordering}}};

const HELP: &str = "qgenie-server [--home ABSOLUTE_PATH] [--port 1024..65535] [--lan] [--stop-on-eof]
Defaults to loopback. Use QGENIE_WEB_TOKEN (at least 24 characters) for --lan.
Without a token, local mode generates one in data/config/webui.json.";

#[derive(Default)]
struct Options {
    home: Option<PathBuf>,
    port: Option<u16>,
    lan: bool,
    eof: bool,
}

fn parse(args: impl IntoIterator<Item=String>) -> Result<Options,String> {
    let mut opts = Options::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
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

pub fn server() -> Result<(),String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|s|s=="--help" || s=="-h") { println!("{HELP}"); return Ok(()); }
    let opts = parse(args)?;
    let slots = slots(&std::env::var("QGENIE_REDROID_SLOTS").unwrap_or_default())?;
    // Read environment before starting workers. Service credentials never go to child programs.
    let token = std::env::var("QGENIE_WEB_TOKEN").ok();
    std::env::remove_var("QGENIE_WEB_TOKEN");
    let home = opts.home.clone().or_else(|| std::env::var_os("QGENIE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|p|PathBuf::from(p).join("qgenie")))
        .or_else(|| std::env::var_os("HOME").map(|p|PathBuf::from(p).join(".local/share/qgenie")))
        .filter(|p| p.is_absolute()).ok_or("请使用 --home 指定独立的数据目录")?;
    std::env::set_var("QGENIE_HOME",&home);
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
    let mut cfg = config(webui::load_config(), &opts, token)?;
    paths::init()?;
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

fn attach(sdk: &crate::avd::SdkPaths, slot:u16) {
    use crate::avd;
    let addr = format!("127.0.0.1:{}", 15554+slot);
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
                eprintln!("ReDroid {slot}: connected");
            }
            return;
        }
    }
    eprintln!("ReDroid {slot}: 暂未上线，请在 WebUI 中手动连接");
}

#[test]
fn redroid_endpoints_are_bounded_and_opt_in() {
    assert!(slots("").unwrap().is_empty());
    assert_eq!(slots("1, 2,1").unwrap(),vec![1,2]);
    for bad in ["0","9","1,","127.0.0.1:1234","a"] { assert!(slots(bad).is_err()); }
}

#[test]
fn server_scope_is_explicit() {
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
