//! 本机二进制 WebSocket 推流总线（零新增 crate，纯 std + 已有 base64）。
//!
//! 为什么要替换掉「前端定时 invoke('poll_packets') + Base64 + JSON」：
//!   实测旧链路在画面完全静止时，62.5 次/秒空转 IPC 也要吃掉 ~29.6% 单核 CPU
//!   （WebView2 25.5% + Rust 4.0%）；滑动时更是吃掉 82.7% 单核（Base64 膨胀 33% +
//!   JSON 编解码 + JS 主线程 atob 逐字节拷贝）。
//!   改成本机 127.0.0.1 二进制 WebSocket 后：
//!     · Rust 读到原始 H.264/Opus 字节直接推帧，零 Base64、零 JSON
//!     · 画面静止时发 0 帧，前端和后端 CPU 都趋近 0%
//!     · 按 serial 缓存最新 meta / config / key，晚连上也不会黑屏或丢 SPS/PPS

use base64::Engine;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// 帧头 1 字节标志位（放在每个二进制 WS 帧的第 0 字节，后面紧跟原始载荷）。
pub const FLAG_CONFIG: u8 = 0x01;
pub const FLAG_KEY: u8 = 0x02;
pub const FLAG_AUDIO: u8 = 0x04;
pub const FLAG_META: u8 = 0x08;

/// 单条连接队列上限收紧到 16 帧：既容忍短时突发，又避免慢客户端累积长延迟；
/// 新关键帧到来若队列已积压，会直接清空陈旧视频帧跳到最新关键帧追平实时。
const SUB_CAP: usize = 16;

struct SubQueue {
    buf: Mutex<VecDeque<Vec<u8>>>,
    cv: Condvar,
    closed: AtomicBool,
}

impl SubQueue {
    fn new() -> Arc<Self> {
        Arc::new(SubQueue {
            buf: Mutex::new(VecDeque::with_capacity(SUB_CAP)),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
        })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn push(&self, frame: Vec<u8>) -> bool {
        if self.closed.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(mut q) = self.buf.lock() else { return false };
        let flags = frame.first().copied().unwrap_or(0);
        let is_video = (flags & (FLAG_AUDIO | FLAG_META)) == 0;
        let is_key = is_video && (flags & FLAG_KEY) != 0;
        let is_important = (flags & (FLAG_CONFIG | FLAG_META)) != 0;

        if is_key && q.len() >= 4 {
            // 新关键帧到了且队列已有积压：丢掉更早的陈旧视频帧，直接追平实时且不花屏
            q.retain(|f| {
                let fl = f.first().copied().unwrap_or(0);
                (fl & (FLAG_CONFIG | FLAG_META | FLAG_AUDIO)) != 0
            });
        }
        if q.len() >= SUB_CAP {
            if is_important || is_key {
                // 优先淘汰一条非 config/meta 的旧帧腾位
                if let Some(pos) = q
                    .iter()
                    .position(|f| (f.first().copied().unwrap_or(0) & (FLAG_CONFIG | FLAG_META)) == 0)
                {
                    q.remove(pos);
                } else {
                    q.pop_front();
                }
            } else {
                // 普通 delta / 音频帧在满队时直接丢弃，绝不阻塞推流线程
                return true;
            }
        }
        q.push_back(frame);
        self.cv.notify_one();
        true
    }

    fn recv_timeout(&self, dur: Duration) -> Option<Vec<u8>> {
        let mut q = self.buf.lock().ok()?;
        if let Some(f) = q.pop_front() {
            return Some(f);
        }
        if self.closed.load(Ordering::Relaxed) {
            return None;
        }
        let (mut q, _) = self.cv.wait_timeout(q, dur).ok()?;
        q.pop_front()
    }
}

#[derive(Default)]
struct SerialSlot {
    last_meta: Option<Vec<u8>>,
    last_v_config: Option<Vec<u8>>,
    last_v_key: Option<Vec<u8>>,
    last_a_config: Option<Vec<u8>>,
    subs: Vec<(u64, Arc<SubQueue>)>,
}

pub struct StreamBus {
    port: u16,
    token: String,
    slots: Mutex<HashMap<String, SerialSlot>>,
    next_sub: AtomicU64,
}

static BUS: OnceLock<StreamBus> = OnceLock::new();

/// 获取全局推流总线（首次调用时在 127.0.0.1:0 起监听线程）。
pub fn bus() -> &'static StreamBus {
    BUS.get_or_init(StreamBus::start)
}

fn gen_token() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let addr = (&BUS as *const _ as usize) as u128;
    let seed = t ^ (pid << 40) ^ (addr << 13);
    let digest = sha1(&seed.to_le_bytes());
    let mut s = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

impl StreamBus {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .expect("无法在 127.0.0.1 绑定本地推流 WebSocket 端口");
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let token = gen_token();
        eprintln!("[ws_stream] listening on 127.0.0.1:{port}");

        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                std::thread::spawn(move || handle_client(stream));
            }
        });

        StreamBus {
            port,
            token,
            slots: Mutex::new(HashMap::new()),
            next_sub: AtomicU64::new(1),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 开新流或停流时清空该 serial 的旧缓存，避免新流重放上一轮的旧 SPS/关键帧。
    pub fn clear_serial(&self, serial: &str) {
        if let Ok(mut g) = self.slots.lock() {
            // 每条连接都有独立的键，关闭时一并释放缓存和旧订阅。
            if let Some(slot) = g.remove(serial) {
                for (_, sub) in slot.subs { sub.close(); }
            }
        }
    }

    pub fn publish_meta(&self, serial: &str, width: u32, height: u32) {
        let mut frame = Vec::with_capacity(9);
        frame.push(FLAG_META);
        frame.extend_from_slice(&width.to_be_bytes());
        frame.extend_from_slice(&height.to_be_bytes());
        self.push_frame(serial, frame, FrameKind::Meta);
    }

    pub fn publish_video(&self, serial: &str, config: bool, key: bool, raw: &[u8]) {
        let mut flags = 0u8;
        if config {
            flags |= FLAG_CONFIG;
        }
        if key {
            flags |= FLAG_KEY;
        }
        let mut frame = Vec::with_capacity(1 + raw.len());
        frame.push(flags);
        frame.extend_from_slice(raw);
        let kind = if config {
            FrameKind::VConfig
        } else if key {
            FrameKind::VKey
        } else {
            FrameKind::Delta
        };
        self.push_frame(serial, frame, kind);
    }

    pub fn publish_audio(&self, serial: &str, config: bool, raw: &[u8]) {
        let flags = FLAG_AUDIO | if config { FLAG_CONFIG } else { 0 };
        let mut frame = Vec::with_capacity(1 + raw.len());
        frame.push(flags);
        frame.extend_from_slice(raw);
        let kind = if config {
            FrameKind::AConfig
        } else {
            FrameKind::Delta
        };
        self.push_frame(serial, frame, kind);
    }

    fn push_frame(&self, serial: &str, frame: Vec<u8>, kind: FrameKind) {
        let Ok(mut g) = self.slots.lock() else { return };
        let slot = g.entry(serial.to_string()).or_default();
        match kind {
            FrameKind::Meta => slot.last_meta = Some(frame.clone()),
            FrameKind::VConfig => {
                slot.last_v_config = Some(frame.clone());
                // 分辨率/编码参数变了，旧关键帧不再兼容
                slot.last_v_key = None;
            }
            FrameKind::VKey => slot.last_v_key = Some(frame.clone()),
            FrameKind::AConfig => slot.last_a_config = Some(frame.clone()),
            FrameKind::Delta => {}
        }
        slot.subs.retain(|(_, sub)| sub.push(frame.clone()));
    }

    fn subscribe(&self, serial: &str) -> (u64, Arc<SubQueue>, Vec<Vec<u8>>) {
        let id = self.next_sub.fetch_add(1, Ordering::Relaxed);
        let sub = SubQueue::new();
        let mut replay = Vec::new();
        if let Ok(mut g) = self.slots.lock() {
            let slot = g.entry(serial.to_string()).or_default();
            if let Some(m) = &slot.last_meta {
                replay.push(m.clone());
            }
            if let Some(c) = &slot.last_v_config {
                replay.push(c.clone());
            }
            if let Some(k) = &slot.last_v_key {
                replay.push(k.clone());
            }
            if let Some(ac) = &slot.last_a_config {
                replay.push(ac.clone());
            }
            slot.subs.push((id, sub.clone()));
        }
        (id, sub, replay)
    }

    fn unsubscribe(&self, serial: &str, sub_id: u64) {
        if let Ok(mut g) = self.slots.lock() {
            if let Some(slot) = g.get_mut(serial) {
                for (id, sub) in &slot.subs {
                    if *id == sub_id {
                        sub.close();
                    }
                }
                slot.subs.retain(|(id, _)| *id != sub_id);
            }
        }
    }
}

enum FrameKind {
    Meta,
    VConfig,
    VKey,
    AConfig,
    Delta,
}

fn handle_client(mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    // 读 HTTP Upgrade 头（上限 8KB，读到 \r\n\r\n 为止）
    let mut req_buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while req_buf.len() < 8192 {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                req_buf.extend_from_slice(&chunk[..n]);
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let req = String::from_utf8_lossy(&req_buf);
    let first_line = req.lines().next().unwrap_or("");
    let path = first_line.split_whitespace().nth(1).unwrap_or("");
    let (serial, token) = parse_query(path);
    let b = bus();
    if serial.is_empty() || token != b.token() {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        return;
    }

    let sec_key = req
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    if sec_key.is_empty() {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
        return;
    }

    let accept = ws_accept_key(&sec_key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(resp.as_bytes()).is_err() {
        return;
    }

    serve_upgraded_stream(stream, serial);
}

/// 接管一条已完成 RFC 6455 握手的 WebSocket 连接，向对端实时推送指定 serial 的 H.264/Opus 帧。
/// 桌面本地 ws_stream 与远程 WebUI 的 `/ws/stream` 共用同一条推流总线，零重复编码。
pub fn serve_upgraded_stream(mut stream: TcpStream, serial: String) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let b = bus();

    // 读端放后台消费客户端 Close/Pong 帧，避免对端关连接或发控制帧堵满接收缓冲
    if let Ok(mut reader) = stream.try_clone() {
        let _ = reader.set_read_timeout(None);
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // RFC 6455 opcode 8 = Close
                        if n > 0 && (buf[0] & 0x0f) == 0x08 {
                            let _ = reader.shutdown(std::net::Shutdown::Both);
                            break;
                        }
                    }
                }
            }
        });
    }

    let (sub_id, sub, replay) = b.subscribe(&serial);
    for f in replay {
        if write_ws_binary(&mut stream, &f).is_err() {
            b.unsubscribe(&serial, sub_id);
            return;
        }
    }

    loop {
        if sub.closed.load(Ordering::Relaxed) {
            break;
        }
        match sub.recv_timeout(Duration::from_secs(15)) {
            Some(frame) => {
                if write_ws_binary(&mut stream, &frame).is_err() {
                    break;
                }
            }
            None => {
                if sub.closed.load(Ordering::Relaxed) {
                    break;
                }
                // 静止时 15 秒才发 2 字节 Ping，既能探活又不占 CPU
                if stream.write_all(&[0x89, 0x00]).is_err() {
                    break;
                }
            }
        }
    }
    b.unsubscribe(&serial, sub_id);
}

fn parse_query(path: &str) -> (String, String) {
    let mut serial = String::new();
    let mut token = String::new();
    let Some((_, q)) = path.split_once('?') else {
        return (serial, token);
    };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "serial" => serial = pct_decode(v),
                "token" => token = pct_decode(v),
                _ => {}
            }
        }
    }
    (serial, token)
}

pub fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 打包一个 RFC 6455 服务端帧（opcode: 0x1 文本 / 0x2 二进制，FIN=1，未掩码）。
fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(10 + len);
    out.push(0x80u8 | (opcode & 0x0f));
    if len < 126 {
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(126u8);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127u8);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

/// 打包一个 RFC 6455 服务端二进制帧（FIN=1, opcode=0x2, 未掩码）。
pub fn encode_ws_binary_frame(payload: &[u8]) -> Vec<u8> {
    encode_ws_frame(0x02, payload)
}

/// 打包一个 RFC 6455 服务端文本帧（FIN=1, opcode=0x1, 未掩码）。
pub fn encode_ws_text_frame(payload: &[u8]) -> Vec<u8> {
    encode_ws_frame(0x01, payload)
}

fn write_ws_binary(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    let frame = encode_ws_binary_frame(payload);
    stream.write_all(&frame)
}

/// RFC 6455 §1.3 握手校验值：Base64(SHA1(key + GUID))。
pub fn ws_accept_key(sec_key: &str) -> String {
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = Vec::with_capacity(sec_key.len() + GUID.len());
    input.extend_from_slice(sec_key.trim().as_bytes());
    input.extend_from_slice(GUID.as_bytes());
    let digest = sha1(&input);
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// 标准 FIPS 180-4 SHA-1（仅用于 WebSocket 握手，免引入额外 crate）。
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, v) in [h0, h1, h2, h3, h4].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6455 §1.3 官方握手向量，错 1 bit WebView2 都会直接拒连。
    #[test]
    fn websocket握手校验符合_rfc6455_官方向量() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn 二进制帧长度编码覆盖短中长三档() {
        let small = encode_ws_binary_frame(&[1, 2, 3]);
        assert_eq!(&small[..2], &[0x82, 3]);
        assert_eq!(&small[2..], &[1, 2, 3]);

        let mid = encode_ws_binary_frame(&vec![0xAB; 300]);
        assert_eq!(mid[0], 0x82);
        assert_eq!(mid[1], 126);
        assert_eq!(u16::from_be_bytes([mid[2], mid[3]]), 300);
        assert_eq!(mid.len(), 4 + 300);

        let large = encode_ws_binary_frame(&vec![0xCD; 70_000]);
        assert_eq!(large[0], 0x82);
        assert_eq!(large[1], 127);
        assert_eq!(
            u64::from_be_bytes(large[2..10].try_into().unwrap()),
            70_000
        );
        assert_eq!(large.len(), 10 + 70_000);
    }

    #[test]
    fn 新连接能立刻重放最新_meta_config_key_不丢首帧() {
        let b = bus();
        let ser = "test-replay-5554";
        b.clear_serial(ser);
        b.publish_meta(ser, 720, 1280);
        b.publish_video(ser, true, false, &[0, 0, 1, 0x67, 0x42, 0xE0, 0x1F]);
        b.publish_video(ser, false, true, &[0, 0, 1, 0x65, 0x88]);

        let (id, _rx, replay) = b.subscribe(ser);
        assert_eq!(replay.len(), 3, "应按 meta → config → key 顺序重放");
        assert_eq!(replay[0][0], FLAG_META);
        assert_eq!(replay[1][0], FLAG_CONFIG);
        assert_eq!(replay[2][0], FLAG_KEY);
        b.unsubscribe(ser, id);
        b.clear_serial(ser);
    }

    #[test]
    fn 同端口重连不重放旧连接画面且清理互不干扰() {
        let b = bus();
        let (old, new) = ("mock-device@1", "mock-device@2");
        b.publish_video(old, false, true, &[1]);
        let (_, a, _) = b.subscribe(old);
        let (_, b2, replay) = b.subscribe(new);
        assert!(replay.is_empty());
        b.clear_serial(old);
        assert!(a.closed.load(Ordering::Relaxed));
        assert!(!b2.closed.load(Ordering::Relaxed));
        b.clear_serial(new);
    }

    #[test]
    fn 队列积压时新关键帧会清掉陈旧视频帧追平实时() {
        let q = SubQueue::new();
        // 先塞 1 个 config + 6 个陈旧 delta 帧
        assert!(q.push(vec![FLAG_CONFIG, 1, 2]));
        for i in 0..6u8 {
            assert!(q.push(vec![0, i]));
        }
        // 新关键帧到来：旧 delta 应被清掉，但 config 必须保留且排在关键帧前
        assert!(q.push(vec![FLAG_KEY, 99]));
        let f1 = q.recv_timeout(Duration::from_millis(10)).unwrap();
        let f2 = q.recv_timeout(Duration::from_millis(10)).unwrap();
        assert_eq!(f1, vec![FLAG_CONFIG, 1, 2]);
        assert_eq!(f2, vec![FLAG_KEY, 99]);
        assert!(q.recv_timeout(Duration::from_millis(5)).is_none());
    }
}
