//! Synchronous Unix-socket client for the privileged Linux ReDroid manager.
use serde_json::Value;
use std::{io::{self, BufRead, BufReader, Read, Write}, net::Shutdown, path::Path};
use std::{os::unix::{fs::FileTypeExt, net::UnixStream}, time::{Duration, Instant}};

const SOCKET_PATH: &str = "/run/qgenie-manager.sock";
const MAX_REQ: usize = 4096;
const MAX_LINE: usize = 64 * 1024;
const MAX_TOTAL: usize = 256 * 1024;

pub(crate) fn available() -> bool {
    std::env::var("QGENIE_REDROID_MANAGER").as_deref() == Ok("1")
        && std::fs::metadata(Path::new(SOCKET_PATH)).is_ok_and(|m| m.file_type().is_socket())
}

pub(crate) fn request(req: &Value, progress: impl FnMut(&str)) -> Result<Value, String> {
    let line = encode_req(req)?;
    let (budget, pull) = action_spec(req);
    let stream = UnixStream::connect(SOCKET_PATH).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => "未检测到 ReDroid 管理服务".into(),
        io::ErrorKind::PermissionDenied => "无权访问 ReDroid 管理服务".into(),
        _ if is_timeout(&e) => "连接管理服务超时".into(),
        _ => format!("连接管理服务失败：{e}"),
    })?;
    exchange(stream, &line, pull, budget, progress)
}

fn action_spec(req: &Value) -> (Duration, bool) {
    match req.get("action").and_then(Value::as_str) {
        Some("pull") => (Duration::from_secs(600), true),
        Some("list") => (Duration::from_secs(10), false),
        _ => (Duration::from_secs(90), false),
    }
}

fn encode_req(req: &Value) -> Result<Vec<u8>, String> {
    if !req.is_object() { return Err("管理请求必须是 JSON 对象".into()); }
    let mut line = serde_json::to_vec(req).map_err(|e| format!("序列化请求失败：{e}"))?;
    line.push(b'\n');
    (line.len() <= MAX_REQ).then_some(line).ok_or_else(|| "管理请求超过长度限制".into())
}

fn is_timeout(e: &io::Error) -> bool { matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) }

fn set_deadline(stream: &UnixStream, deadline: Instant) -> io::Result<()> {
    let rem = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?.max(Duration::from_millis(1));
    stream.set_read_timeout(Some(rem)).and_then(|()| stream.set_write_timeout(Some(rem)))
}

struct Timed<'a>(&'a UnixStream, Instant);
impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { set_deadline(self.0, self.1).and_then(|()| self.0.read(buf)) }
}

fn exchange(stream: UnixStream, req_line: &[u8], allow_progress: bool, budget: Duration, mut progress: impl FnMut(&str)) -> Result<Value, String> {
    let deadline = Instant::now() + budget;
    set_deadline(&stream, deadline)
        .and_then(|()| (&stream).write_all(req_line))
        .and_then(|()| match stream.shutdown(Shutdown::Write) {
            Err(e) if matches!(e.kind(), io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe) => Ok(()),
            other => other,
        })
        .map_err(|e| if is_timeout(&e) { "管理服务响应超时".into() } else { format!("发送管理请求失败：{e}") })?;

    let mut reader = BufReader::with_capacity(8 * 1024, Timed(&stream, deadline));
    let mut total = 0usize;
    loop {
        let Some(line) = read_line(&mut reader, &mut total)? else { return Err("管理服务未返回最终结果".into()); };
        let Some(Value::Object(mut obj)) = serde_json::from_str::<Value>(&line).ok() else {
            return Err("管理服务响应格式无效".into());
        };
        if let Some(ok) = obj.get("ok") {
            return match ok.as_bool() {
                Some(true) => obj.remove("data").ok_or_else(|| "管理服务响应缺少 data".into()),
                Some(false) => Err(obj.get("error").and_then(Value::as_str).map(str::trim)
                    .filter(|s| !s.is_empty()).unwrap_or("管理服务操作失败").to_owned()),
                None => Err("管理服务响应格式无效".into()),
            };
        }
        match obj.get("progress").and_then(Value::as_str) {
            Some(msg) if allow_progress => progress(msg),
            _ => return Err("管理服务响应格式无效".into()),
        }
    }
}

fn read_line<R: BufRead>(reader: &mut R, total: &mut usize) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    loop {
        let chunk = match reader.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => return Err("管理服务响应超时".into()),
            Err(e) => return Err(format!("读取管理服务响应失败：{e}")),
        };
        if chunk.is_empty() {
            if buf.is_empty() { return Ok(None); }
            break;
        }
        let nl = chunk.iter().position(|&b| b == b'\n');
        let (copy, consume) = nl.map_or((chunk.len(), chunk.len()), |i| (i, i + 1));
        if buf.len() + copy > MAX_LINE || *total + consume > MAX_TOTAL { return Err("管理服务响应内容过长".into()); }
        buf.extend_from_slice(&chunk[..copy]);
        reader.consume(consume);
        *total += consume;
        if nl.is_some() { break; }
    }
    if buf.last() == Some(&b'\r') { buf.pop(); }
    String::from_utf8(buf).map(Some).map_err(|_| "管理服务响应编码无效".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(req: Value, reply: &[u8], progress: impl FnMut(&str)) -> Result<Value, String> {
        let (c, mut s) = UnixStream::pair().unwrap();
        let (line, (_, pull), out) = (encode_req(&req)?, action_spec(&req), reply.to_vec());
        let h = std::thread::spawn(move || {
            let mut got = String::new();
            BufReader::new(&s).read_line(&mut got).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&got).unwrap(), req);
            let _ = s.write_all(&out);
        });
        let res = exchange(c, &line, pull, Duration::from_secs(5), progress);
        h.join().unwrap();
        res
    }

    #[test]
    fn protocol_limits_and_deadlines() {
        assert_eq!(action_spec(&serde_json::json!({"action":"pull"})), (Duration::from_secs(600), true));
        assert_eq!(action_spec(&serde_json::json!({"action":"list"})), (Duration::from_secs(10), false));
        assert_eq!(action_spec(&serde_json::json!({"action":"start"})), (Duration::from_secs(90), false));
        assert!(encode_req(&serde_json::json!(["bad"])).is_err());
        assert!(encode_req(&serde_json::json!({"action":"create","p":"x".repeat(MAX_REQ)})).is_err());

        let mut prog = Vec::new();
        let d = call(serde_json::json!({"action":"pull","image":"android12"}),
            b"{\"progress\":\"1/2\"}\n{\"progress\":\"2/2\"}\r\n{\"ok\":true,\"data\":{\"ok\":1}}\n",
            |m| prog.push(m.to_owned())).unwrap();
        assert_eq!((prog.as_slice(), &d["ok"]), (&["1/2".to_string(), "2/2".to_string()][..], &serde_json::json!(1)));
        assert_eq!(call(serde_json::json!({"action":"stop"}), b"{\"ok\":false,\"error\":\"busy\"}\n", |_| {}).unwrap_err(), "busy");
        assert!(call(serde_json::json!({"action":"list"}), b"{\"progress\":\"x\"}\n{\"ok\":true,\"data\":{}}\n", |_| {}).is_err());
        assert!(call(serde_json::json!({"action":"pull"}), b"{\"progress\":\"half\"}\n", |_| {}).is_err());
        assert!(call(serde_json::json!({"action":"list"}), &vec![b'a'; MAX_LINE + 1], |_| {}).unwrap_err().contains("过长"));
        let seg = format!("{{\"progress\":\"{}\"}}\n", "p".repeat(32 * 1024)).into_bytes();
        assert!(call(serde_json::json!({"action":"pull"}), &seg.repeat(9), |_| {}).unwrap_err().contains("过长"));

        let (c, mut s) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(30));
            if s.write_all(b"{\"progress\":\"tick\"}\n").is_err() { break; }
        });
        let err = exchange(c, b"{\"action\":\"pull\"}\n", true, Duration::from_millis(70), |_| {}).unwrap_err();
        h.join().unwrap();
        assert!(err.contains("超时"), "{err}");
    }
}
