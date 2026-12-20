//! ADB 转发可复用，助手协议每个 TCP 连接只处理一次命令。
use super::*;
use std::net::TcpStream;
use std::sync::{MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant};

type Links = HashMap<(String, String), Arc<Mutex<Channel>>>;
fn links() -> &'static Mutex<Links> {
    static LINKS: OnceLock<Mutex<Links>> = OnceLock::new();
    LINKS.get_or_init(Mutex::default)
}

#[derive(Default)]
struct Channel {
    port: Option<u16>,
    last_ok: Option<Instant>,
    legacy: bool,
    // 只保留状态栏所需的摘要，操作仍按原取树策略重新验证。
    tree: Option<(Instant, usize, u64)>,
}

fn link(adb: &str, serial: &str) -> Arc<Mutex<Channel>> {
    links()
        .lock()
        .unwrap()
        .entry((adb.into(), serial.into()))
        .or_default()
        .clone()
}

// 助手串行处理请求。只在本设备上排队，等待也计入调用方的总预算。
fn lock<'a>(link: &'a Mutex<Channel>, budget: Budget) -> Result<MutexGuard<'a, Channel>, String> {
    loop {
        let left = budget.remaining()?;
        match link.try_lock() {
            Ok(g) => return Ok(g),
            Err(TryLockError::WouldBlock) => std::thread::sleep(left.min(Duration::from_millis(5))),
            Err(_) => return Err("感知通道不可用".into()),
        }
    }
}

fn allocate(adb: &str, serial: &str, budget: Budget) -> Result<u16, String> {
    let out = budget.output(Command::new(adb).args([
        "-s",
        serial,
        "forward",
        "tcp:0",
        &format!("localabstract:{SOCKET_NAME}"),
    ]))?;
    String::from_utf8_lossy(&out)
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| "ADB 未返回有效的转发端口".into())
}

impl Channel {
    fn port(&mut self, create: impl FnOnce() -> Result<u16, String>) -> Result<u16, String> {
        if let Some(p) = self.port {
            return Ok(p);
        }
        let p = create()?;
        self.port = Some(p);
        Ok(p)
    }

    fn connect(
        &mut self,
        budget: Budget,
        create: impl FnOnce() -> Result<u16, String>,
    ) -> Result<TcpStream, String> {
        let open = |port| {
            let addr = ([127, 0, 0, 1], port).into();
            TcpStream::connect_timeout(&addr, budget.remaining()?.min(Duration::from_millis(250)))
                .map_err(|e| format!("连接感知通道失败: {e}"))
        };
        if let Some(port) = self.port {
            if let Ok(socket) = open(port) {
                return Ok(socket);
            }
            *self = Self::default();
        }
        // 仅连接失败时可重建。写入后断链不能重发，避免重复点击或输入。
        budget.remaining()?;
        open(self.port(create)?)
    }

    fn send(
        &mut self,
        adb: &str,
        serial: &str,
        cmd: u8,
        payload: Option<&str>,
        budget: Budget,
    ) -> Result<String, String> {
        let socket = self.connect(budget, || allocate(adb, serial, budget))?;
        self.last_ok = None;
        let body = socket_roundtrip(socket, cmd, payload, budget)?;
        self.last_ok = Some(Instant::now());
        Ok(body)
    }

    fn ping(&mut self, adb: &str, serial: &str, budget: Budget) -> bool {
        self.last_ok
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
            || self.send(adb, serial, CMD_PING, None, budget).is_ok()
    }
}

pub fn ensure_forward(adb: &str, serial: &str) -> Result<u16, String> {
    let budget = Budget::default().cap(1200);
    let ch = link(adb, serial);
    let mut g = lock(&ch, budget)?;
    g.port(|| allocate(adb, serial, budget))
}

pub fn ping(adb: &str, serial: &str) -> bool {
    let ch = link(adb, serial);
    let budget = Budget::default().cap(1200);
    lock(&ch, budget)
        .map(|mut g| g.ping(adb, serial, budget))
        .unwrap_or(false)
}

pub fn fetch_within(
    adb: &str,
    serial: &str,
    fresh: bool,
    budget: Budget,
) -> Result<UiSnapshot, String> {
    let budget = budget.cap(1800);
    let ch = link(adb, serial);
    let mut g = lock(&ch, budget)?;
    g.tree = None;
    let mut cmd = if fresh || g.legacy {
        CMD_GET_TREE
    } else {
        CMD_CACHED_TREE
    };
    let mut body = g.send(adb, serial, cmd, None, budget)?;
    // 仅旧助手明确拒绝新命令时改用实时读，沿用本次截止时间。
    if cmd == CMD_CACHED_TREE && body == r#"{"ok":false,"error":"bad command 4"}"# {
        g.legacy = true;
        cmd = CMD_GET_TREE;
        body = g.send(adb, serial, cmd, None, budget)?;
    }
    let snap = decode_snapshot(serial, 0, 0.0, &body).ok_or("设备未返回有效控件树")?;
    if snap.stale
        || snap
            .cache_age_ms
            .is_some_and(|age| cmd == CMD_GET_TREE || age >= MAX_CACHE_AGE_MS)
    {
        return Err("快照已过期".into());
    }
    if snap.nodes.is_empty() {
        return Err("空控件树".into());
    }
    // 助手可能在原转发仍有效时被升级。新版会附带构树耗时。
    if snap.build_ms > 0.0 {
        g.legacy = false;
    }
    let age = Duration::from_millis(snap.cache_age_ms.unwrap_or(0));
    g.tree = Some((Instant::now() - age, snap.nodes.len(), snap.seq));
    Ok(snap)
}

pub(super) fn action(
    adb: &str,
    serial: &str,
    payload: &str,
    budget: Budget,
) -> Result<String, String> {
    let ch = link(adb, serial);
    let mut g = lock(&ch, budget)?;
    g.tree = None;
    g.send(adb, serial, CMD_ACT, Some(payload), budget)
}

// 后台轮询不排队、不触发构树，也不会改变助手的节点编号。
pub fn health(adb: &str, serial: &str) -> Option<(bool, Option<(u64, usize, u64)>)> {
    let ch = link(adb, serial);
    let mut g = ch.try_lock().ok()?;
    let ok = g.ping(adb, serial, Budget::default().cap(800));
    let tree = g
        .tree
        .map(|(t, n, seq)| (t.elapsed().as_millis() as u64, n, seq));
    Some((ok, tree))
}

// ADB 在设备离线时自动撤销转发，旧端口可能已被分给另一台设备。
pub fn retain_online(online: impl Fn(&str) -> bool) {
    crate::access::retain_online(&online);
    links()
        .lock()
        .unwrap()
        .retain(|(_, serial), _| online(serial));
}

pub fn close_forwards(target: Option<&str>) {
    let removed: Vec<_> = {
        let mut links = links().lock().unwrap();
        let keys: Vec<_> = links
            .keys()
            .filter(|(_, s)| target.map_or(true, |t| t == s))
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| links.remove(&k).map(|ch| (k, ch)))
            .collect()
    };
    let budget = Budget::default().cap(1200);
    for ((adb, serial), ch) in removed {
        let Some(port) = lock(&ch, budget).ok().and_then(|mut g| g.port.take()) else {
            continue;
        };
        let local = format!("tcp:{port}");
        let remote = format!("localabstract:{SOCKET_NAME}");
        // 只移除本进程创建且仍归该设备的映射。
        let Ok(list) = budget.output(Command::new(&adb).args(["forward", "--list"])) else {
            continue;
        };
        if String::from_utf8_lossy(&list).lines().any(|line| {
            line.split_whitespace()
                .eq([serial.as_str(), &local, &remote])
        }) {
            let _ = budget
                .output(Command::new(&adb).args(["-s", &serial, "forward", "--remove", &local]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn 同尾号设备独立且断线后只重建自身转发() {
        let a = "test-a:5555";
        let b = "test-b:5555";
        let first = link("fake-adb", a);
        let second = link("fake-adb", b);
        assert!(!Arc::ptr_eq(&first, &second));
        let budget = Budget::default();
        let mut channel = lock(&first, budget).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        channel.port(|| Ok(port)).unwrap();
        assert_eq!(channel.port(|| panic!("不应重复建立转发")).unwrap(), port);
        assert!(channel.connect(budget, || panic!("已有连接可用")).is_ok());
        drop(listener);
        let next = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let new_port = next.local_addr().unwrap().port();
        // 避免测试环境恰好再次分配同一端口。
        if new_port == port {
            channel.port = Some(0);
        }
        channel.connect(budget, || Ok(new_port)).unwrap();
        assert_eq!(channel.port, Some(new_port));
        drop(channel);
        retain_online(|s| s != a);
        assert!(!Arc::ptr_eq(&first, &link("fake-adb", a)));
        assert!(Arc::ptr_eq(&second, &link("fake-adb", b)));
        retain_online(|s| s != a && s != b);
    }

    #[test]
    fn 健康检测不会取树或排队且重复探活不发请求() {
        let serial = "status-test:5555";
        let adb = "fake-adb";
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let ch = link(adb, serial);
        let mut g = ch.lock().unwrap();
        g.port = Some(listener.local_addr().unwrap().port());
        assert!(health(adb, serial).is_none());
        let cancel = AtomicBool::new(true);
        assert!(fetch_within(adb, serial, false, Budget::new(&cancel)).is_err());
        drop(g);
        let worker = std::thread::spawn(move || {
            for (cmd, body) in [
                (CMD_PING, ""),
                (
                    CMD_GET_TREE,
                    r#"{"ok":true,"seq":42,"nodes":[{"b":[0,0,50,50]}]}"#,
                ),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut req = [0];
                socket.read_exact(&mut req).unwrap();
                assert_eq!(req, [cmd]);
                socket
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .unwrap();
                socket.write_all(body.as_bytes()).unwrap();
            }
        });
        assert_eq!(health(adb, serial), Some((true, None)));
        assert!(ping(adb, serial));
        let snap = fetch_tree(adb, serial).unwrap();
        worker.join().unwrap();
        assert_eq!(snap.seq, 42);
        let (ok, tree) = health(adb, serial).unwrap();
        assert!(ok);
        assert_eq!(tree.map(|(_, n, seq)| (n, seq)), Some((1, 42)));
        retain_online(|s| s != serial);
    }

    fn serve(serial: &str, replies: Vec<(u8, &'static str)>) -> std::thread::JoinHandle<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        link("fake-adb", serial).lock().unwrap().port = Some(listener.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for (cmd, body) in replies {
                let (mut socket, _) = listener.accept().unwrap();
                let mut req = [0];
                socket.read_exact(&mut req).unwrap();
                assert_eq!(req, [cmd]);
                socket
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .unwrap();
                socket.write_all(body.as_bytes()).unwrap();
            }
        })
    }

    const LIVE: &str = r#"{"ok":true,"seq":23,"nodes":[{"b":[0,0,4,5]}]}"#;
    const HIT: &str =
        r#"{"ok":true,"seq":22,"nodes":[{"b":[0,0,4,5]}],"build_ms":18.2,"cache_age_ms":128}"#;

    #[test]
    fn 缓存读取由助手确认且强制读不会沿用上一次结果() {
        let serial = "cache-hit";
        let worker = serve(serial, vec![(CMD_CACHED_TREE, HIT), (CMD_GET_TREE, LIVE)]);
        let hit = fetch_within("fake-adb", serial, false, Budget::default()).unwrap();
        assert_eq!(hit.cache_age_ms, Some(128));
        assert_eq!(hit.build_ms, 18.2);
        assert!(health("fake-adb", serial).unwrap().1.unwrap().0 >= 128);
        let live = fetch_tree("fake-adb", serial).unwrap();
        assert_eq!(live.seq, 23);
        assert_eq!(live.cache_age_ms, None);
        worker.join().unwrap();
        retain_online(|s| s != serial);
    }

    #[test]
    fn 旧助手只探测一次且原地升级后恢复缓存协议() {
        let serial = "cache-legacy";
        let worker = serve(
            serial,
            vec![
                (CMD_CACHED_TREE, r#"{"ok":false,"error":"bad command 4"}"#),
                (CMD_GET_TREE, LIVE),
                (
                    CMD_GET_TREE,
                    r#"{"ok":true,"seq":22,"build_ms":3,"nodes":[{"b":[0,0,4,5]}]}"#,
                ),
                (CMD_CACHED_TREE, HIT),
            ],
        );
        for seq in [23, 22, 22] {
            let sc = fetch_within("fake-adb", serial, false, Budget::default()).unwrap();
            assert_eq!(sc.seq, seq);
        }
        worker.join().unwrap();
        retain_online(|s| s != serial);
    }

    #[test]
    fn 过期或空树以及实时请求收到的缓存均不可用() {
        let serial = "cache-invalid";
        let worker = serve(
            serial,
            vec![
                (
                    CMD_CACHED_TREE,
                    r#"{"ok":true,"nodes":[{"b":[0,0,4,5]}],"cache_age_ms":500}"#,
                ),
                (CMD_CACHED_TREE, r#"{"ok":false,"error":"timeout"}"#),
                (CMD_GET_TREE, HIT),
                (
                    CMD_GET_TREE,
                    r#"{"ok":true,"nodes":[{"b":[0,0,4,5]}],"stale":true}"#,
                ),
                (CMD_GET_TREE, r#"{"ok":true,"nodes":[]}"#),
            ],
        );
        for fresh in [false, false, true, true, true] {
            assert!(fetch_within("fake-adb", serial, fresh, Budget::default()).is_err());
        }
        worker.join().unwrap();
        assert_eq!(health("fake-adb", serial), Some((true, None)));
        retain_online(|s| s != serial);
    }

    #[test]
    fn 动作发出后即使响应丢失也不重发() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut ch = Channel {
            port: Some(port),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut msg = [0; 7];
            s.read_exact(&mut msg).unwrap();
            assert_eq!(msg[0], CMD_ACT);
            drop(s);
            listener
        });
        assert!(ch
            .send(
                "fake-adb",
                "test",
                CMD_ACT,
                Some("{}"),
                Budget::default().cap(600)
            )
            .is_err());
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
