use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use crate::bridge::{AppHandle, Manager};

/// 与 vendor/scrcpy-server.jar 严格对应，版本不一致 server 会直接退出。
const VERSION: &str = "5.0.1";
mod connect;
const SERVER_PATH: &str = "/data/local/tmp/qgenie-cast.jar";
// 同一设备的旧握手退出前不启动新服务。不同设备可以并行，各自申请本地端口。
fn handshake_gate(serial: &str) -> Arc<std::sync::Mutex<()>> {
    use std::sync::{Mutex, OnceLock, Weak};
    type Gates = std::collections::HashMap<String, Weak<Mutex<()>>>;
    static GATES: OnceLock<Mutex<Gates>> = OnceLock::new();
    let mut gates = GATES.get_or_init(Default::default).lock().unwrap();
    gates.retain(|_, gate| gate.strong_count() != 0);
    if let Some(gate) = gates.get(serial).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(serial.to_owned(), Arc::downgrade(&gate));
    gate
}

struct Forward<'a> {
    adb: &'a str,
    serial: &'a str,
    port: u16,
}

impl Drop for Forward<'_> {
    fn drop(&mut self) {
        let cleanup = connect::Attempt { adb:self.adb,serial:self.serial,stop:&AtomicBool::new(false),
            end:std::time::Instant::now()+Duration::from_secs(2) };
        let _ = cleanup.run(&["forward","--remove",&format!("tcp:{}", self.port)]);
    }
}

fn env_u32(key: &str, def: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(def)
}

/// H.264 编码档次（传给 scrcpy 的 `video_codec_options=profile=<val>`）。
/// Auto 表示不传该项，交给设备编码器自行选择。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum H264Profile {
    #[default]
    Auto,
    Baseline,
    Main,
    High,
}

impl H264Profile {
    /// Android `MediaCodecInfo.CodecProfileLevel.AVCProfile*` 整数值。
    pub fn avc_value(self) -> Option<u32> {
        match self {
            H264Profile::Auto => None,
            H264Profile::Baseline => Some(1),
            H264Profile::Main => Some(2),
            H264Profile::High => Some(8),
        }
    }

    pub fn from_str_opt(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(H264Profile::Auto),
            "baseline" => Ok(H264Profile::Baseline),
            "main" => Ok(H264Profile::Main),
            "high" => Ok(H264Profile::High),
            other => Err(format!("不支持的 H.264 档次：{other}")),
        }
    }
}

fn def_max_size() -> u32 {
    1080
}
fn def_bitrate() -> u32 {
    4_000_000
}
fn def_true() -> bool {
    true
}

/// 画面参数（可用环境变量给初值，便于在同一个二进制上做对照实验）：
///   QGENIE_MAX_SIZE      长边上限，默认 1080
///   QGENIE_BITRATE       视频码率，默认 4 Mbps
///   QGENIE_MAX_FPS       编码帧率上限，默认 60，0=不限
///   QGENIE_H264_PROFILE  H.264 档次：auto / baseline / main / high
///
/// 这三个值以前每次启动都从环境变量现读，等于编译期常量。现在做成运行时可改的，
/// 「画面设置」窗口改完立刻生效（重连一次投屏），不用重启程序、也不用改环境变量。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VideoOpts {
    /// 长边上限（像素）。scrcpy 的 max_size 限制的是**长边**
    #[serde(default = "def_max_size")]
    pub max_size: u32,
    /// 编码帧率上限，0 = 不限
    #[serde(default)]
    pub max_fps: u32,
    /// 视频码率，bps
    #[serde(default = "def_bitrate")]
    pub bitrate: u32,
    /// 只读：不给 control 通道，鼠标点击不会传到设备
    #[serde(default)]
    pub readonly: bool,
    /// 在设备上打开「显示触摸点」（开发者选项里的那个）
    #[serde(default)]
    pub show_touches: bool,
    /// 推送音频（opus，走第二条连接）
    #[serde(default)]
    pub audio: bool,
    /// 虚拟键盘（UHID）：把宿主伪装成物理键盘，输入法会认它，中文拼音能正常打
    #[serde(default)]
    pub uhid: bool,
    /// 关闭系统动画（窗口/过渡/Animator 三个 scale 置 0）
    #[serde(default)]
    pub no_anim: bool,
    /// 低延迟：把关键帧间隔压到 1 秒（默认约 8–10 秒）。
    /// 首帧更快、断流后恢复更快，代价是同样的画面要多发几个 I 帧。
    /// 实测：16 秒内关键帧从 2 个变成 16 个，码率没明显变化。
    #[serde(default)]
    pub low_latency: bool,
    /// H.264 编码档次：auto（不传）/ baseline(1) / main(2) / high(8)
    #[serde(default)]
    pub h264_profile: H264Profile,
    /// 真机投屏时保持常亮（默认开启：传给 scrcpy stay_awake=true + power_on=true + cleanup=true，断开自动恢复）
    #[serde(default = "def_true")]
    pub stay_awake: bool,
    /// 真机投屏时熄灭手机物理屏幕（省电防烧屏，投屏与触控照常；需非只读模式）
    #[serde(default)]
    pub turn_screen_off: bool,
    /// 断开投屏时自动锁屏/熄灭真机屏幕（传给 scrcpy power_off_on_close=true）
    #[serde(default)]
    pub power_off_on_close: bool,
}

fn sanitize_opts(mut o: VideoOpts) -> VideoOpts {
    o.max_size = o.max_size.clamp(240, 4096);
    o.max_fps = o.max_fps.min(120);
    o.bitrate = o.bitrate.clamp(500_000, 50_000_000);
    o
}

/// 落盘位置和 agent.json 同一个目录，便于一起备份/排查。
fn opts_path() -> std::path::PathBuf {
    crate::paths::config().join("stream.json")
}

fn parse_opts_file(path: &std::path::Path) -> Option<VideoOpts> {
    let txt = std::fs::read_to_string(path).ok()?;
    let trimmed = txt.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<VideoOpts>(trimmed).ok().map(sanitize_opts)
}

fn backup_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    std::path::PathBuf::from(os)
}

fn temp_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".tmp.{}", std::process::id()));
    std::path::PathBuf::from(os)
}

/// 读配置：主文件损坏/截断时自动从 `.bak` 恢复，避免强杀或偶发写中断导致设置静默重置为默认。
fn load_from(path: &std::path::Path) -> Option<VideoOpts> {
    if let Some(o) = parse_opts_file(path) {
        return Some(o);
    }
    let bak = backup_path(path);
    if let Some(o) = parse_opts_file(&bak) {
        eprintln!("[scrcpy] stream.json 损坏或为空，已从备份恢复");
        let _ = save_to(path, &o);
        return Some(o);
    }
    None
}

/// 原子持久化：先写 `.tmp` 并 flush/sync_all，再把旧的有效主文件备份为 `.bak`，最后原子替换主文件。
fn save_to(path: &std::path::Path, o: &VideoOpts) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let json = serde_json::to_string_pretty(o).map_err(|e| format!("序列化画面设置失败: {e}"))?;
    let tmp = temp_path(path);
    {
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("创建临时配置文件失败: {e}"))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("写入临时配置文件失败: {e}"))?;
        let _ = f.sync_all();
    }
    // 只有当前主文件本身合法时才覆盖 .bak，避免把坏文件写进备份
    if parse_opts_file(path).is_some() {
        let _ = std::fs::copy(path, backup_path(path));
    }
    // Windows 下 std::fs::rename 调 MoveFileExW(REPLACE_EXISTING)，偶发杀软短锁重试一次
    if let Err(e1) = std::fs::rename(&tmp, path) {
        std::thread::sleep(Duration::from_millis(25));
        if let Err(e2) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("保存画面设置失败: {e1} / {e2}"));
        }
    }
    // 首次保存成功后也同步一份 .bak，确保任何时刻都有冷备
    let bak = backup_path(path);
    if !bak.exists() {
        let _ = std::fs::copy(path, bak);
    }
    Ok(())
}

fn load_saved() -> Option<VideoOpts> {
    load_from(&opts_path())
}

fn save(o: &VideoOpts) -> Result<(), String> {
    save_to(&opts_path(), o)
}

static OPTS: std::sync::OnceLock<std::sync::Mutex<VideoOpts>> = std::sync::OnceLock::new();

fn opts_cell() -> &'static std::sync::Mutex<VideoOpts> {
    OPTS.get_or_init(|| {
        // 先读上次保存的，没有才用环境变量/默认值
        let saved = load_saved().unwrap_or(VideoOpts {
            max_size: env_u32("QGENIE_MAX_SIZE", def_max_size()),
            max_fps: std::env::var("QGENIE_MAX_FPS")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(60),
            bitrate: env_u32("QGENIE_BITRATE", def_bitrate()),
            readonly: false,
            show_touches: true,
            audio: false,
            uhid: false,
            no_anim: true,
            low_latency: false,
            h264_profile: std::env::var("QGENIE_H264_PROFILE")
                .ok()
                .and_then(|v| H264Profile::from_str_opt(&v).ok())
                .unwrap_or_default(),
            stay_awake: true,
            turn_screen_off: false,
            power_off_on_close: false,
        });
        std::sync::Mutex::new(saved)
    })
}

/// 只读模式下 control 通道不写任何东西：server 那边根本没开 control，
/// 硬发只会换来断流。
pub fn is_readonly() -> bool {
    opts().readonly
}

pub fn opts() -> VideoOpts {
    *opts_cell().lock().unwrap()
}

/// 改参数。夹在合理范围内：越界值会让 scrcpy server 直接起不来，
/// 而那种失败在日志里只表现为「连不上」，很难往回追。
pub fn set_opts(o: VideoOpts) -> Result<VideoOpts, String> {
    if !(240..=4096).contains(&o.max_size) {
        return Err("长边上限要在 240–4096 之间".into());
    }
    if o.max_fps > 120 {
        return Err("帧率上限最多 120".into());
    }
    if !(500_000..=50_000_000).contains(&o.bitrate) {
        return Err("码率要在 0.5–50 Mbps 之间".into());
    }
    let mut g = opts_cell().lock().unwrap();
    save(&o)?;
    *g = o;
    Ok(*g)
}


/// 把 server 嵌进二进制，避免运行时找不到文件；首次使用时落到临时目录。
static SERVER_JAR: &[u8] = include_bytes!("../../vendor/scrcpy-server.jar");

fn jar_path() -> Result<std::path::PathBuf,String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _lock=LOCK.lock().unwrap();
    let dir=crate::paths::cache();
    let p=dir.join("scrcpy-server.jar");
    if std::fs::read(&p).ok().as_deref()!=Some(SERVER_JAR) {
        std::fs::create_dir_all(&dir).and_then(|_|std::fs::write(&p, SERVER_JAR))
            .map_err(|e|format!("[fatal] 写入投屏组件失败: {e}"))?;
    }
    Ok(p)
}

#[derive(Clone, serde::Serialize)]
pub struct StreamMeta {
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, serde::Serialize)]
pub struct ScPacket {
    pub config: bool,
    pub key: bool,
    pub data: String,
}

/* ---------- PERF 打点（仅 QGENIE_PERF 环境变量存在时落盘） ---------- */

static TRACE: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

fn trace_on() -> bool {
    std::env::var_os("QGENIE_PERF").is_some()
}

fn trace_write(line: &str) {
    if !trace_on() {
        return;
    }
    let mut g = match TRACE.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if g.is_none() {
        let dir = crate::paths::logs();
        let _ = std::fs::create_dir_all(&dir);
        *g = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("t_pkt.log"))
            .ok();
    }
    if let Some(f) = g.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

fn now_us() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0)
}

/// 给链路任意环节打一个时间戳，tag 用单字母区分（T=触摸写入完成）。
pub fn trace_mark(tag: &str) {
    trace_write(&format!("{tag} {}\n", now_us()));
}

/// 每次开流前清空上轮记录。
pub fn trace_reset() {
    if !trace_on() {
        return;
    }
    if let Ok(mut g) = TRACE.lock() {
        *g = None;
    }
    let _ = std::fs::remove_file(crate::paths::logs().join("t_pkt.log"));
}

/// 读满 buf，并正确区分「暂时没数据」和「流断了」。
///
/// 实测（spike/eof_probe.py）：
///   · 画面静止时 scrcpy **一个字节都不发**（6 秒只收到 1 个 12 字节会话包），
///     所以任何「N 秒没数据就当断流」的判据都会误杀——静止 ≠ 死亡。
///   · 设备端 server 一死，宿主这侧的 video/control socket 立刻 EOF（read 返回 0），
///     所以断流检测只需要看 EOF / 真实 IO 错误。
/// 读超时依然当「继续等」，只是为了让 stop 能及时生效。
fn read_full(s: &mut TcpStream, buf: &mut [u8], stop: &AtomicBool) -> bool {
    let mut off = 0;
    while off < buf.len() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        match s.read(&mut buf[off..]) {
            Ok(0) => return false,
            Ok(n) => off += n,
            Err(e) => match e.kind() {
                std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::Interrupted => continue,
                _ => return false,
            },
        }
    }
    true
}

/// 每次请求只尝试一次。可选控制通道严格遵守同一份设置快照。
pub fn start(
    app: AppHandle, adb: String, serial: String, stream_id:u64,
    stop:Arc<AtomicBool>, local:bool, end:std::time::Instant, trace:&crate::cast_log::Trace,
) -> Result<(TcpStream,Option<TcpStream>),String> {
    let attempt=connect::Attempt{adb:&adb,serial:&serial,stop:&stop,end};
    let gate=handshake_gate(&serial);
    let _guard=loop{
        match gate.try_lock(){
            Ok(g)=>break g,
            Err(std::sync::TryLockError::WouldBlock)=>attempt.wait(40)?,
            Err(_)=>return Err("投屏连接锁异常".into())
        }
    };
    let channel=format!("{serial}@{stream_id}");
    crate::ws_stream::bus().clear_serial(&channel);
    let o=opts();
    trace_mark(&format!("CFG {} {} {}",o.max_size,o.bitrate,o.max_fps));
    let (connect::Channels{video:stream,audio,ctrl,codec:codec_str},server)=connect::open(&attempt,stream_id,local,&o,trace)?;
    attempt.check()?;
    trace.mark("handshake", serde_json::json!({"codec":codec_str,"audio":o.audio,"readonly":o.readonly}));
    let handle=stream.try_clone().map_err(|e|e.to_string())?;
    /* 音频读线程：4 字节 codec 名 → 之后就是和视频一样的 12 字节包头。
       包结构复用同一套解析，只是写进 audio 队列。 */
    if let Some(mut a) = audio {
        let app2 = app.clone();
        let audio_channel = channel.clone();
        let stop2 = stop.clone();
        let my_serial_a = serial.clone();
        std::thread::spawn(move || {
            let mut ac = [0u8; 4];
            if !read_full(&mut a, &mut ac, &stop2) {
                return;
            }
            let acodec = String::from_utf8_lossy(&ac).trim().to_string();
            if let Some(st) = app2.try_state::<crate::AppState>() {
                if let Ok(mut g) = st.streams.lock() {
                    if let Some(sess) = g.get_mut(&my_serial_a).filter(|s| s.accepts(stream_id)) {
                        sess.acodec = acodec.clone();
                    }
                }
            }
            crate::emit_both(&app2, "sc-acodec", serde_json::json!({"serial":my_serial_a,"streamId":stream_id,"codec":acodec}));

            let mut hdr = [0u8; 12];
            let mut buf: Vec<u8> = Vec::with_capacity(8192);
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                if !read_full(&mut a, &mut hdr, &stop2) {
                    break;
                }
                let config = hdr[0] & 0x40 != 0;
                let size = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
                if size == 0 || size > 1024 * 1024 {
                    break;
                }
                buf.resize(size, 0);
                if !read_full(&mut a, &mut buf, &stop2) {
                    break;
                }
                // 直接通过本地二进制 WebSocket 推送原始 Opus 字节（零 Base64 / 零轮询）
                crate::ws_stream::bus().publish_audio(&audio_channel, config, &buf);
            }
        });
    }

    trace_reset();

    // 读线程要知道自己属于哪个 serial，才能把包写进对应实例的槽
    let my_serial = serial.clone();
    std::thread::spawn(move || {
        let _server = server;
        let mut s = stream;
        let mut meta = StreamMeta {
            codec: codec_str,
            width: 0,
            height: 0,
        };
        let mut hdr = [0u8; 12];
        let mut buf: Vec<u8> = Vec::with_capacity(512 * 1024);

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }

            // 静止时可能几分钟没有数据；EOF / IO 错误才表示流断了
            if !read_full(&mut s, &mut hdr, &stop) {
                break;
            }

            // MSB=1 是会话包（分辨率变化时下发），MSB=0 是媒体包
            if hdr[0] & 0x80 != 0 {
                meta.width = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                meta.height = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                if let Some(st) = app.try_state::<crate::AppState>() {
                    if let Ok(mut g) = st.streams.lock() {
                        if let Some(sess) = g.get_mut(&my_serial).filter(|s| s.accepts(stream_id)) {
                            sess.meta = Some(meta.clone());
                        }
                    }
                }
                crate::emit_both(&app, "sc-meta", serde_json::json!({"serial":my_serial,"streamId":stream_id,"meta":meta}));
                crate::ws_stream::bus().publish_meta(&channel, meta.width, meta.height);
                continue;
            }

            let config = hdr[0] & 0x40 != 0;
            let key = hdr[0] & 0x20 != 0;
            let size = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;

            if size == 0 || size > 16 * 1024 * 1024 {
                break;
            }

            buf.resize(size, 0);
            if !read_full(&mut s, &mut buf, &stop) {
                break;
            }

            if trace_on() {
                // hdr[0..8] 是打包了标志位的 u64 pts（设备侧 CLOCK_MONOTONIC，微秒）
                let p = u64::from_be_bytes([
                    hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
                ]) & 0x3FFF_FFFF_FFFF_FFFF;
                trace_write(&format!(
                    "P {} {} {} {} {}\n",
                    now_us(),
                    size,
                    key as u8,
                    p,
                    config as u8
                ));
            }

            // 直接通过本地二进制 WebSocket 推送原始 H.264 字节（零 Base64、零 JSON、零轮询空转）
            crate::ws_stream::bus().publish_video(&channel, config, key, &buf);

        }

        // 读线程退出 = 这条流已死（EOF 或 IO 错误）；前端既能收事件，也能查这一槽的标志
        if let Some(st) = app.try_state::<crate::AppState>() {
            if let Ok(mut g) = st.streams.lock() {
                if let Some(sess) = g.get_mut(&my_serial).filter(|s| s.accepts(stream_id)) {
                    sess.dead = true;
                }
            }
        }
        crate::ws_stream::bus().clear_serial(&channel);
        if !stop.load(Ordering::Relaxed) {
            crate::emit_both(&app, "sc-lost", serde_json::json!({
                "serial": my_serial, "streamId": stream_id
            }));
        }
    });

    Ok((handle, ctrl))
}

pub fn shutdown(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
}

/* ---------- control 通道：触摸与滚动 ----------
   协议为大端。触摸消息固定 32 字节：
   type(1)=2 | action(1) | pointer_id(u64) | x(i32) | y(i32)
   | screen_w(u16) | screen_h(u16) | pressure(u16) | action_button(u32) | buttons(u32)
   坐标基于视频帧尺寸（486×1080），不是设备物理分辨率，由 server 负责换算。
*/

pub fn send_touch(
    ctrl: &mut TcpStream,
    action: u8,
    x: i32,
    y: i32,
    w: u16,
    h: u16,
) -> std::io::Result<()> {
    // 0=DOWN 1=UP 2=MOVE 3=CANCEL，抬起和取消时压力归零。
    if is_readonly() {
        return Ok(());
    }
    let pressure: u16 = if matches!(action, 1 | 3) { 0 } else { 0xffff };
    let mut buf = Vec::with_capacity(32);
    buf.push(2u8);
    buf.push(action);
    buf.extend_from_slice(&0u64.to_be_bytes());
    buf.extend_from_slice(&x.to_be_bytes());
    buf.extend_from_slice(&y.to_be_bytes());
    buf.extend_from_slice(&w.to_be_bytes());
    buf.extend_from_slice(&h.to_be_bytes());
    buf.extend_from_slice(&pressure.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/* ---------- control 通道：键盘与剪贴板 ----------
   消息编号沿用上游 scrcpy（已用 send_touch 的 type=2 对齐验证过）：
   0 = INJECT_KEYCODE, 1 = INJECT_TEXT, 9 = SET_CLIPBOARD
   载荷都是大端。
*/

// 修饰键位：和 Android 的 AMETA_* 对齐
pub const META_SHIFT: u32 = 0x01;
pub const META_ALT: u32 = 0x02;
pub const META_CTRL: u32 = 0x1000;

/// 注入按键。action: 0=按下 1=抬起；meta 是修饰键位掩码。
/// 一次完整按键要发按下+抬起两条，否则设备侧会认为键一直按着。
pub fn send_keycode(
    ctrl: &mut TcpStream,
    action: u8,
    code: u32,
    repeat: u32,
    meta: u32,
) -> std::io::Result<()> {
    if is_readonly() {
        return Ok(());
    }
    let mut buf = Vec::with_capacity(14);
    buf.push(0u8);
    buf.push(action);
    buf.extend_from_slice(&code.to_be_bytes());
    buf.extend_from_slice(&repeat.to_be_bytes());
    buf.extend_from_slice(&meta.to_be_bytes());
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/// 注入文本。注意：只对 ASCII 可靠——非 ASCII 字符过不了 KeyCharacterMap，
/// 中文请走剪贴板（见 send_clipboard）。
pub fn send_text(ctrl: &mut TcpStream, text: &str) -> std::io::Result<()> {
    if is_readonly() {
        return Ok(());
    }
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(5 + bytes.len());
    buf.push(1u8);
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/// 写设备剪贴板。paste=true 时 server 会顺手触发一次粘贴——
/// 这是中文输入的唯一可靠路子（文本注入过不了字符映射）。
pub fn send_clipboard(ctrl: &mut TcpStream, seq: u64, text: &str, paste: bool) -> std::io::Result<()> {
    if is_readonly() {
        return Ok(());
    }
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(14 + bytes.len());
    buf.push(9u8);
    buf.extend_from_slice(&seq.to_be_bytes());
    buf.push(if paste { 1 } else { 0 });
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/* ---------- control 通道：UHID 虚拟键盘 ----------
   设备侧通过 /dev/uhid 把自己的内核输入设备注册出来，系统会把它当成真的物理键盘。
   和注入（injectInputEvent）的区别：输入法认它是硬件键盘，拼音输入正常。
   实测：创建后 /proc/bus/input/devices 多出一个 "Qgenie Virtual Keyboard"，
   getevent 能看到 KEY_A DOWN/UP。

   消息：12=CREATE( id u16, vendor u16, product u16, name(len u8+utf8), desc(len u16+bytes) )
        13=INPUT ( id u16, len u16, 8 字节报告 )
        14=DESTROY( id u16 )
*/

/// 标准 HID 键盘报告描述符（boot keyboard，63 字节）
pub const KBD_DESC: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7,
    0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01,
    0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01,
    0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65,
    0x81, 0x00, 0xC0,
];

pub fn uhid_create(ctrl: &mut TcpStream, id: u16, name: &str) -> std::io::Result<()> {
    let n = name.as_bytes();
    let mut buf = Vec::with_capacity(12 + n.len() + KBD_DESC.len());
    buf.push(12u8);
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&0x1234u16.to_be_bytes()); // vendor
    buf.extend_from_slice(&0x5678u16.to_be_bytes()); // product
    buf.push(n.len() as u8);
    buf.extend_from_slice(n);
    buf.extend_from_slice(&(KBD_DESC.len() as u16).to_be_bytes());
    buf.extend_from_slice(&KBD_DESC);
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/// 发一份 8 字节键盘报告（修饰键, 保留, 六个键码）
pub fn uhid_input(ctrl: &mut TcpStream, id: u16, report: &[u8; 8]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(13);
    buf.push(13u8);
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&8u16.to_be_bytes());
    buf.extend_from_slice(report);
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

pub fn uhid_destroy(ctrl: &mut TcpStream, id: u16) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(3);
    buf.push(14u8);
    buf.extend_from_slice(&id.to_be_bytes());
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/// v: 垂直滚动量，正数向内容上方滚（手指上滑）
pub fn send_scroll(
    ctrl: &mut TcpStream,
    x: i32,
    y: i32,
    w: u16,
    h: u16,
    v: i16,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(21);
    buf.push(3u8);
    buf.extend_from_slice(&x.to_be_bytes());
    buf.extend_from_slice(&y.to_be_bytes());
    buf.extend_from_slice(&w.to_be_bytes());
    buf.extend_from_slice(&h.to_be_bytes());
    buf.extend_from_slice(&0i16.to_be_bytes());
    buf.extend_from_slice(&v.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/// 控制设备物理屏幕开关（scrcpy 3.x+ TYPE_SET_DISPLAY_POWER = 10，1 字节布尔 0=熄屏 / 1=亮屏）。
/// 熄灭真机物理屏后 H.264 视频编码与触摸注入仍继续运行，适合长时投屏省电与防烧屏。
pub fn send_display_power(ctrl: &mut TcpStream, on: bool) -> std::io::Result<()> {
    if is_readonly() {
        return Ok(());
    }
    let buf = [10u8, if on { 1u8 } else { 0u8 }];
    ctrl.write_all(&buf)?;
    ctrl.flush()
}

/// 拼接 scrcpy server 启动参数。
/// 真机开启常亮 / 熄屏投屏 / 断开锁屏时自动启用 `cleanup=true`，确保断开或异常退出后由设备侧
/// CleanUp 进程自动恢复手机原本的 `stay_on_while_plugged_in` 与亮屏状态。
pub(crate) fn build_server_args(o: &VideoOpts, is_emulator: bool) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(14);
    parts.push("tunnel_forward=true".into());
    parts.push(format!("audio={}", if o.audio { "true" } else { "false" }));
    let ctrl_on = !o.readonly;
    parts.push(format!("control={}", if ctrl_on { "true" } else { "false" }));
    parts.push("clipboard_autosync=true".into());
    let need_power_cleanup =
        !is_emulator && ctrl_on && (o.stay_awake || o.turn_screen_off || o.power_off_on_close);
    parts.push(format!(
        "cleanup={}",
        if need_power_cleanup { "true" } else { "false" }
    ));
    if ctrl_on {
        // 连接时若真机处于熄屏态自动唤醒，避免 H.264 编码器长时间不出首帧
        parts.push("power_on=true".into());
    }
    if !is_emulator && ctrl_on && o.stay_awake {
        parts.push("stay_awake=true".into());
    }
    if !is_emulator && ctrl_on && o.power_off_on_close {
        parts.push("power_off_on_close=true".into());
    }
    parts.push(format!("max_size={}", o.max_size));
    if o.max_fps > 0 {
        parts.push(format!("max_fps={}", o.max_fps));
    }
    parts.push(format!("video_bit_rate={}", o.bitrate));
    let codec_opts = build_video_codec_options(o);
    if !codec_opts.is_empty() {
        parts.push(codec_opts.trim().to_string());
    }
    parts.push("log_level=error".into());
    parts.join(" ")
}

/// 拼接 scrcpy 的 `video_codec_options=... ` 参数片段（多选项以逗号分隔）。
/// 不让用户输入原始字符串，避免键名或类型写错时被编码器静默忽略。
pub(crate) fn build_video_codec_options(o: &VideoOpts) -> String {
    let mut parts: Vec<String> = Vec::new();
    if o.low_latency {
        parts.push("i-frame-interval:float=1".into());
    }
    if let Some(p) = o.h264_profile.avc_value() {
        parts.push(format!("profile={p}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("video_codec_options={} ", parts.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 同设备握手互斥且不同设备不互相阻塞() {
        let a = handshake_gate("a");
        let _held = a.lock().unwrap();
        assert!(handshake_gate("a").try_lock().is_err());
        assert!(handshake_gate("b").try_lock().is_ok());
    }

    fn sample_opts() -> VideoOpts {
        VideoOpts {
            max_size: 1080,
            max_fps: 30,
            bitrate: 2_000_000,
            readonly: false,
            show_touches: false,
            audio: false,
            uhid: false,
            no_anim: false,
            low_latency: false,
            h264_profile: H264Profile::Auto,
            stay_awake: true,
            turn_screen_off: false,
            power_off_on_close: false,
        }
    }

    #[test]
    fn 视频编码参数按低延迟与h264档次正确拼接() {
        let mut o = sample_opts();
        assert_eq!(build_video_codec_options(&o), "");

        o.h264_profile = H264Profile::Baseline;
        assert_eq!(build_video_codec_options(&o), "video_codec_options=profile=1 ");

        o.h264_profile = H264Profile::Main;
        assert_eq!(build_video_codec_options(&o), "video_codec_options=profile=2 ");

        o.h264_profile = H264Profile::High;
        o.low_latency = true;
        assert_eq!(
            build_video_codec_options(&o),
            "video_codec_options=i-frame-interval:float=1,profile=8 "
        );
    }

    #[test]
    fn 旧版stream_json缺省h264档次时反序列化兼容为auto() {
        let legacy = r#"{"max_size":1080,"max_fps":30,"bitrate":2000000,"readonly":false,"show_touches":true,"audio":false,"uhid":true,"no_anim":true,"low_latency":false}"#;
        let o: VideoOpts = serde_json::from_str(legacy).expect("旧版 stream.json 应可正常反序列化");
        assert_eq!(o.h264_profile, H264Profile::Auto);
        assert!(o.stay_awake, "旧版 stream.json 升级后应默认开启真机保持常亮");
        assert!(!o.turn_screen_off);
        assert!(!o.power_off_on_close);
        assert_eq!(H264Profile::from_str_opt("Baseline").unwrap(), H264Profile::Baseline);
        assert!(H264Profile::from_str_opt("unknown").is_err());
    }

    #[test]
    fn 真机与模拟器的scrcpy电源参数正确拼接() {
        let mut o = sample_opts();
        let emu_args = build_server_args(&o, true);
        assert!(emu_args.contains("cleanup=false"));
        assert!(!emu_args.contains("stay_awake=true"));
        assert!(emu_args.contains("power_on=true"));

        let phy_args = build_server_args(&o, false);
        assert!(phy_args.contains("cleanup=true"));
        assert!(phy_args.contains("stay_awake=true"));
        assert!(phy_args.contains("power_on=true"));
        assert!(!phy_args.contains("power_off_on_close=true"));

        o.power_off_on_close = true;
        let phy_lock = build_server_args(&o, false);
        assert!(phy_lock.contains("power_off_on_close=true"));

        o.readonly = true;
        let ro_args = build_server_args(&o, false);
        assert!(ro_args.contains("control=false"));
        assert!(ro_args.contains("cleanup=false"));
        assert!(!ro_args.contains("stay_awake=true"));
        assert!(!ro_args.contains("power_off_on_close=true"));
    }

    #[test]
    fn 画面设置原子落盘并在主文件损坏时从备份自愈() {
        let dir = std::env::temp_dir().join(format!("qgenie-stream-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("stream.json");

        let mut v1 = sample_opts();
        v1.max_size = 720;
        v1.max_fps = 30;
        v1.bitrate = 2_500_000;
        v1.h264_profile = H264Profile::Baseline;
        save_to(&p, &v1).expect("首次保存应成功");
        assert_eq!(load_from(&p), Some(v1));

        let mut v2 = v1;
        v2.bitrate = 3_000_000;
        v2.show_touches = true;
        save_to(&p, &v2).expect("二次保存应成功并更新备份");
        assert_eq!(load_from(&p), Some(v2));

        // 模拟强杀导致主文件被截断/写坏：应自动从 .bak 恢复而不是回退成 8Mbps 默认值
        std::fs::write(&p, "{broken").unwrap();
        let recovered = load_from(&p).expect("应从 .bak 恢复配置");
        assert_eq!(recovered, v1);
        assert_eq!(parse_opts_file(&p), Some(v1), "恢复后应自动修好主文件");

        // 缺省关键字段的半残 JSON 也应保留已有字段而非整体失败
        std::fs::write(&p, r#"{"bitrate": 2000000, "low_latency": true}"#).unwrap();
        let partial = load_from(&p).expect("部分字段应兼容补全");
        assert_eq!(partial.bitrate, 2_000_000);
        assert!(partial.low_latency);
        assert_eq!(partial.max_size, 1080);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
