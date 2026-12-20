//! 每次调用只建立一条流。重试由舞台统一计数。
use super::{Forward, VideoOpts, SERVER_JAR, SERVER_PATH, VERSION};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn handshake_timeout(local: bool) -> Duration {
    Duration::from_secs(if local { 10 } else { 15 })
}

pub(super) struct Attempt<'a> {
    pub adb: &'a str,
    pub serial: &'a str,
    pub stop: &'a AtomicBool,
    pub end: Instant,
}

fn failure(msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    let permanent = [
        "unauthorized", "permission denied", "securityexception", "version mismatch",
        "does not match", "not authorized", "no space left", "unknown option",
    ];
    let kind = if permanent.iter().any(|s| lower.contains(s)) {
        "[fatal] "
    } else if lower.contains("device offline") || lower.contains("device '") && lower.contains("not found") {
        "[offline] "
    } else {
        ""
    };
    format!("{kind}{}", msg.trim().chars().take(320).collect::<String>())
}

impl Attempt<'_> {
    pub fn check(&self) -> Result<(), String> {
        if self.stop.load(Ordering::Relaxed) {
            Err("已取消".into())
        } else if Instant::now() >= self.end {
            Err("投屏连接超时".into())
        } else {
            Ok(())
        }
    }

    pub fn wait(&self, ms: u64) -> Result<(), String> {
        let until = Instant::now() + Duration::from_millis(ms);
        loop {
            self.check()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() { return Ok(()); }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    // 仅执行短输出的探测、push、forward 命令。超时或取消只结束本次 adb 客户端。
    pub fn run(&self, args: &[&str]) -> Result<String, String> {
        self.check()?;
        let mut child = crate::host::background(self.adb)
            .args(["-s", self.serial]).args(args)
            .stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("[fatal] 启动 ADB 失败: {e}"))?;
        loop {
            let error = match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => match self.wait(25) {
                    Ok(()) => continue,
                    Err(e) => e,
                },
                Err(e) => e.to_string(),
            };
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() {
            return Err(failure(&format!("ADB {}: {} {}", args[0], String::from_utf8_lossy(&out.stderr), text)));
        }
        Ok(text.trim().to_owned())
    }

    fn prepare(&self, local: bool, no_anim: bool, trace: &crate::cast_log::Trace) -> Result<(), String> {
        // 将显示服务探测与缓存校验合并为一次远程往返。只写入与偏好不同的动画设置。
        let anim = if local || no_anim {
            let v = if no_anim { 0 } else { 1 };
            format!("for k in window_animation_scale transition_animation_scale animator_duration_scale; do \
                     case $(settings get global $k) in {v}|{v}.0) ;; *) settings put global $k {v} ;; esac; done;")
        } else {
            String::new()
        };
        // 开机时优先等待系统完成初始化。只轮询轻量属性，不重复读写动画设置。
        let boot = r#"boot=$(getprop sys.boot_completed);
            if [ "$boot" = 1 ]; then echo BOOTED;
            elif [ "$boot" = 0 ] || [ "$(getprop init.svc.bootanim)" = running ]; then echo BOOTING; exit 0; fi;"#;
        let probe = format!(
            "if service check display | grep -q ': found' && service check window | grep -q ': found' \
             && wm size 2>/dev/null | grep -q '[0-9]x[0-9]'; then \
             {anim} echo READY; sha256sum {SERVER_PATH} 2>/dev/null || :; fi"
        );
        let hash: String = Sha256::digest(SERVER_JAR).iter().map(|b| format!("{b:02x}")).collect();
        let check = format!("{boot} {probe}");
        let start = Instant::now();
        let mut waiting = false;
        loop {
            // 厂商系统可能不更新开机属性，给握手留下时间，最终以显示服务为准。
            let check_boot = start.elapsed() < Duration::from_secs(5)
                && self.end.saturating_duration_since(Instant::now()) > handshake_timeout(local);
            let cmd = if check_boot { &check } else { &probe };
            let result = self.run(&["shell", cmd])?;
            if !waiting && result.trim() == "BOOTING" {
                waiting = true;
                trace.mark("boot_wait", serde_json::json!({}));
            }
            if result.lines().any(|s| s.trim() == "READY") {
                let cached = result.split_whitespace().any(|s| s == hash);
                let boot_state = if result.lines().any(|s| s.trim() == "BOOTED") { "completed" }
                    else if waiting && !check_boot { "grace_elapsed" } else { "unknown" };
                trace.mark("display_ready", serde_json::json!({"cached":cached, "boot":boot_state}));
                if !cached {
                    self.run(&["push", &super::jar_path()?.to_string_lossy(), SERVER_PATH])?;
                }
                return Ok(());
            }
            self.wait(400).map_err(|e| format!("等待 Android 显示服务: {e}"))?;
        }
    }
}

fn socket(addr: &SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(addr, Duration::from_millis(250))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(150)))?;
    Ok(stream)
}

fn receive(stream: &mut TcpStream, mut buf: &mut [u8], attempt: &Attempt<'_>) -> Result<(), String> {
    while !buf.is_empty() {
        attempt.check()?;
        match stream.read(buf) {
            Ok(0) => return Err("通道提前关闭".into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

pub(super) struct Channels {
    pub video: TcpStream,
    pub audio: Option<TcpStream>,
    pub ctrl: Option<TcpStream>,
    pub codec: String,
}

fn handshake(attempt: &Attempt<'_>, port: u16, o: &VideoOpts, mut phase: impl FnMut(&'static str))
    -> Result<Channels, String>
{
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    // forward 比 Android 监听端口更早可用。5.0.1 在接受视频后立即发 dummy。
    // 只在收到首字节前探测，后续不能向同一 Server 重复建连。
    phase("first_byte");
    let mut video = loop {
        attempt.check()?;
        if let Ok(mut stream) = socket(&addr) {
            let mut dummy = [0];
            match receive(&mut stream, &mut dummy, attempt) {
                Ok(()) if dummy[0] == 0 => break stream,
                Ok(()) => return Err("[fatal] scrcpy 握手标识不匹配".into()),
                Err(_) => attempt.check()?,
            }
        }
        attempt.wait(90)?;
    };
    phase("channels");
    attempt.check()?;
    let audio = o.audio.then(|| socket(&addr)).transpose().map_err(|e| format!("音频通道: {e}"))?;
    attempt.check()?;
    let ctrl = (!o.readonly).then(|| socket(&addr)).transpose().map_err(|e| format!("控制通道: {e}"))?;
    phase("metadata");
    let mut meta = [0; 68];
    receive(&mut video, &mut meta, attempt)?;
    if &meta[64..] != b"h264" {
        return Err("[fatal] 视频编码不是 H.264".into());
    }
    Ok(Channels { video, audio, ctrl, codec: "h264".into() })
}

#[derive(Clone, Default)]
struct Tail(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Tail {
    fn drain(&self, mut reader: impl Read + Send + 'static) -> std::thread::JoinHandle<()> {
        let tail = self.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 1024];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 { break; }
                let mut bytes = tail.0.lock().unwrap();
                bytes.extend_from_slice(&buf[..n]);
                let extra = bytes.len().saturating_sub(1024);
                bytes.drain(..extra);
            }
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

pub(super) fn open(a: &Attempt<'_>, id: u64, local: bool, o: &VideoOpts, trace: &crate::cast_log::Trace)
    -> Result<(Channels, crate::host::Service), String>
{
    a.prepare(local, o.no_anim, trace)?;
    let scid = (id & 0x7fffffff) as u32;
    let target = format!("localabstract:scrcpy_{scid:08x}");
    let port = a.run(&["forward", "tcp:0", &target])?
        .parse::<u16>().map_err(|_| "ADB 没有返回投屏端口")?;
    let _forward = Forward { adb: a.adb, serial: a.serial, port };
    a.check()?;

    // Server 会 unlink 自身。运行副本与缓存分离，前台 shell 随此连接释放。
    let run = format!("/data/local/tmp/qgenie-{scid:08x}.jar");
    let args = super::build_server_args(o, local);
    let cmd = format!("cp {SERVER_PATH} {run} && export CLASSPATH={run} && \
                       exec app_process / com.genymobile.scrcpy.Server {VERSION} scid={scid:08x} {args}");
    let mut child = crate::host::background(a.adb)
        .args(["-s", a.serial, "shell", &cmd])
        .stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("启动 Server: {e}"))?;
    let tail = Tail::default();
    tail.drain(child.stdout.take().unwrap());
    tail.drain(child.stderr.take().unwrap());
    let service = crate::host::Service::own(child);
    let start = Instant::now();
    let end = a.end.min(start + handshake_timeout(local));
    trace.mark("server_started", serde_json::json!({
        "scid":scid, "timeout_ms":end.saturating_duration_since(start).as_millis()
    }));
    let mut stage = "";
    let result = handshake(&Attempt { end, ..*a }, port, o, |next| {
        stage = next;
        trace.mark("handshake_phase", serde_json::json!({"phase":next}));
    }).map_err(|e| {
        let label = match stage {
            "first_byte" => "等待 Server 首字节",
            "channels" => "建立音频或控制通道",
            _ => "读取设备名与编码格式",
        };
        let detail = tail.text();
        if !detail.is_empty() {
            trace.mark("server_error", serde_json::json!({"tail":detail}));
        }
        failure(&format!("握手失败（{label}）: {e} {detail}"))
    })?;
    Ok((result, service))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn server_tail_keeps_last_error() {
        let tail = Tail::default();
        tail.drain(std::io::Cursor::new("x".repeat(6000) + "最后的错误")).join().unwrap();
        assert_eq!(tail.text().len(), 1024);
        assert!(tail.text().ends_with("最后的错误"));
    }

    #[test]
    fn delayed_handshake_and_optional_channels() {
        for (audio, readonly) in [(false, true), (true, false), (false, false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                // 模拟 forward 已经建立，但 Server 尚未监听。
                drop(listener.accept().unwrap());
                let (mut video, _) = listener.accept().unwrap();
                std::thread::sleep(Duration::from_millis(360));
                video.write_all(&[0]).unwrap();
                video.write_all(&[0; 42]).unwrap();
                std::thread::sleep(Duration::from_millis(170));
                video.write_all(&[0; 22]).unwrap();
                video.write_all(b"h264").unwrap();
                listener.set_nonblocking(true).unwrap();
                std::thread::sleep(Duration::from_millis(40));
                assert_eq!(std::iter::from_fn(|| listener.accept().ok()).count(),
                    audio as usize + (!readonly) as usize);
            });
            let mut opts: VideoOpts = serde_json::from_str("{}").unwrap();
            opts.audio = audio;
            opts.readonly = readonly;
            let a = Attempt { adb:"", serial:"", stop:&AtomicBool::new(false),
                end: Instant::now()+Duration::from_secs(3) };
            let mut phases = Vec::new();
            let c = handshake(&a, port, &opts, |name| phases.push(name)).unwrap();
            assert_eq!(phases, ["first_byte", "channels", "metadata"]);
            assert_eq!(c.ctrl.is_some(), !readonly);
            assert_eq!(c.audio.is_some(), audio);
            server.join().unwrap();
        }
    }

    #[test]
    fn slow_boot_and_shared_handshake_deadline() {
        assert_eq!(handshake_timeout(true).as_secs(), 10);
        assert_eq!(handshake_timeout(false).as_secs(), 15);
        let mut opts: VideoOpts = serde_json::from_str("{}").unwrap();
        opts.audio = false;
        opts.readonly = true;
        for expected in ["first_byte", "metadata", "ready"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut video, _) = listener.accept().unwrap();
                if expected == "ready" {
                    std::thread::sleep(Duration::from_millis(3300));
                    video.write_all(&[0; 65]).unwrap();
                    video.write_all(b"h264").unwrap();
                } else {
                    if expected == "metadata" { video.write_all(&[0]).unwrap(); }
                    std::thread::sleep(Duration::from_millis(800));
                }
            });
            let limit = if expected == "ready" { handshake_timeout(true) } else { Duration::from_millis(400) };
            let a = Attempt { adb:"", serial:"", stop:&AtomicBool::new(false), end:Instant::now()+limit };
            let mut stage = "";
            let result = handshake(&a, port, &opts, |name| stage = name);
            if expected == "ready" {
                assert!(result.is_ok());
            } else {
                assert!(result.err().unwrap().contains("超时"));
                assert_eq!(stage, expected);
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn deadlines_and_denials() {
        let stop = AtomicBool::new(false);
        let a = Attempt { adb:"", serial:"", stop:&stop, end:Instant::now() };
        assert!(a.check().unwrap_err().contains("超时"));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(a.check().unwrap_err(), "已取消");
        assert!(failure("Android: Permission denied").starts_with("[fatal]"));
        assert!(failure("adb: device offline").starts_with("[offline]"));
        assert!(!failure("connection reset").starts_with('['));
    }
}
