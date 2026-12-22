//! 插件运行时：独立进程 + 换行分隔 JSON 的 RPC。
//!
//! 为什么值得开一个进程，而不是在界面里跑插件代码：
//! 界面所在的 WebView 和宿主是同一个 document（同一个源、同一份 cookie、同一套 IPC 通道）。
//! 插件代码只要能在那里执行，它就能调到宿主能调的一切——能力白名单在这个前提下没有意义。
//! 一个独立进程把这条线画清楚：进程能做什么，由**我们允许它通过 RPC 做什么**决定。
//!
//! 协议（每行一个 JSON 对象，UTF-8）：
//! ```text
//! → {"id":1,"method":"plugin.ping","params":{}}        请求
//! ← {"id":1,"ok":true,"data":{...}}                    成功回应
//! ← {"id":1,"ok":false,"error":{"code":"x","message":"..."}}  失败回应
//! ← {"method":"event.act","params":{...}}              单向通知（没有 id）
//! ```
//! 两个方向都用同一套帧，所以插件也能反过来问宿主（P1-3 的能力闸门就挂在那条路上）。
//!
//! stdout 只走协议，插件自己的日志必须走 stderr——混在一起会让协议解析变脆，
//! 而"某天插件多打了一行日志就崩"这种 bug 极难查。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

/// 单帧上限。截图 base64 之后轻松过 1MB，所以给到 8MB——
/// 再大的基本是"把视频往协议里塞"这种误用，而一个 8MB 的字符串还不足以把宿主打爆。
pub const MAX_FRAME: usize = 8 << 20;

/// 默认单个请求的超时。截屏、装包这类慢动作由调用方显式给更长的值。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub struct RpcErr {
    pub code: String,
    pub message: String,
}

impl RpcErr {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        RpcErr { code: code.to_string(), message: message.into() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// 请求，需要一条回应
    Call { id: u64, method: String, params: Value },
    /// 对某个请求的回应
    Reply { id: u64, data: Result<Value, RpcErr> },
    /// 单向通知，不需要回应
    Note { method: String, params: Value },
}

impl Frame {
    pub fn to_line(&self) -> String {
        let v = match self {
            Frame::Call { id, method, params } => json!({ "id": id, "method": method, "params": params }),
            Frame::Reply { id, data: Ok(d) } => json!({ "id": id, "ok": true, "data": d }),
            Frame::Reply { id, data: Err(e) } => json!({
                "id": id, "ok": false,
                "error": { "code": e.code, "message": e.message }
            }),
            Frame::Note { method, params } => json!({ "method": method, "params": params }),
        };
        let mut s = v.to_string();
        s.push('\n');
        s
    }

    /// 解析一行。**任何**输入都只返回错误，不 panic——
    /// 这行代码面对的是另一个进程，它可能崩在写了一半的地方。
    pub fn parse_line(line: &str) -> Result<Frame, String> {
        if line.len() > MAX_FRAME {
            return Err(format!("帧太大（{} 字节，上限 {MAX_FRAME}）", line.len()));
        }
        let t = line.trim();
        if t.is_empty() {
            return Err("空帧".into());
        }
        let v: Value = serde_json::from_str(t).map_err(|e| format!("不是合法 JSON：{e}"))?;
        let obj = v.as_object().ok_or("帧必须是 JSON 对象")?;
        /* id 存在但不是整数要报错。用 as_u64() 直接取的话，`"id":"7"` 会变成 None，
           这一帧就被当成通知悄悄丢掉——请求方永远等不到回应，排查起来毫无线索。 */
        let id = match obj.get("id") {
            None => None,
            Some(v) => Some(v.as_u64().ok_or("id 必须是非负整数")?),
        };
        let method = obj.get("method").and_then(|x| x.as_str());
        let params = || obj.get("params").cloned().unwrap_or_else(|| json!({}));

        match (id, method) {
            (Some(id), Some(m)) => Ok(Frame::Call { id, method: m.to_string(), params: params() }),
            (Some(id), None) => {
                let ok = obj
                    .get("ok")
                    .and_then(|x| x.as_bool())
                    .ok_or("回应缺 ok 字段")?;
                if ok {
                    Ok(Frame::Reply { id, data: Ok(obj.get("data").cloned().unwrap_or(Value::Null)) })
                } else {
                    let e = obj.get("error").ok_or("失败回应缺 error 字段")?;
                    Ok(Frame::Reply {
                        id,
                        data: Err(RpcErr {
                            code: e.get("code").and_then(|x| x.as_str()).unwrap_or("error").to_string(),
                            message: e.get("message").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        }),
                    })
                }
            }
            (None, Some(m)) => Ok(Frame::Note { method: m.to_string(), params: params() }),
            (None, None) => Err("既没有 id 也没有 method".into()),
        }
    }
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, RpcErr>>>>>;

/// 一条 RPC 通道。读由一个后台线程负责（不然插件推来的通知会卡在管道里等下一次调用），
/// 写加锁。
pub struct Rpc {
    /// 读端先存着不读。必须等闸门挂上再开读——
    /// 否则一个启动就发请求的插件会在闸门就位前把帧丢掉，然后一直等不到回应。
    reader: Mutex<Option<Box<dyn Read + Send>>>,
    writer: Mutex<Box<dyn Write + Send>>,
    pending: Pending,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
    on_note: Mutex<Option<Arc<dyn Fn(String, Value) + Send + Sync>>>,
    on_call: Mutex<Option<Arc<dyn Fn(u64, String, Value) + Send + Sync>>>,
}

impl Rpc {
    pub fn new(reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send>) -> Arc<Rpc> {
        Arc::new(Rpc {
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(writer),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            on_note: Mutex::new(None),
            on_call: Mutex::new(None),
        })
    }

    /// 开始读。调用方应当在挂好回调之后再调它。
    pub fn begin(self: &Arc<Rpc>) {
        let reader = self.reader.lock().ok().and_then(|mut g| g.take());
        if let Some(r) = reader {
            Rpc::start_reader(self.clone(), r);
        }
    }

    fn start_reader(rpc: Arc<Rpc>, reader: Box<dyn Read + Send>) {
        std::thread::spawn(move || {
            let buf = BufReader::new(reader);
            for line in buf.lines() {
                let Ok(line) = line else { break };
                match Frame::parse_line(&line) {
                    Ok(Frame::Reply { id, data }) => {
                        let tx = rpc.pending.lock().ok().and_then(|mut m| m.remove(&id));
                        match tx {
                            Some(tx) => {
                                let _ = tx.send(data);
                            }
                            // 超时之后才回来的回应：丢掉就好，不是错误
                            None => {}
                        }
                    }
                    Ok(Frame::Note { method, params }) => {
                        // 先克隆出 Arc 再调用，别在持锁时执行插件那边的代码——那等于把锁交给外部
                        let cb = rpc.on_note.lock().ok().and_then(|g| g.clone());
                        if let Some(f) = cb {
                            f(method, params);
                        }
                    }
                    Ok(Frame::Call { id, method, params }) => {
                        let cb = rpc.on_call.lock().ok().and_then(|g| g.clone());
                        if let Some(f) = cb {
                            f(id, method, params);
                        }
                    }
                    // 畸形帧：记一条就继续。**绝不能**因为一行坏数据把整条通道判死——
                    // 插件崩在写了一半的时候，后面往往还有能用的回应
                    Err(e) => eprintln!("[rpc] 丢弃一帧：{e}"),
                }
            }
            // EOF：对端没了。所有等着的人都要被叫醒，否则它们会一直等到超时
            rpc.closed.store(true, Ordering::Relaxed);
            if let Ok(mut m) = rpc.pending.lock() {
                for (_, tx) in m.drain() {
                    let _ = tx.send(Err(RpcErr::new("closed", "插件进程已退出")));
                }
            }
        });
    }

    pub fn on_note<F>(&self, f: F)
    where
        F: Fn(String, Value) + Send + Sync + 'static,
    {
        if let Ok(mut g) = self.on_note.lock() {
            *g = Some(Arc::new(f));
        }
    }

    pub fn on_call<F>(&self, f: F)
    where
        F: Fn(u64, String, Value) + Send + Sync + 'static,
    {
        if let Ok(mut g) = self.on_call.lock() {
            *g = Some(Arc::new(f));
        }
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn write_frame(&self, f: &Frame) -> Result<(), RpcErr> {
        let line = f.to_line();
        let mut w = self
            .writer
            .lock()
            .map_err(|_| RpcErr::new("poisoned", "写通道锁坏了"))?;
        w.write_all(line.as_bytes())
            .and_then(|_| w.flush())
            .map_err(|e| RpcErr::new("write_failed", format!("写入失败：{e}")))
    }

    /// 发一个请求等回应。
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcErr> {
        self.wait_call(method,params,timeout,&||false)
    }
    fn wait_call(&self,method:&str,params:Value,timeout:Duration,cancel:&dyn Fn()->bool)->Result<Value,RpcErr>{
        if cancel(){return Err(RpcErr::new("cancelled","调用已取消"));}
        if self.closed() {
            return Err(RpcErr::new("closed", "插件进程已退出"));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .map_err(|_| RpcErr::new("poisoned", "待回收表锁坏了"))?
            .insert(id, tx);
        self.write_frame(&Frame::Call { id, method: method.to_string(), params })?;

        let start=std::time::Instant::now();
        let result=loop{
            if cancel(){if let Ok(mut m)=self.pending.lock(){m.remove(&id);}return Err(RpcErr::new("cancelled","插件调用已停止等待"));}
            match rx.recv_timeout(timeout.saturating_sub(start.elapsed()).min(Duration::from_millis(100))){
                Err(RecvTimeoutError::Timeout) if start.elapsed()<timeout=>continue,
                r=>break r,
            }
        };
        match result {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e),
            Err(RecvTimeoutError::Timeout) => {
                // 超时要把挂号撤掉，否则这条记录会一直留着
                if let Ok(mut m) = self.pending.lock() {
                    m.remove(&id);
                }
                Err(RpcErr::new(
                    "timeout",
                    format!("{method} 超过 {}ms 没有回应", timeout.as_millis()),
                ))
            }
            Err(RecvTimeoutError::Disconnected) => Err(RpcErr::new("closed", "插件进程已退出")),
        }
    }

    /// 发一个不需要回应的通知。
    pub fn note(&self, method: &str, params: Value) -> Result<(), RpcErr> {
        self.write_frame(&Frame::Note { method: method.to_string(), params })
    }

    /// 回应插件发来的请求。
    pub fn reply(&self, id: u64, data: Result<Value, RpcErr>) -> Result<(), RpcErr> {
        self.write_frame(&Frame::Reply { id, data })
    }
}

/// node 可执行文件。按「谁最可能对」的顺序找，而不是只看 PATH。
///
/// 以前这里只有一行 `QGENIE_NODE 或 "node"`，代价是：机器上没装 Node 的用户
/// 只会看到一句「启动 node 失败」，既不知道原因也不知道怎么办。而 Windows 上
/// Node 装在 `Program Files` 里、nvm 装在 `%APPDATA%\nvm\vX\` 下，都**不一定在 PATH**。
///
/// 顺序（先命中先用）：
///   1. `QGENIE_NODE`：用户显式指定，永远最高优先级
///   2. 程序目录下的 `runtime\node\node.exe`：为将来打包内置 Node 留的位置
///   3. 常见安装位置：Program Files / LOCALAPPDATA 的 nodejs、nvm 的版本目录
///   4. `node`：交给 PATH，最后再试
pub use crate::platform::node_exe;
use crate::platform::node_candidates;

/// 启动失败时给用户看的话。区分「没找到 Node」和「找到了但起不来」：
/// 前者要装/指路，后者要查权限或文件损坏，处理方向完全不同。
fn spawn_hint(exe: &str, tried: &[PathBuf]) -> String {
    if exe == "node" {
        let list = tried
            .iter()
            .map(|p| format!("\n  · {}", p.display()))
            .collect::<String>();
        /* 第一行必须自成一句完整的话：列表上只显示第一行（detail 要展开），
           写成"三个办法如下："会让人点开之前完全不知道该怎么办。 */
        return format!(
            "这台机器上没有找到 Node：装一个、把 Node 放到 runtime/node/、或设环境变量 QGENIE_NODE 指向它（改完重启 Qgenie）。\n\
             找过这些位置：{list}"
        );
    }
    format!("{exe} 起不来。检查这个文件是否还在、有没有执行权限。")
}

/// 一个已经跑起来的插件进程。
/// 重新拉起一个插件需要的东西。崩溃重启时要用，所以得跟着实例存着。
#[derive(Clone)]
pub struct Spec {
    pub dir: PathBuf,
    pub entry: String,
    pub caps: Vec<String>,
    /// 崩溃重启时要用同一份作用域。丢了的话，重启后的插件突然能碰所有实例——
    /// 用户设的限制在一次崩溃后就失效，而且没有任何提示。
    pub scopes: HashMap<String, Vec<String>>,
    pub config: Value,
}

pub struct Sidecar {
    pub id: String,
    pub rpc: Arc<Rpc>,
    /// 这个插件订阅了什么、还剩多少推送额度
    pub subs: Arc<Mutex<Subs>>,
    pub spec: Spec,
    /// 是"我们让它停"还是"它自己没了"。没有这个标记，
    /// 每次正常禁用都会被当成崩溃，然后被重启回来——用户会看到开关关了插件还在跑。
    pub stopping: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

impl Sidecar {
    /// 启动（不带闸门）。协议测试用这个——它验证的是通道本身。
    pub fn spawn(plugin_dir: &Path, entry: &str, id: &str) -> Result<Sidecar, String> {
        let spec = Spec {
            dir: plugin_dir.to_path_buf(),
            entry: entry.to_string(),
            caps: Vec::new(),
            scopes: HashMap::new(),
            config: json!({}),
        };
        Self::spawn_inner(plugin_dir, entry, id, None, spec)
    }

    /// 启动并挂上能力闸门。**这是正式路径**：
    /// 闸门必须在读线程开跑之前就位，否则一个启动就发请求的插件会丢帧。
    /// 做成一个函数而不是"先 spawn 再 attach"，就是为了让顺序不可能写错。
    pub fn spawn_gated(
        plugin_dir: &Path,
        entry: &str,
        id: &str,
        caps: &[String],
        scopes: HashMap<String, Vec<String>>,
        config: Value,
    ) -> Result<Sidecar, String> {
        let spec = Spec {
            dir: plugin_dir.to_path_buf(),
            entry: entry.to_string(),
            caps: caps.to_vec(),
            scopes: scopes.clone(),
            config: config.clone(),
        };
        Self::spawn_inner(
            plugin_dir,
            entry,
            id,
            Some((Grants::with_scopes(caps, scopes), Arc::new(config))),
            spec,
        )
    }

    fn spawn_inner(
        plugin_dir: &Path,
        entry: &str,
        id: &str,
        gate: Option<(Grants, Arc<Value>)>,
        spec: Spec,
    ) -> Result<Sidecar, String> {
        let exe = node_exe();
        let mut cmd = crate::platform::background(&exe);
        cmd.arg(entry)
            .current_dir(plugin_dir)
            .env("QGENIE_PLUGIN_ID", id)
            .env("QGENIE_PLUGIN_DIR", plugin_dir.to_string_lossy().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            format!("{}（底层错误：{e}）", spawn_hint(&exe, &node_candidates()))
        })?;

        let stdin = child.stdin.take().ok_or("拿不到子进程 stdin")?;
        let stdout = child.stdout.take().ok_or("拿不到子进程 stdout")?;
        let stderr = child.stderr.take().ok_or("拿不到子进程 stderr")?;

        // 插件日志单独一条线：既加前缀打到 stderr（方便现场排查），
        // 又写进这个插件自己的 log.txt（作品详情页要看"它到底说了什么"）。
        // 只打 stderr 的话，日志会被宿主自己的输出淹掉，而且历史留不下来。
        let pid = id.to_string();
        let log_path = crate::plugin::data_dir(id).ok().map(|d| d.join("log.txt"));
        std::thread::spawn(move || {
            use std::io::Write as _;
            let buf = BufReader::new(stderr);
            for line in buf.lines() {
                let Ok(line) = line else { break };
                eprintln!("[plugin {pid}] {line}");
                if let Some(p) = &log_path {
                    // 单文件 256KB 上限：插件里的死循环 print 不该把用户的盘写满
                    // 目录可能还不存在：手工放进 plugins/ 的插件没走过安装流程
                    if let Some(dir) = p.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > 256 * 1024 {
                        let _ = std::fs::rename(p, p.with_extension("old.txt"));
                    }
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                        let _ = writeln!(f, "{line}");
                    }
                }
            }
        });

        let rpc = Rpc::new(Box::new(stdout), Box::new(stdin));
        // subs 在闸门之前建好并交进去：插件可能在启动的第一次调用里就 agent.on，
        // 那时它还没进登记表，用全局表查会查不到自己
        let subs = Arc::new(Mutex::new(Subs::default()));
        if let Some((g, cfg)) = gate {
            attach_gate(&rpc, id, g, subs.clone(), cfg);
        }
        // 挂完闸门才开读。顺序写死在这里，调用方不需要记住
        rpc.begin();
        Ok(Sidecar {
            id: id.to_string(),
            rpc,
            subs,
            spec,
            stopping: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(Some(child)),
        })
    }

    /// 先礼后兵：发 shutdown 通知，给一点时间自己退，超时就杀。
    /// 直接杀会让插件来不及把 store 写完——日记插件丢一次数据，作者就再也不信这个框架了。
    /// 返回是否走了强杀。调用方据此记一条日志——
    /// "插件没按时退出"本身是有用的信号（可能在死循环，也可能只是慢），不该静默。
    pub fn stop(&self, grace: Duration) -> bool {
        self.stopping.store(true, Ordering::Relaxed);
        if !self.rpc.closed() {
            let _ = self.rpc.note("plugin.shutdown", json!({}));
        }
        let deadline = std::time::Instant::now() + grace;
        while std::time::Instant::now() < deadline {
            if self.exited() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        self.kill();
        true
    }

    /// 插件进程的 pid。内存统计要用；进程已经退出时返回 None。
    pub fn pid(&self) -> Option<u32> {
        self.child
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.id()))
    }

    /// 已经退出了吗？返回退出码（None 表示还没退）。
    fn try_exit(&self) -> Option<Option<i32>> {
        let Ok(mut g) = self.child.lock() else { return Some(None) };
        match g.as_mut() {
            None => Some(None),
            Some(c) => match c.try_wait() {
                Ok(Some(st)) => Some(st.code()),
                Ok(None) => None,
                Err(_) => Some(None),
            },
        }
    }

    fn exited(&self) -> bool {
        let Ok(mut g) = self.child.lock() else { return true };
        match g.as_mut() {
            None => true,
            Some(c) => matches!(c.try_wait(), Ok(Some(_))),
        }
    }

    pub fn kill(&self) {
        if let Ok(mut g) = self.child.lock() {
            if let Some(mut c) = g.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    pub fn alive(&self) -> bool {
        !self.exited() && !self.rpc.closed()
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        // 兜底：结构一丢就把进程收掉。漏一个 node.exe 在用户机器上挂着，
        // 下次启动还会有两个，这种事只要发生一次就会被当成"这软件有问题"
        self.kill();
    }
}

#[cfg(test)]
mod proto_tests {
    use super::*;

    #[test]
    fn 帧编解码往返() {
        let f = Frame::Call { id: 7, method: "plugin.ping".into(), params: json!({"a":1}) };
        let back = Frame::parse_line(&f.to_line()).unwrap();
        assert_eq!(f, back);

        let ok = Frame::Reply { id: 7, data: Ok(json!({"pong":true})) };
        assert_eq!(ok, Frame::parse_line(&ok.to_line()).unwrap());

        let err = Frame::Reply { id: 8, data: Err(RpcErr::new("no_such", "没有这个方法")) };
        assert_eq!(err, Frame::parse_line(&err.to_line()).unwrap());

        let note = Frame::Note { method: "event.act".into(), params: json!({"kind":"tap"}) };
        assert_eq!(note, Frame::parse_line(&note.to_line()).unwrap());
    }

    #[test]
    fn 畸形帧只报错不崩() {
        for bad in [
            "",
            "   ",
            "not json",
            "[1,2,3]",
            "{\"id\":1}",
            "{\"ok\":true}",
            "{\"id\":1,\"ok\":false}",
            "{\"method\":\"x\",\"id\":\"不是数字\"}",
        ] {
            assert!(Frame::parse_line(bad).is_err(), "应当被拒：{bad}");
        }
    }

    #[test]
    fn 超大帧被拒() {
        let big = format!("{{\"id\":1,\"method\":\"x\",\"params\":\"{}\"}}", "a".repeat(MAX_FRAME));
        let e = Frame::parse_line(&big).expect_err("应当拒绝");
        assert!(e.contains("帧太大"), "{e}");
    }

    /// 用一条 mpsc 假装的管道：塞进去的行像真管道一样按顺序到达。
    struct ChanReader(mpsc::Receiver<Vec<u8>>, Vec<u8>);
    impl Read for ChanReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(v) => self.1 = v,
                    Err(_) => return Ok(0), // 等同于 EOF
                }
            }
            let n = self.1.len().min(out.len());
            out[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    struct NullWriter;
    impl Write for NullWriter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn 一问一答() {
        let (tx, rx) = mpsc::channel();
        let rpc = Rpc::new(Box::new(ChanReader(rx, Vec::new())), Box::new(NullWriter));
        rpc.begin();
        tx.send(b"{\"id\":1,\"ok\":true,\"data\":{\"pong\":true}}\n".to_vec()).unwrap();
        let v = rpc.call("plugin.ping", json!({}), Duration::from_secs(2)).unwrap();
        assert_eq!(v["pong"], true);
    }

    #[test]
    fn 超时会报错而不是一直等() {
        let (_tx, rx) = mpsc::channel::<Vec<u8>>();
        let rpc = Rpc::new(Box::new(ChanReader(rx, Vec::new())), Box::new(NullWriter));
        rpc.begin();
        let t = std::time::Instant::now();
        let e = rpc
            .call("plugin.ping", json!({}), Duration::from_millis(120))
            .expect_err("应当超时");
        assert_eq!(e.code, "timeout");
        assert!(t.elapsed() < Duration::from_secs(2), "不该拖太久");
    }

    #[test]
    fn 对不上的回应会被忽略不会串号() {
        let (tx, rx) = mpsc::channel();
        let rpc = Rpc::new(Box::new(ChanReader(rx, Vec::new())), Box::new(NullWriter));
        rpc.begin();
        // 先塞一个别的 id 的回应，再塞正确的
        tx.send(b"{\"id\":999,\"ok\":true,\"data\":\"wrong\"}\n".to_vec()).unwrap();
        tx.send(b"{\"id\":1,\"ok\":true,\"data\":\"right\"}\n".to_vec()).unwrap();
        let v = rpc.call("plugin.ping", json!({}), Duration::from_secs(2)).unwrap();
        assert_eq!(v, json!("right"));
    }

    #[test]
    fn 畸形行不会打断后续正常回应() {
        let (tx, rx) = mpsc::channel();
        let rpc = Rpc::new(Box::new(ChanReader(rx, Vec::new())), Box::new(NullWriter));
        rpc.begin();
        tx.send(b"this is not json\n".to_vec()).unwrap();
        tx.send(b"{\"id\":1,\"ok\":true,\"data\":42}\n".to_vec()).unwrap();
        let v = rpc.call("plugin.ping", json!({}), Duration::from_secs(2)).unwrap();
        assert_eq!(v, json!(42));
    }

    #[test]
    fn 进程退出后等待中的调用立刻醒() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let rpc = Rpc::new(Box::new(ChanReader(rx, Vec::new())), Box::new(NullWriter));
        rpc.begin();
        let r2 = rpc.clone();
        let h = std::thread::spawn(move || {
            r2.call("plugin.ping", json!({}), Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(80));
        drop(tx); // 对端消失 = EOF
        let e = h.join().unwrap().expect_err("应当失败");
        assert_eq!(e.code, "closed");
    }
}

/* ================= 能力闸门 ================= */

/// 一个插件能调的方法。
///
/// **默认拒绝**：不在表里的方法一律不通。这样"忘了登记"的表现是调用失败，
/// 而不是悄悄放行——安全问题里，沉默的默认值是最贵的那种。
pub struct MethodDef {
    pub name: &'static str,
    /// 需要的能力。None = 不需要（只回一句自己的状态，不碰任何资源）
    pub cap: Option<&'static str>,
    /// 一句话说清这个方法干嘛的。授权页和文档都从这里出
    pub note: &'static str,
}

pub const METHODS: &[MethodDef] = &[
    MethodDef { name: "host.hello", cap: None, note: "握手：返回插件自己被授予了哪些能力" },
    MethodDef { name: "host.ping", cap: None, note: "探活" },
    MethodDef { name: "host.config", cap: None, note: "这个插件的配置值（已填好默认值）" },
    MethodDef { name: "device.list", cap: Some("device.read"), note: "列出正在运行的实例" },
    MethodDef { name: "device.installedBuild", cap: Some("device.read"), note: "核对已安装应用版本" },
    MethodDef { name: "device.foreground", cap: Some("device.read"), note: "当前前台应用与页面" },
    MethodDef { name: "device.elements", cap: Some("device.read"), note: "当前屏幕的控件表" },
    MethodDef { name: "device.metrics", cap: Some("device.read"), note: "设备实时性能指标（FPS / CPU / 内存 / 电量温度）" },
    MethodDef { name: "device.idle", cap: Some("device.read"), note: "查询设备的人类闲置时长与当前占用状态" },
    MethodDef { name: "device.screenshot", cap: Some("device.read"), note: "截一张 PNG（base64）" },
    MethodDef { name: "device.tap", cap: Some("device.input"), note: "按坐标点一下" },
    MethodDef { name: "device.key", cap: Some("device.input"), note: "按系统按键" },
    MethodDef { name: "device.swipe", cap: Some("device.input"), note: "按方向滑一下" },
    MethodDef { name: "device.app.list", cap: Some("device.read"), note: "列出设备已安装应用包名" },
    MethodDef { name: "device.app.install", cap: Some("device.app"), note: "安装本地 APK 到设备" },
    MethodDef { name: "device.app.launch", cap: Some("device.app"), note: "启动应用包名或 DeepLink" },
    MethodDef { name: "device.app.stop", cap: Some("device.app"), note: "强制停止应用" },
    MethodDef { name: "device.app.clear", cap: Some("device.app"), note: "清除应用本地数据" },
    MethodDef { name: "device.app.restart", cap: Some("device.app"), note: "强杀并冷重启应用" },
    MethodDef { name: "device.shell", cap: Some("device.shell"), note: "在授权设备上执行 adb shell 命令" },
    MethodDef { name: "device.settings.get", cap: Some("device.settings"), note: "读取 Android 系统设置项" },
    MethodDef { name: "device.settings.put", cap: Some("device.settings"), note: "写入 Android 系统设置项" },
    MethodDef { name: "device.settings.delete", cap: Some("device.settings"), note: "删除 Android 系统设置项" },
    MethodDef { name: "fs.stat", cap: Some("fs.read"), note: "查看授权目录内文件/目录元信息" },
    MethodDef { name: "fs.list", cap: Some("fs.read"), note: "列出授权目录内的文件列表" },
    MethodDef { name: "fs.read", cap: Some("fs.read"), note: "读取授权目录内的文本文件（≤512KB）" },
    MethodDef { name: "fs.watch", cap: Some("fs.read"), note: "监听授权目录内文件或目录变动（推送 event.fs）" },
    MethodDef { name: "fs.unwatch", cap: Some("fs.read"), note: "取消文件/目录变动监听" },
    MethodDef { name: "fs.write", cap: Some("fs.write"), note: "写入授权目录内的文本文件（≤512KB）" },
    MethodDef { name: "avd.list", cap: Some("avd.read"), note: "列出所有本地实例与运行状态" },
    MethodDef { name: "avd.start", cap: Some("avd.lifecycle"), note: "启动指定本地实例" },
    MethodDef { name: "avd.stop", cap: Some("avd.lifecycle"), note: "停止指定运行中的实例" },
    MethodDef { name: "agent.note", cap: Some("agent.invoke"), note: "往 agent 下一轮的上下文里塞一句注记" },
    MethodDef { name: "agent.complete", cap: Some("agent.invoke"), note: "复用宿主已配好的模型做单轮轻量补全（可选识图）" },
    MethodDef { name: "agent.session", cap: Some("agent.invoke"), note: "临时委托会话，最长十分钟" },
    MethodDef { name: "agent.run", cap: Some("agent.invoke"), note: "委托 Qgenie 宿主 Agent 在安全红线与设备租约下执行受限探索任务" },
    MethodDef { name: "agent.on", cap: Some("device.read"), note: "订阅动作事件（它动了什么）" },
    MethodDef { name: "agent.off", cap: Some("device.read"), note: "退订" },
    MethodDef { name: "ui.set_button", cap: None, note: "更新插件自己声明的宿主按钮状态（高亮/角标/文案/显隐）" },
    /* 网络只有这一个入口。插件进程自己有 node 的 fetch，但那条路宿主看不见；
       这条至少让"用户批准了没有"在闸门上说得清。P5-4 只做到开关粒度，
       不按域名授权——真要按域名分，得先有域名清单和 UI，那是下一版的事。 */
    MethodDef { name: "net.fetch", cap: Some("net.egress"), note: "发一个 GET（开关由 net.egress 控制）" },
    // 数据层：只碰自己的那份，身份由进程归属决定，参数里带不了别人的 id
    MethodDef { name: "store.get", cap: None, note: "读一个键" },
    MethodDef { name: "store.set", cap: None, note: "写一个键" },
    MethodDef { name: "store.del", cap: None, note: "删一个键" },
    MethodDef { name: "store.keys", cap: None, note: "按前缀列键（只给键名）" },
    MethodDef { name: "store.tx", cap: None, note: "一批写操作，全成功或全不写" },
    MethodDef { name: "store.version", cap: None, note: "数据结构版本" },
    MethodDef { name: "store.set_version", cap: None, note: "升版本（不能降）" },
];

/// 订阅的主题名。目前只有一种：agent 对设备做的动作。
pub const TOPIC_ACT: &str = "act";

/// 这个插件实际拿到了哪些能力。
///
/// 现在直接来自清单声明；等 P5 的授权页做完，这里就是"声明 ∩ 用户批准"。
/// 闸门只认这一个对象，别处不再做二次判断——判定点只有一个，才可能审得清。
#[derive(Clone, Default)]
pub struct Grants {
    caps: HashSet<String>,
    /// 每条能力的作用域。键是能力 id，值是该能力被允许的对象列表：
    /// `device.*` 是 serial / AVD 名，`net.egress` 是域名。
    /// **空列表 = 不限制**（用户在授权页没选具体对象，等于"全部"）。
    /// 这个语义必须写死在这里：让"没配置"和"配了空"分成两种意思，
    /// 以后每个调用点都要判一次，迟早判错。
    scopes: HashMap<String, Vec<String>>,
}

impl Grants {
    pub fn from(ids: &[String]) -> Self {
        Grants {
            caps: ids.iter().cloned().collect(),
            scopes: HashMap::new(),
        }
    }

    /// 带作用域的构造。`scopes` 里出现但不在 `ids` 里的条目会被忽略——
    /// 授权表可能比清单旧（用户撤销了能力但作用域还留着），不能因此多给权限。
    pub fn with_scopes(ids: &[String], scopes: HashMap<String, Vec<String>>) -> Self {
        let caps: HashSet<String> = ids.iter().cloned().collect();
        let scopes = scopes
            .into_iter()
            .filter(|(cap, _)| caps.contains(cap))
            .collect();
        Grants { caps, scopes }
    }

    pub fn has(&self, cap: &str) -> bool {
        self.caps.contains(cap)
    }

    /// 这条能力对 `target` 是否放行。没有作用域 = 全部放行。
    /// 比较用「相等或后缀」：设备既可能用 serial（emulator-5554）也可能用 AVD 名
    /// （Pixel_8_API_34）引用，用户在授权页勾的是 AVD 名，调用方传的常常是 serial。
    pub fn allows(&self, cap: &str, target: &str) -> bool {
        let Some(list) = self.scopes.get(cap) else { return true };
        if list.is_empty() {
            return true;
        }
        let t = target.trim();
        list.iter().any(|s| s == t)
    }

    pub fn scope_of(&self, cap: &str) -> Vec<String> {
        self.scopes.get(cap).cloned().unwrap_or_default()
    }

    pub fn list(&self) -> Vec<String> {
        let mut v: Vec<String> = self.caps.iter().cloned().collect();
        v.sort();
        v
    }
}

/// 域名匹配：允许 `example.com` 覆盖 `api.example.com`，但 `notexample.com` 不算。
/// 用后缀比较而不是 `ends_with` 裸拼：后者会让 `evilexample.com` 命中 `example.com`。
pub fn host_allowed(list: &[String], host: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    if list.is_empty() {
        return true;
    }
    list.iter().any(|raw| {
        let pat = raw
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if pat.is_empty() {
            return false;
        }
        h == pat || h.ends_with(&format!(".{pat}"))
    })
}

fn parsed_url_host(url: &reqwest::Url) -> &str {
    url.host_str()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
}

const MAX_PLUGIN_FETCH_BYTES: usize = 262_144;
const MAX_PLUGIN_REDIRECTS: usize = 8;

fn plugin_net_fetch(
    raw_url: &str,
    scopes: &[String],
    timeout: Duration,
    route: crate::http::Route,
) -> Result<Value, RpcErr> {
    let trimmed = raw_url.trim();
    let mut current = reqwest::Url::parse(trimmed)
        .ok()
        .filter(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_some() == false
                && !trimmed.chars().any(char::is_control)
        })
        .ok_or_else(|| {
            RpcErr::new(
                "bad_params",
                "url 必须是不含账号密码的 http:// 或 https:// 地址",
            )
        })?;

    let host = parsed_url_host(&current);
    if !host_allowed(scopes, host) {
        return Err(RpcErr::new(
            "forbidden",
            format!(
                "网络只批准了这些域名：{}；{host} 不在其中。到插件详情页的「授权」里改。",
                scopes.join(" / ")
            ),
        ));
    }

    let scopes_owned = scopes.to_vec();
    let deadline = std::time::Instant::now() + timeout;
    let (tx, rx) = mpsc::sync_channel(1);
    let _pending = crate::http::Pending(crate::http::spawn(async move {
        let res: Result<Value, RpcErr> = async {
            let mut active_route = route;
            for hop in 0..=MAX_PLUGIN_REDIRECTS {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(RpcErr::new("net_failed", "网络请求超时"));
                }
                let mut resp = loop {
                    let client = crate::http::plugin_client(active_route.clone())
                        .map_err(|e| RpcErr::new("net_failed", e))?;
                    match client.get(current.clone()).timeout(left).send().await {
                        Ok(r) => break r,
                        Err(e) => {
                            if e.is_connect() && active_route.take().is_some() {
                                continue;
                            }
                            let e = e.without_url();
                            let msg = match crate::http::classify(&e) {
                                crate::http::NetError::Timeout => "网络请求超时",
                                crate::http::NetError::Dns => "域名解析失败",
                                crate::http::NetError::Certificate
                                | crate::http::NetError::Tls => "TLS 握手或证书校验失败",
                                crate::http::NetError::ProxyAuth => "代理需要认证",
                                _ => "网络连接失败",
                            };
                            return Err(RpcErr::new("net_failed", msg));
                        }
                    }
                };

                let status = resp.status().as_u16();
                if matches!(status, 301 | 302 | 303 | 307 | 308) {
                    if let Some(loc_hdr) = resp.headers().get("location") {
                        if hop >= MAX_PLUGIN_REDIRECTS {
                            return Err(RpcErr::new("net_failed", "重定向次数过多"));
                        }
                        let loc = loc_hdr
                            .to_str()
                            .ok()
                            .filter(|s| !s.chars().any(char::is_control))
                            .ok_or_else(|| RpcErr::new("net_failed", "重定向地址无效"))?;
                        let next = current
                            .join(loc)
                            .map_err(|_| RpcErr::new("net_failed", "重定向地址无效"))?;
                        if !matches!(next.scheme(), "http" | "https")
                            || !next.has_host()
                            || !next.username().is_empty()
                            || next.password().is_some()
                            || (current.scheme() == "https" && next.scheme() != "https")
                        {
                            return Err(RpcErr::new("net_failed", "不安全的重定向协议或目标"));
                        }
                        let next_host = parsed_url_host(&next);
                        if !host_allowed(&scopes_owned, next_host) {
                            return Err(RpcErr::new(
                                "forbidden",
                                format!(
                                    "重定向目标域名不在授权范围内：{next_host}（当前允许：{}）",
                                    scopes_owned.join(" / ")
                                ),
                            ));
                        }
                        current = next;
                        continue;
                    }
                }

                if resp
                    .content_length()
                    .is_some_and(|n| n > MAX_PLUGIN_FETCH_BYTES as u64)
                {
                    return Err(RpcErr::new("net_failed", "响应超过 256 KB 上限"));
                }
                let mut buf = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(|e| {
                    let e = e.without_url();
                    RpcErr::new(
                        "net_failed",
                        if e.is_timeout() {
                            "网络请求超时"
                        } else {
                            "读取响应中断"
                        },
                    )
                })? {
                    if buf.len() + chunk.len() > MAX_PLUGIN_FETCH_BYTES {
                        return Err(RpcErr::new("net_failed", "响应超过 256 KB 上限"));
                    }
                    buf.extend_from_slice(&chunk);
                }
                let body = String::from_utf8_lossy(&buf).into_owned();
                let bytes = body.len();
                return Ok(json!({
                    "status": status,
                    "body": body,
                    "bytes": bytes,
                }));
            }
            Err(RpcErr::new("net_failed", "重定向次数过多"))
        }
        .await;
        let _ = tx.send(res);
    }));

    crate::http::blocking_wait(|| loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(RpcErr::new("net_failed", "网络请求超时"));
        }
        let wait = (deadline - now).min(Duration::from_millis(40));
        match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
            Ok(done) => return done,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(RpcErr::new("net_failed", "网络任务异常结束"));
            }
        }
    })
}

pub enum Decision {
    Allow,
    Deny(RpcErr),
}

/// 判定。纯函数，不碰进程也不碰全局——这样"越权会不会被拦住"可以被单测钉死，
/// 而不是只能靠人肉点一遍。
pub fn decide(table: &[MethodDef], grants: &Grants, method: &str) -> Decision {
    let Some(def) = table.iter().find(|m| m.name == method) else {
        return Decision::Deny(RpcErr::new(
            "no_such_method",
            format!("插件不能调用 {method}（不在宿主开放的方法表里）"),
        ));
    };
    match def.cap {
        None => Decision::Allow,
        Some(cap) if grants.has(cap) => Decision::Allow,
        Some(cap) => {
            /* 网络单独一句：它是用户唯一能"事后想起来改"的开关，
               通用文案只会说缺哪个 id，不说去哪儿开。 */
            let msg = if cap == "net.egress" {
                format!("网络未授权：{method} 需要 net.egress。到插件详情页打开「网络」开关再试。")
            } else {
                format!("{method} 需要 {cap}，插件未声明或用户未授权。请检查插件权限，重新加载工具不会授予权限。")
            };
            Decision::Deny(RpcErr::new("forbidden", msg))
        }
    }
}

fn need_serial(params: &Value) -> Result<String, RpcErr> {
    params
        .get("serial")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RpcErr::new("bad_params", "需要 serial，先用 device.list 查一下有哪些实例")
        })
}

fn need_str(params: &Value, field: &str) -> Result<String, RpcErr> {
    params
        .get(field)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcErr::new("bad_params", format!("需要 {field}")))
}

fn store_for(plugin: &str) -> Result<crate::store_plugin::Store, RpcErr> {
    let d = crate::plugin::data_dir(plugin)
        .map_err(|e| RpcErr::new("store_failed", format!("拿不到数据目录：{e}")))?;
    Ok(crate::store_plugin::Store::new(&d))
}

fn store_err(e: String) -> RpcErr {
    RpcErr::new("store_failed", e)
}

fn dev_err(method: &str, e: String) -> RpcErr {
    RpcErr::new("device_failed", format!("{method} 失败：{e}"))
}

/// 设备类方法的作用域校验。
///
/// 用户在授权页勾的是**实例名**（AVD 名，例如 `Pixel_8_API_34`），
/// 而调用方传的通常是 serial（`emulator-5554`）。两者都要认，
/// 否则用户明明授权了那台机器，插件一调用就被拒——而且换个端口又"好了"，
/// 这种间歇性拒绝最难查。serial→AVD 的映射问一次设备服务（内存快照，不碰 adb）。
/// 规范化用于比对的路径（Windows 去掉 \\?\ 前缀并统一小写盘符比较）。
fn norm_path_for_cmp(p: &Path) -> String {
    let s = p.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    #[cfg(windows)]
    {
        stripped.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped.to_string()
    }
}

/// 校验目标路径是否落在授权目录内。
///
/// 安全基线：
/// - `scopes` 非空时：只允许落在用户勾选的目录内；
/// - `scopes` 为空时：**默认只允许 Qgenie 工作区目录**，绝不放开整块硬盘；
/// - 统一做 `canonicalize`（写新文件时对最近存在的祖先目录 canonicalize 并禁止 `..`），防符号链接与目录穿越。
pub fn path_allowed(
    scopes: &[String],
    raw_path: &str,
    allow_missing_leaf: bool,
) -> Result<PathBuf, RpcErr> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(RpcErr::new("bad_params", "需要 path"));
    }
    let raw = PathBuf::from(trimmed);
    for comp in raw.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(RpcErr::new("forbidden", "路径不允许包含 .. 上级目录穿越"));
        }
    }

    let roots: Vec<PathBuf> = if scopes.is_empty() {
        let wd = crate::host::work_dir().map_err(|e| RpcErr::new("fs_failed", e))?;
        let _ = std::fs::create_dir_all(&wd);
        vec![std::fs::canonicalize(&wd).unwrap_or(wd)]
    } else {
        scopes
            .iter()
            .filter_map(|s| {
                let t = s.trim();
                if t.is_empty() {
                    return None;
                }
                let p = PathBuf::from(t);
                std::fs::canonicalize(&p).ok().or(Some(p))
            })
            .collect()
    };
    if roots.is_empty() {
        return Err(RpcErr::new("forbidden", "没有可用的授权目录，请在插件授权页配置目录"));
    }

    // 相对路径默认解析到第一个授权根目录内（通常是工作区）
    let candidate = if raw.is_absolute() {
        raw
    } else {
        roots[0].join(&raw)
    };

    let resolved = if candidate.exists() {
        std::fs::canonicalize(&candidate)
            .map_err(|e| RpcErr::new("fs_failed", format!("解析路径失败: {e}")))?
    } else if allow_missing_leaf {
        // 向上找到最近已存在的祖先目录再 canonicalize，并把剩余子段拼回
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = candidate.as_path();
        while !cur.exists() {
            let Some(name) = cur.file_name() else {
                return Err(RpcErr::new("fs_failed", "找不到有效的父目录"));
            };
            tail.push(name.to_os_string());
            cur = cur
                .parent()
                .ok_or_else(|| RpcErr::new("fs_failed", "找不到有效的父目录"))?;
        }
        let mut base = std::fs::canonicalize(cur)
            .map_err(|e| RpcErr::new("fs_failed", format!("解析父目录失败: {e}")))?;
        for seg in tail.into_iter().rev() {
            base.push(seg);
        }
        base
    } else {
        // fs.stat 允许查尚不存在的目标，但仍必须验证其父目录落在授权根内
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = candidate.as_path();
        while !cur.exists() {
            let Some(name) = cur.file_name() else {
                break;
            };
            tail.push(name.to_os_string());
            match cur.parent() {
                Some(p) if !p.as_os_str().is_empty() => cur = p,
                _ => break,
            }
        }
        let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
        for seg in tail.into_iter().rev() {
            base.push(seg);
        }
        base
    };

    let target_cmp = norm_path_for_cmp(&resolved);
    let ok = roots.iter().any(|r| {
        let root_cmp = norm_path_for_cmp(r);
        let root_trim = root_cmp.trim_end_matches(&['\\', '/'][..]);
        if target_cmp == root_trim {
            return true;
        }
        if let Some(rest) = target_cmp.strip_prefix(root_trim) {
            return rest.starts_with('\\') || rest.starts_with('/');
        }
        false
    });
    if !ok {
        return Err(RpcErr::new(
            "forbidden",
            format!(
                "路径不在授权目录内（当前允许：{}）。到插件详情页 → 授权里添加目录。",
                roots
                    .iter()
                    .map(|r| r.to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join(" ; ")
            ),
        ));
    }
    Ok(resolved)
}

fn meta_mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn fs_snapshot_sig(p: &Path) -> (bool, bool, u64, u64, u64) {
    use std::hash::{Hash, Hasher};
    let Ok(meta) = std::fs::metadata(p) else {
        return (false, false, 0, 0, 0);
    };
    if meta.is_file() {
        return (true, false, meta.len(), meta_mtime_ms(&meta), 0);
    }
    if meta.is_dir() {
        let mut count = 0u64;
        let mut max_mt = meta_mtime_ms(&meta);
        // 同大小覆盖、重命名也要触发。按项异或，不依赖文件系统枚举顺序。
        let mut fingerprint = 0;
        if let Ok(rd) = std::fs::read_dir(p) {
            for ent in rd.flatten().take(500) {
                count += 1;
                if let Ok(m) = ent.metadata() {
                    let mt = meta_mtime_ms(&m);
                    if mt > max_mt {
                        max_mt = mt;
                    }
                    count = count.wrapping_add(m.len());
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    (ent.file_name(), m.len(), mt).hash(&mut h);
                    fingerprint ^= h.finish();
                }
            }
        }
        return (true, true, count, max_mt, fingerprint);
    }
    (true, false, 0, meta_mtime_ms(&meta), 0)
}

const MAX_WATCHES_PER_PLUGIN: usize = 8;
const MAX_FS_IO_BYTES: usize = 512 * 1024;

static FS_WATCHES: LazyLock<Mutex<HashMap<String, HashMap<String, Arc<AtomicBool>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn start_fs_watch(plugin: &str, path: PathBuf, interval_ms: u64) -> Result<Value, RpcErr> {
    let key = path.to_string_lossy().to_string();
    let interval = interval_ms.clamp(500, 10_000);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut all = FS_WATCHES
            .lock()
            .map_err(|_| RpcErr::new("fs_failed", "监听表锁异常"))?;
        let map = all.entry(plugin.to_string()).or_default();
        if let Some(old) = map.remove(&key) {
            old.store(true, Ordering::Relaxed);
        }
        if map.len() >= MAX_WATCHES_PER_PLUGIN {
            return Err(RpcErr::new(
                "limit",
                format!("单个插件最多同时监听 {MAX_WATCHES_PER_PLUGIN} 个路径"),
            ));
        }
        map.insert(key.clone(), stop.clone());
    }
    ledger_add(plugin, &format!("watch:{key}"));

    let pid = plugin.to_string();
    let key_clone = key.clone();
    let mut prev = fs_snapshot_sig(&path);
    std::thread::spawn(move || {
        loop {
            let mut slept = 0u64;
            while slept < interval {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let step = (interval - slept).min(200);
                std::thread::sleep(Duration::from_millis(step));
                slept += step;
            }
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let sc = REG.lock().ok().and_then(|m| m.get(&pid).cloned());
            let Some(sc) = sc else {
                return;
            };
            let cur = fs_snapshot_sig(&path);
            if cur != prev {
                let kind = match (prev.0, cur.0) {
                    (false, true) => "created",
                    (true, false) => "removed",
                    _ => "changed",
                };
                prev = cur;
                let _ = sc.rpc.note(
                    "event.fs",
                    json!({
                        "path": key_clone,
                        "kind": kind,
                        "is_dir": cur.1,
                        "size": cur.2,
                        "mtime_ms": cur.3,
                    }),
                );
            }
        }
    });

    Ok(json!({ "watching": key, "interval_ms": interval }))
}

fn stop_fs_watch_one(plugin: &str, key: &str) -> bool {
    let mut removed = false;
    if let Ok(mut all) = FS_WATCHES.lock() {
        if let Some(map) = all.get_mut(plugin) {
            if let Some(flag) = map.remove(key) {
                flag.store(true, Ordering::Relaxed);
                removed = true;
            }
            if map.is_empty() {
                all.remove(plugin);
            }
        }
    }
    ledger_remove(plugin, &format!("watch:{key}"));
    removed
}

fn stop_fs_watches_for(plugin: &str) {
    if let Ok(mut all) = FS_WATCHES.lock() {
        if let Some(map) = all.remove(plugin) {
            for (_, flag) in map {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }
}

fn stop_all_fs_watches() {
    if let Ok(mut all) = FS_WATCHES.lock() {
        for (_, map) in all.drain() {
            for (_, flag) in map {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// 校验 Android `settings` 命名空间与键名，防命令注入。
pub fn valid_setting_ns(ns: &str) -> bool {
    matches!(ns, "system" | "secure" | "global")
}

pub fn valid_setting_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 96
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn check_device_scope(grants: &Grants, cap: &str, serial: &str) -> Result<(), RpcErr> {
    if grants.allows(cap, serial) {
        return Ok(());
    }
    let avd = device()
        .ok()
        .and_then(|d| d.list().ok())
        .and_then(|v| {
            v.as_array().and_then(|arr| {
                arr.iter()
                    .find(|x| x.get("serial").and_then(|s| s.as_str()) == Some(serial))
                    .and_then(|x| x.get("avd").and_then(|a| a.as_str()).map(|s| s.to_string()))
            })
        })
        .unwrap_or_default();
    if !avd.is_empty() && grants.allows(cap, &avd) {
        return Ok(());
    }
    Err(RpcErr::new(
        "forbidden",
        format!(
            "{cap} 只批准了这些实例：{}；{serial} 不在其中。到插件详情页的「授权」里改。",
            grants.scope_of(cap).join(" / ")
        ),
    ))
}

fn handle(
    plugin: &str,
    grants: &Grants,
    subs: &Arc<Mutex<Subs>>,
    cfg: &Value,
    method: &str,
    params: Value,
) -> Result<Value, RpcErr> {
    match method {
        "host.hello" => Ok(json!({ "id": plugin, "caps": grants.list() })),
        "host.ping" => Ok(json!({ "pong": true })),
        "host.config" => Ok(cfg.clone()),
        "device.list" => device()?.list().map_err(|e| dev_err(method, e)),
        "device.installedBuild" => {
            let s=need_serial(&params)?;
            check_device_scope(grants,"device.read",&s)?;
            device()?.installed_build(&s,params["package"].as_str().unwrap_or_default()).map_err(|e|dev_err(method,e))
        }
        "device.foreground" | "device.elements" | "device.metrics" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.read", &s)?;
            let dev = device()?;
            crate::read_backoff::run(plugin, &s, method, || match method {
                "device.foreground" => dev.foreground(&s),
                "device.elements" => dev.elements(&s),
                _ => dev.metrics(&s),
            }).map_err(|e| dev_err(method, e))
        }
        "device.idle" => {
            let s = params
                .get("serial")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !s.is_empty() {
                check_device_scope(grants, "device.read", &s)?;
            }
            device()?.idle(&s).map_err(|e| dev_err(method, e))
        }
        "device.screenshot" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.read", &s)?;
            device()?.screenshot(&s).map_err(|e| dev_err(method, e))
        }
        "device.tap" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.input", &s)?;
            let x = params.get("x").and_then(|v| v.as_i64()).ok_or_else(|| {
                RpcErr::new("bad_params", "需要 x（整数，设备像素）")
            })? as i32;
            let y = params.get("y").and_then(|v| v.as_i64()).ok_or_else(|| {
                RpcErr::new("bad_params", "需要 y（整数，设备像素）")
            })? as i32;
            device()?.tap(&s, x, y).map_err(|e| dev_err(method, e))
        }
        "device.key" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.input", &s)?;
            let k = params.get("key").and_then(|v| v.as_str()).unwrap_or("");
            if k.is_empty() {
                return Err(RpcErr::new("bad_params", "需要 key，例如 KEYCODE_BACK"));
            }
            device()?.key(&s, k).map_err(|e| dev_err(method, e))
        }
        "device.swipe" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.input", &s)?;
            let d = params.get("dir").and_then(|v| v.as_str()).unwrap_or("");
            if !["up", "down"].contains(&d) {
                return Err(RpcErr::new("bad_params", "dir 只能是 up / down"));
            }
            device()?.swipe(&s, d).map_err(|e| dev_err(method, e))
        }
        "device.app.list" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.read", &s)?;
            let third_party = params.get("third_party").and_then(|v| v.as_bool()).unwrap_or(false);
            device()?.app_list(&s, third_party).map_err(|e| dev_err(method, e))
        }
        "device.app.install" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.app", &s)?;
            let raw_path = need_str(&params, "path")?;
            let p = Path::new(raw_path.trim());
            if !p.is_file() {
                return Err(RpcErr::new("bad_params", format!("找不到本地 APK 文件：{raw_path}")));
            }
            let is_apk = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("apk"))
                .unwrap_or(false);
            if !is_apk {
                return Err(RpcErr::new("bad_params", "只允许安装 .apk 文件"));
            }
            let development = params.get("development").and_then(Value::as_bool).unwrap_or(false);
            if development {
                if !grants.has("fs.read") {
                    return Err(RpcErr::new("forbidden", "开发包热装需要授权读取目录"));
                }
                let resolved = path_allowed(&grants.scope_of("fs.read"), &raw_path, false)?;
                if norm_path_for_cmp(&resolved) != norm_path_for_cmp(p) {
                    return Err(RpcErr::new("forbidden", "开发包路径已变化，请检查监听目录"));
                }
            }
            device()?.app_install(&s, raw_path.trim(), development).map_err(|e| dev_err(method, e))
        }
        "device.app.launch" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.app", &s)?;
            let target = need_str(&params, "target")?;
            device()?.app_launch(&s, target.trim()).map_err(|e| dev_err(method, e))
        }
        "device.app.stop" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.app", &s)?;
            let pkg = need_str(&params, "pkg")?;
            device()?.app_stop(&s, pkg.trim()).map_err(|e| dev_err(method, e))
        }
        "device.app.clear" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.app", &s)?;
            let pkg = need_str(&params, "pkg")?;
            device()?.app_clear(&s, pkg.trim()).map_err(|e| dev_err(method, e))
        }
        "device.app.restart" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.app", &s)?;
            let pkg = need_str(&params, "pkg")?;
            device()?.app_restart(&s, pkg.trim()).map_err(|e| dev_err(method, e))
        }
        "device.shell" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.shell", &s)?;
            let cmd = need_str(&params, "cmd")?;
            if cmd.chars().count() > 2000 {
                return Err(RpcErr::new("bad_params", "命令太长（>2000 字）"));
            }
            let as_root = params.get("as_root").and_then(|v| v.as_bool()).unwrap_or(false);
            device()?.shell(&s, cmd.trim(), as_root).map_err(|e| dev_err(method, e))
        }
        "device.settings.get" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.settings", &s)?;
            let ns = need_str(&params, "namespace")?;
            let key = need_str(&params, "key")?;
            if !valid_setting_ns(ns.trim()) {
                return Err(RpcErr::new("bad_params", "namespace 只能是 system / secure / global"));
            }
            if !valid_setting_key(key.trim()) {
                return Err(RpcErr::new("bad_params", "setting key 格式不合法"));
            }
            device()?
                .settings_get(&s, ns.trim(), key.trim())
                .map_err(|e| dev_err(method, e))
        }
        "device.settings.put" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.settings", &s)?;
            let ns = need_str(&params, "namespace")?;
            let key = need_str(&params, "key")?;
            let val = params
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcErr::new("bad_params", "需要字符串 value"))?;
            if !valid_setting_ns(ns.trim()) {
                return Err(RpcErr::new("bad_params", "namespace 只能是 system / secure / global"));
            }
            if !valid_setting_key(key.trim()) {
                return Err(RpcErr::new("bad_params", "setting key 格式不合法"));
            }
            if val.len() > 512 || val.contains(['\0', '\r', '\n']) {
                return Err(RpcErr::new("bad_params", "value 过长或包含非法换行符"));
            }
            device()?
                .settings_put(&s, ns.trim(), key.trim(), val)
                .map_err(|e| dev_err(method, e))
        }
        "device.settings.delete" => {
            let s = need_serial(&params)?;
            check_device_scope(grants, "device.settings", &s)?;
            let ns = need_str(&params, "namespace")?;
            let key = need_str(&params, "key")?;
            if !valid_setting_ns(ns.trim()) {
                return Err(RpcErr::new("bad_params", "namespace 只能是 system / secure / global"));
            }
            if !valid_setting_key(key.trim()) {
                return Err(RpcErr::new("bad_params", "setting key 格式不合法"));
            }
            device()?
                .settings_delete(&s, ns.trim(), key.trim())
                .map_err(|e| dev_err(method, e))
        }
        "fs.stat" => {
            let raw = need_str(&params, "path")?;
            let p = path_allowed(&grants.scope_of("fs.read"), &raw, false)?;
            match std::fs::metadata(&p) {
                Ok(m) => Ok(json!({
                    "exists": true,
                    "path": p.to_string_lossy(),
                    "is_file": m.is_file(),
                    "is_dir": m.is_dir(),
                    "size": m.len(),
                    "mtime_ms": meta_mtime_ms(&m),
                })),
                Err(_) => Ok(json!({
                    "exists": false,
                    "path": p.to_string_lossy(),
                    "is_file": false,
                    "is_dir": false,
                    "size": 0,
                    "mtime_ms": 0,
                })),
            }
        }
        "fs.list" => {
            let raw = params.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let p = path_allowed(&grants.scope_of("fs.read"), raw, false)?;
            if !p.is_dir() {
                return Err(RpcErr::new("bad_params", "目标不是目录或不存在"));
            }
            let rd = std::fs::read_dir(&p)
                .map_err(|e| RpcErr::new("fs_failed", format!("读取目录失败: {e}")))?;
            let mut items = Vec::new();
            for ent in rd.flatten().take(500) {
                let ep = ent.path();
                let meta = ent.metadata().ok();
                items.push(json!({
                    "name": ent.file_name().to_string_lossy(),
                    "path": ep.to_string_lossy(),
                    "is_dir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                    "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                    "mtime_ms": meta.as_ref().map(meta_mtime_ms).unwrap_or(0),
                }));
            }
            Ok(json!({ "path": p.to_string_lossy(), "entries": items }))
        }
        "fs.read" => {
            let raw = need_str(&params, "path")?;
            let p = path_allowed(&grants.scope_of("fs.read"), &raw, false)?;
            let meta = std::fs::metadata(&p)
                .map_err(|e| RpcErr::new("fs_failed", format!("读取失败: {e}")))?;
            if !meta.is_file() {
                return Err(RpcErr::new("bad_params", "目标不是普通文件"));
            }
            let limit = params
                .get("max_bytes")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).clamp(1, MAX_FS_IO_BYTES))
                .unwrap_or(MAX_FS_IO_BYTES);
            if meta.len() as usize > limit {
                return Err(RpcErr::new(
                    "too_large",
                    format!("文件超过上限（{} > {} 字节）", meta.len(), limit),
                ));
            }
            let bytes = std::fs::read(&p)
                .map_err(|e| RpcErr::new("fs_failed", format!("读取失败: {e}")))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| RpcErr::new("bad_params", "文件不是 UTF-8 文本"))?;
            Ok(json!({ "path": p.to_string_lossy(), "content": text, "bytes": text.len() }))
        }
        "fs.write" => {
            let raw = need_str(&params, "path")?;
            let content = params
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RpcErr::new("bad_params", "需要字符串 content"))?;
            if content.len() > MAX_FS_IO_BYTES {
                return Err(RpcErr::new(
                    "too_large",
                    format!("写入内容超过上限（>{MAX_FS_IO_BYTES} 字节）"),
                ));
            }
            let p = path_allowed(&grants.scope_of("fs.write"), &raw, true)?;
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| RpcErr::new("fs_failed", format!("建父目录失败: {e}")))?;
            }
            let tmp = p.with_extension("qgenie_tmp");
            std::fs::write(&tmp, content.as_bytes())
                .map_err(|e| RpcErr::new("fs_failed", format!("写文件失败: {e}")))?;
            if std::fs::rename(&tmp, &p).is_err() {
                std::fs::write(&p, content.as_bytes())
                    .map_err(|e| RpcErr::new("fs_failed", format!("写文件失败: {e}")))?;
                let _ = std::fs::remove_file(&tmp);
            }
            Ok(json!({ "path": p.to_string_lossy(), "bytes": content.len() }))
        }
        "fs.watch" => {
            let raw = need_str(&params, "path")?;
            let p = path_allowed(&grants.scope_of("fs.read"), &raw, false)?;
            let interval_ms = params
                .get("interval_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(1200);
            start_fs_watch(plugin, p, interval_ms)
        }
        "fs.unwatch" => {
            let raw = need_str(&params, "path")?;
            let p = path_allowed(&grants.scope_of("fs.read"), &raw, false)
                .map(|pb| pb.to_string_lossy().to_string())
                .unwrap_or_else(|_| raw.trim().to_string());
            let removed = stop_fs_watch_one(plugin, &p);
            Ok(json!({ "removed": removed }))
        }
        "avd.list" => device()?.avd_list().map_err(|e| dev_err(method, e)),
        "avd.start" => {
            let name = need_str(&params, "name")?;
            if !grants.allows("avd.lifecycle", name.trim()) {
                return Err(RpcErr::new(
                    "forbidden",
                    format!("avd.lifecycle 未授权给实例「{}」", name.trim()),
                ));
            }
            let cold = params.get("cold").and_then(|v| v.as_bool()).unwrap_or(false);
            device()?.avd_start(name.trim(), cold).map_err(|e| dev_err(method, e))
        }
        "avd.stop" => {
            let name = need_str(&params, "name")?;
            if !grants.allows("avd.lifecycle", name.trim()) {
                return Err(RpcErr::new(
                    "forbidden",
                    format!("avd.lifecycle 未授权给实例「{}」", name.trim()),
                ));
            }
            device()?.avd_stop(name.trim()).map_err(|e| dev_err(method, e))
        }
        "agent.note" => {
            let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if text.is_empty() {
                return Err(RpcErr::new("bad_params", "需要 text"));
            }
            if text.chars().count() > 2000 {
                return Err(RpcErr::new("bad_params", "注记太长（>2000 字）"));
            }
            let svc=agent_svc()?;
            let avd=svc.note_target(grants,&params)?;
            let out = svc.note(plugin, &avd, text).map_err(|e| RpcErr::new("agent_failed", e))?;
            ledger_add(plugin, "note");
            Ok(out)
        }
        "agent.complete" => {
            let out = agent_svc()?
                .complete(plugin, params)
                .map_err(|e| RpcErr::new("agent_failed", e))?;
            Ok(out)
        }
        "agent.session" => {
            Ok(crate::plugin_agent::ARBITER.session(plugin, params["enable"] == true,
                params["duration_seconds"].as_u64().unwrap_or(600)))
        }
        "agent.run" => {
            let serial = match params
                .get("serial")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                Some(s) => s.to_string(),
                None => {
                    // 未显式传 serial 时，自动挑第一台在线且在授权作用域内的实例
                    let list = device()?.list().map_err(|e| dev_err(method, e))?;
                    let found = list.as_array().and_then(|arr| {
                        arr.iter().find_map(|item| {
                            let s = item.get("serial").and_then(|v| v.as_str())?.trim();
                            let st = item.get("state").and_then(|v| v.as_str()).unwrap_or("");
                            if s.is_empty() || st != "device" {
                                return None;
                            }
                            let avd = item.get("avd").and_then(|v| v.as_str()).unwrap_or("").trim();
                            if grants.allows("agent.invoke", s)
                                || (!avd.is_empty() && grants.allows("agent.invoke", avd))
                            {
                                Some(s.to_string())
                            } else {
                                None
                            }
                        })
                    });
                    found.ok_or_else(|| {
                        RpcErr::new("unavailable", "没有在线且已授权的设备可供探索")
                    })?
                }
            };
            check_device_scope(grants, "agent.invoke", &serial)?;
            let out = agent_svc()?
                .run_task(plugin, &serial, params)
                .map_err(|e| RpcErr::new("agent_failed", e))?;
            Ok(out)
        }
        "agent.on" => {
            if let Ok(mut g) = subs.lock() {
                g.add(TOPIC_ACT);
            }
            ledger_add(plugin, "sub:act");
            Ok(json!({ "subscribed": [TOPIC_ACT] }))
        }
        "agent.off" => {
            if let Ok(mut g) = subs.lock() {
                g.remove(TOPIC_ACT);
            }
            ledger_remove(plugin, "sub:act");
            Ok(json!({ "subscribed": [] }))
        }
        "ui.set_button" => {
            let bid = params.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            if bid.is_empty() || bid.len() > 32 {
                return Err(RpcErr::new("bad_params", "需要有效的按钮 id"));
            }
            let mut patch = serde_json::Map::new();
            patch.insert("id".into(), json!(bid));
            if let Some(v) = params.get("active").and_then(|v| v.as_bool()) {
                patch.insert("active".into(), json!(v));
            }
            if let Some(v) = params.get("hidden").and_then(|v| v.as_bool()) {
                patch.insert("hidden".into(), json!(v));
            }
            if let Some(v) = params.get("badge").and_then(|v| v.as_str()) {
                let s: String = v.chars().take(12).collect();
                patch.insert("badge".into(), json!(s));
            }
            if let Some(v) = params.get("label").and_then(|v| v.as_str()) {
                let s: String = v.chars().take(16).collect();
                patch.insert("label".into(), json!(s));
            }
            if let Some(v) = params.get("title").and_then(|v| v.as_str()) {
                let s: String = v.chars().take(120).collect();
                patch.insert("title".into(), json!(s));
            }
            ui_svc()?
                .set_button(plugin, Value::Object(patch))
                .map_err(|e| RpcErr::new("ui_failed", e))
        }
        "net.fetch" => {
            let url = need_str(&params, "url")?;
            /* 10 秒 / 256 KB：走共享原生 HTTP 连接池，对初始请求及每次跳转均按解析后的域名校验 net.egress 作用域。 */
            plugin_net_fetch(
                &url,
                &grants.scope_of("net.egress"),
                Duration::from_secs(10),
                crate::http::web_route(),
            )
        }
        "store.get" => {
            let k = need_str(&params, "key")?;
            let v = store_for(plugin)?.get(&k).map_err(store_err)?;
            Ok(json!({ "value": v }))
        }
        "store.set" => {
            let k = need_str(&params, "key")?;
            let v = params.get("value").cloned().unwrap_or(Value::Null);
            let bytes = store_for(plugin)?.set(&k, v).map_err(store_err)?;
            Ok(json!({ "bytes": bytes }))
        }
        "store.del" => {
            let k = need_str(&params, "key")?;
            let had = store_for(plugin)?.del(&k).map_err(store_err)?;
            Ok(json!({ "deleted": had }))
        }
        "store.keys" => {
            let prefix = params.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
            let keys = store_for(plugin)?.keys(prefix).map_err(store_err)?;
            Ok(json!({ "keys": keys }))
        }
        "store.tx" => {
            let ops = params
                .get("ops")
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    // 用反引号举例子：Rust 字符串里写 ["set"] 要转义，读起来也糊
                    RpcErr::new("bad_params", "需要 ops 数组，每项是 [set,键,值] 或 [del,键]")
                })?;
            let bytes = store_for(plugin)?.tx(ops).map_err(store_err)?;
            Ok(json!({ "bytes": bytes }))
        }
        "store.version" => Ok(json!({ "v": store_for(plugin)?.version().map_err(store_err)? })),
        "store.set_version" => {
            let v = params
                .get("v")
                .and_then(|x| x.as_u64())
                .ok_or_else(|| RpcErr::new("bad_params", "需要 v（非负整数）"))?;
            let now = store_for(plugin)?.set_version(v).map_err(store_err)?;
            Ok(json!({ "v": now }))
        }
        // 走到这里说明表里有、但忘了写实现——和"没登记"分开报，方便排查
        _ => Err(RpcErr::new("not_implemented", format!("{method} 已登记但没有实现"))),
    }
}

/// 把闸门挂到通道上。用 Weak 而不是 Arc：
/// 回调本身存在 Rpc 里，强引用一圈就成了自我引用，进程不退出就一直不释放。
pub fn attach_gate(
    rpc: &Arc<Rpc>,
    plugin: &str,
    grants: Grants,
    subs: Arc<Mutex<Subs>>,
    cfg: Arc<Value>,
) {
    let weak = Arc::downgrade(rpc);
    let pid = plugin.to_string();
    rpc.on_call(move |id, method, params| {
        let Some(rpc) = weak.upgrade() else { return };
        let run_one = move |rpc: Arc<Rpc>,
                            pid: String,
                            grants: Grants,
                            subs: Arc<Mutex<Subs>>,
                            cfg: Arc<Value>,
                            id: u64,
                            method: String,
                            params: Value| {
            let res = match decide(METHODS, &grants, &method) {
                Decision::Deny(e) => Err(e),
                Decision::Allow => handle(&pid, &grants, &subs, &cfg, &method, params),
            };
            match &res {
                Ok(_) => {
                    if method == "host.hello" {
                        mark_ready(&pid);
                    }
                    eprintln!("[plugin {pid}] 调用 {method}");
                }
                Err(e) => eprintln!("[plugin {pid}] {method} 被拒：{} {}", e.code, e.message),
            }
            /* 记录放在判定之后：被闸门拒掉的调用也要留痕，否则"插件试过但没权限"
               在界面上完全看不见，用户只会觉得插件不好用。cap 从方法表反查，
               不信任调用方自报。 */
            let cap = METHODS
                .iter()
                .find(|m| m.name == method)
                .and_then(|m| m.cap)
                .unwrap_or("");
            match &res {
                Ok(_) => note_call(&pid, &method, cap, true, ""),
                Err(e) => note_call(&pid, &method, cap, false, &e.code),
            }
            let _ = rpc.reply(id, res);
        };

        // 长耗时操作不阻塞插件的读线程，安装期间仍可查看状态、停止后续监听。
        if matches!(method.as_str(), "agent.complete" | "agent.run" | "device.app.install" | "device.shell") {
            let pid_c = pid.clone();
            let grants_c = grants.clone();
            let subs_c = subs.clone();
            let cfg_c = cfg.clone();
            std::thread::spawn(move || {
                run_one(rpc, pid_c, grants_c, subs_c, cfg_c, id, method, params);
            });
        } else {
            run_one(
                rpc,
                pid.clone(),
                grants.clone(),
                subs.clone(),
                cfg.clone(),
                id,
                method,
                params,
            );
        }
    });
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    const TABLE: &[MethodDef] = &[
        MethodDef { name: "host.ping", cap: None, note: "探活" },
    MethodDef { name: "host.config", cap: None, note: "这个插件的配置值（已填好默认值）" },
        MethodDef { name: "device.foreground", cap: Some("device.read"), note: "读前台应用" },
        MethodDef { name: "run.cmd", cap: Some("fs.execute"), note: "跑命令" },
    ];

    fn grants(v: &[&str]) -> Grants {
        Grants::from(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn 没登记的方法一律不通() {
        let d = decide(TABLE, &grants(&["device.read"]), "host.eval");
        match d {
            Decision::Deny(e) => assert_eq!(e.code, "no_such_method"),
            _ => panic!("不该放行"),
        }
    }

    #[test]
    fn 没申请的能力被拒且说清缺哪个() {
        let d = decide(TABLE, &grants(&["avd.read"]), "device.foreground");
        match d {
            Decision::Deny(e) => {
                assert_eq!(e.code, "forbidden");
                assert!(e.message.contains("device.read"), "要说清缺哪条：{}", e.message);
            }
            _ => panic!("不该放行"),
        }
    }

    #[test]
    fn 申请了就能过() {
        assert!(matches!(
            decide(TABLE, &grants(&["device.read"]), "device.foreground"),
            Decision::Allow
        ));
    }

    /// 网络被拒时要说清"网络未授权"和去哪儿开开关。
    /// 通用文案只说缺 net.egress，用户不知道该点哪里。
    #[test]
    fn 网络未授权的文案要说清开关在哪() {
        let table = [MethodDef { name: "net.fetch", cap: Some("net.egress"), note: "" }];
        match decide(&table, &Grants::from(&[]), "net.fetch") {
            Decision::Deny(e) => {
                assert!(e.message.contains("网络未授权"), "{}", e.message);
                assert!(e.message.contains("详情页"), "{}", e.message);
            }
            _ => panic!("不该放行"),
        }
    }

    #[test]
    fn 不需要能力的方法谁都能调() {
        assert!(matches!(decide(TABLE, &grants(&[]), "host.ping"), Decision::Allow));
    }

    /// 一条能力不能顺带把别的方法也开开——这是白名单最容易写错的地方
    #[test]
    fn 能力之间不串门() {
        let g = grants(&["fs.execute"]);
        assert!(matches!(decide(TABLE, &g, "run.cmd"), Decision::Allow));
        assert!(matches!(
            decide(TABLE, &g, "device.foreground"),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn 空声明等于什么都没有() {
        let g = Grants::from(&[]);
        assert!(!g.has("device.read"));
        assert!(g.list().is_empty());
    }
}

/* ================= 订阅与限流 ================= */

/// 一个插件订阅了什么、以及它的推送额度。
///
/// 单独抽出来是为了让"限流到底怎么算"能被单测钉死——
/// 这部分逻辑一旦错，表现是"插件偶尔收不到事件"，极难复现也极难查。
pub struct Subs {
    topics: HashSet<String>,
    /// 令牌桶：每秒补 TOKENS_PER_SEC 个，最多存 CAPACITY 个
    tokens: f64,
    last: std::time::Instant,
}

const TOKENS_PER_SEC: f64 = 20.0;
const CAPACITY: f64 = 20.0;

impl Default for Subs {
    fn default() -> Self {
        Subs { topics: HashSet::new(), tokens: CAPACITY, last: std::time::Instant::now() }
    }
}

impl Subs {
    pub fn add(&mut self, topic: &str) {
        self.topics.insert(topic.to_string());
    }
    pub fn remove(&mut self, topic: &str) {
        self.topics.remove(topic);
    }
    pub fn has(&self, topic: &str) -> bool {
        self.topics.contains(topic)
    }
    pub fn topics(&self) -> Vec<String> {
        let mut v: Vec<String> = self.topics.iter().cloned().collect();
        v.sort();
        v
    }

    /// 取一个令牌。拿不到就说明这一条该被丢掉。
    pub fn take(&mut self) -> bool {
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * TOKENS_PER_SEC).min(CAPACITY);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod subs_tests {
    use super::*;

    #[test]
    fn 订阅与退订() {
        let mut s = Subs::default();
        assert!(!s.has("act"));
        s.add("act");
        assert!(s.has("act"));
        s.remove("act");
        assert!(!s.has("act"), "退订后不该再收到");
    }

    #[test]
    fn 没有订阅就一个令牌都不该花() {
        let mut s = Subs::default();
        assert_eq!(s.topics(), Vec::<String>::new());
    }

    /// 连发会被限流挡住。截图连拍三张、快速连点时，插件不该被刷满
    #[test]
    fn 突发会被限流() {
        let mut s = Subs::default();
        let passed = (0..40).filter(|_| s.take()).count();
        assert_eq!(passed, CAPACITY as usize, "初始桶应当刚好放满一桶");
    }

    #[test]
    fn 过一会儿又能发() {
        let mut s = Subs::default();
        while s.take() {}
        assert!(!s.take(), "桶空之后应当拒绝");
        // 手动把时间往回拨一点，模拟"等了一会儿"
        s.last -= std::time::Duration::from_millis(200);
        assert!(s.take(), "补了 4 个令牌，应当能过");
    }
}

/* ================= 设备服务 ================= */

/// 宿主愿意让插件对设备做的事。
///
/// 抽成 trait 而不是让 runtime 直接认识 adb/控件树，是为了让这一层只描述**动作**：
/// 真正的实现在 main.rs，和 agent 走同一份代码——两套设备访问迟早会不一致，
/// 而不一致的那一天，插件的 bug 会看起来像 agent 的 bug。
pub trait DeviceSvc: Send + Sync {
    fn list(&self) -> Result<Value, String>;
    fn installed_build(&self,_serial:&str,_pkg:&str)->Result<Value,String>{Err("设备不支持安装版本查询".into())}
    fn foreground(&self, serial: &str) -> Result<Value, String>;
    fn elements(&self, serial: &str) -> Result<Value, String>;
    fn metrics(&self, serial: &str) -> Result<Value, String>;
    fn idle(&self, serial: &str) -> Result<Value, String> {
        Ok(crate::plugin_agent::ARBITER.idle_status(serial))
    }
    fn screenshot(&self, serial: &str) -> Result<Value, String>;
    fn tap(&self, serial: &str, x: i32, y: i32) -> Result<Value, String>;
    fn key(&self, serial: &str, key: &str) -> Result<Value, String>;
    fn swipe(&self, serial: &str, dir: &str) -> Result<Value, String>;
    fn app_list(&self, serial: &str, third_party: bool) -> Result<Value, String>;
    fn app_install(&self, serial: &str, apk_path: &str, development: bool) -> Result<Value, String>;
    fn app_launch(&self, serial: &str, target: &str) -> Result<Value, String>;
    fn app_stop(&self, serial: &str, pkg: &str) -> Result<Value, String>;
    fn app_clear(&self, serial: &str, pkg: &str) -> Result<Value, String>;
    fn app_restart(&self, serial: &str, pkg: &str) -> Result<Value, String>;
    fn shell(&self, serial: &str, cmd: &str, as_root: bool) -> Result<Value, String>;
    fn settings_get(&self, serial: &str, ns: &str, key: &str) -> Result<Value, String>;
    fn settings_put(&self, serial: &str, ns: &str, key: &str, val: &str) -> Result<Value, String>;
    fn settings_delete(&self, serial: &str, ns: &str, key: &str) -> Result<Value, String>;
    fn avd_list(&self) -> Result<Value, String>;
    fn avd_start(&self, name: &str, cold: bool) -> Result<Value, String>;
    fn avd_stop(&self, name: &str) -> Result<Value, String>;
}

/// 插件能对 agent 做的事。
///
/// 这里**没有**"发一条消息并立刻开跑"。让插件直接起一轮 agent 意味着
/// 在用户不知情的情况下操作他的设备——那正是 P5 授权要做的事，
/// 在授权页存在之前先不做，只提供"往下一轮上下文里塞一句注记"。
pub trait AgentSvc: Send + Sync {
    fn note_target(&self,grants:&Grants,params:&Value)->Result<String,RpcErr>{
            let requested=params["serial"].as_str().map(str::trim).filter(|s|!s.is_empty());
            let list=device()?.list().map_err(|e|dev_err("agent.note",e))?;
            let mut targets=list.as_array().into_iter().flatten().filter_map(|d|{
                let serial=d["serial"].as_str()?;
                let avd=d["avd"].as_str()?;
                (d["state"]=="device" && !serial.is_empty() && !avd.is_empty()
                    && requested.is_none_or(|s|s==serial)
                    && (grants.allows("agent.invoke",serial)||grants.allows("agent.invoke",avd))).then_some(avd)
            });
            let avd=targets.next().filter(|_|targets.next().is_none())
                .ok_or_else(||RpcErr::new("bad_params","请指定唯一在线且已授权的设备 serial"))?;
            Ok(avd.to_string())
    }
    fn note(&self, plugin: &str, avd: &str, text: &str) -> Result<Value, String>;
    fn complete(&self, _plugin: &str, _params: Value) -> Result<Value, String> {
        Err("当前宿主未接入 agent.complete".into())
    }
    fn run_task(&self, _plugin: &str, _serial: &str, _params: Value) -> Result<Value, String> {
        Err("当前宿主未接入 agent.run".into())
    }
    /// 插件被停掉时，把它留下的注记一起清掉。
    /// 默认什么都不做——没有注记能力的实现不需要关心这件事。
    fn forget(&self, _plugin: &str) {}
}

/// 插件更新自己声明的宿主 UI 按钮（严格按 plugin id 归属，不能越权改别人按钮）。
pub trait UiSvc: Send + Sync {
    fn set_button(&self, plugin: &str, patch: Value) -> Result<Value, String>;
}

static UI_SVC: LazyLock<Mutex<Option<Arc<dyn UiSvc>>>> = LazyLock::new(|| Mutex::new(None));

pub fn set_ui(svc: Arc<dyn UiSvc>) {
    if let Ok(mut g) = UI_SVC.lock() {
        *g = Some(svc);
    }
}

fn ui_svc() -> Result<Arc<dyn UiSvc>, RpcErr> {
    UI_SVC
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| RpcErr::new("unavailable", "宿主还没准备好 UI 插槽服务"))
}

static AGENT: LazyLock<Mutex<Option<Arc<dyn AgentSvc>>>> = LazyLock::new(|| Mutex::new(None));

pub fn set_agent(svc: Arc<dyn AgentSvc>) {
    if let Ok(mut g) = AGENT.lock() {
        *g = Some(svc);
    }
}

fn agent_svc() -> Result<Arc<dyn AgentSvc>, RpcErr> {
    AGENT
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| RpcErr::new("unavailable", "宿主还没准备好 agent 服务"))
}

static DEV: LazyLock<Mutex<Option<Arc<dyn DeviceSvc>>>> = LazyLock::new(|| Mutex::new(None));

pub fn set_device(svc: Arc<dyn DeviceSvc>) {
    if let Ok(mut g) = DEV.lock() {
        *g = Some(svc);
    }
}

fn device() -> Result<Arc<dyn DeviceSvc>, RpcErr> {
    DEV.lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| RpcErr::new("unavailable", "宿主还没准备好设备服务"))
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// 只验参数校验这条路：真设备在测试机上不一定有，
    /// 而"插件传错参数会得到什么"是纯逻辑，不该依赖设备存在。
    #[test]
    fn 缺serial要说清楚怎么拿到() {
        let e = need_serial(&json!({})).expect_err("应当报错");
        assert_eq!(e.code, "bad_params");
        assert!(e.message.contains("device.list"), "要告诉它去哪拿：{}", e.message);
    }

    #[test]
    fn serial不能是空白() {
        assert!(need_serial(&json!({"serial": "  "})).is_err());
        assert_eq!(need_serial(&json!({"serial": "emulator-5554"})).unwrap(), "emulator-5554");
    }
}

/* ================= 注册账本 ================= */

/// 一个插件在宿主侧留下了什么。
///
/// 没有这本账，"插件禁用后宿主是否回到原状"只能靠人肉对比——而漏掉的那一项
/// 通常要等到几天后表现成"某功能莫名不对"才被发现。有了账，撤销就有个明确的清单，
/// 泄漏也能被测试直接数出来。
static LEDGER: LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn ledger_add(id: &str, what: &str) {
    if let Ok(mut m) = LEDGER.lock() {
        let e = m.entry(id.to_string()).or_default();
        if !e.iter().any(|x| x == what) {
            e.push(what.to_string());
        }
    }
}

fn ledger_remove(id: &str, what: &str) {
    if let Ok(mut m) = LEDGER.lock() {
        if let Some(e) = m.get_mut(id) {
            e.retain(|x| x != what);
        }
    }
}

fn ledger_clear(id: &str) {
    if let Ok(mut m) = LEDGER.lock() {
        m.remove(id);
    }
}

/// 某个插件当前在宿主侧注册了什么。
pub fn ledger(id: &str) -> Vec<String> {
    let mut v = LEDGER
        .lock()
        .ok()
        .and_then(|m| m.get(id).cloned())
        .unwrap_or_default();
    v.sort();
    v
}

/// 全量。排查泄漏时看这个。
pub fn ledger_all() -> HashMap<String, Vec<String>> {
    LEDGER.lock().map(|m| m.clone()).unwrap_or_default()
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    #[test]
    fn 记账是幂等的() {
        ledger_clear("com.test.ledger");
        ledger_add("com.test.ledger", "runtime");
        ledger_add("com.test.ledger", "runtime");
        assert_eq!(ledger("com.test.ledger"), vec!["runtime".to_string()]);
        ledger_clear("com.test.ledger");
        assert!(ledger("com.test.ledger").is_empty());
    }

    /// 反复启停之后账本必须回到空。
    /// 这条是「重复启用/禁用 20 次不泄漏」的可测版本：泄漏的本质是账本没清干净，
    /// 而账本里多出来的每一项，在真实世界里都是一份没有被释放的资源。
    #[test]
    fn 反复二十轮之后账本归零() {
        let id = "com.test.ledger2";
        for _ in 0..20 {
            ledger_add(id, "runtime");
            ledger_add(id, "sub:act");
            ledger_add(id, "note");
            assert_eq!(ledger(id).len(), 3);
            ledger_clear(id);
            assert!(ledger(id).is_empty());
        }
    }
}

/// 已经跑完 setup、发过就绪握手的插件。
/// SDK 在 setup 之后调一次 host.hello；宿主收到才认为 handler 可用了。
static READY: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
/// 已经为它等过一次就绪的插件。握手是可选协议，手写入口的插件不会发；
/// 只在第一次调用时等一小会儿，之后不再为它付等待成本。
static READY_WAITED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn mark_ready(id: &str) {
    if let Ok(mut g) = READY.lock() {
        g.insert(id.to_string());
    }
}

/// 首次调用前等插件的就绪握手。最多 1.5 秒：
/// 不这么做的话，"启用后立刻点界面"会随机得到 no_such_method；
/// 等太久又会把没走 SDK 的插件拖慢，所以只等第一次。
fn wait_ready_once(id: &str, sc: &Sidecar) {
    if READY.lock().map(|g| g.contains(id)).unwrap_or(false) {
        return;
    }
    let first = READY_WAITED
        .lock()
        .map(|mut g| g.insert(id.to_string()))
        .unwrap_or(false);
    if !first {
        return;
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    while std::time::Instant::now() < deadline {
        if READY.lock().map(|g| g.contains(id)).unwrap_or(false) || !sc.alive() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/* ================= 运行时内存 ================= */
/*
 * 插件页要提示"开了 N 个运行时插件，占多少内存"。数字必须实测：
 * 估一个固定值写死，插件升级/Node 版本变化后就会开始骗人，而用户是拿它
 * 决定"要不要关几个"的。这里直接读每个 sidecar 的 WorkingSet。
 */

#[cfg(windows)]
fn pid_memory_bytes(pid: u32) -> u64 {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    unsafe {
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
            0,
            pid,
        );
        if h.is_null() {
            return 0;
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0;
        CloseHandle(h);
        if ok {
            pmc.WorkingSetSize as u64
        } else {
            0
        }
    }
}

#[cfg(target_os="linux")]
fn pid_memory_bytes(pid: u32) -> u64 {
    static PAGE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let size = PAGE.get_or_init(|| {
        // The page size is constant for the running kernel.
        u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0)
    });
    std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0).saturating_mul(*size)
}

#[cfg(all(test,target_os="linux"))]
#[test]
fn running_process_has_rss() {
    assert!(pid_memory_bytes(std::process::id()) > 0);
    assert_eq!(pid_memory_bytes(0), 0);
}

#[cfg(not(any(windows,target_os="linux")))]
fn pid_memory_bytes(_pid: u32) -> u64 {
    0
}

/// 当前活着的 sidecar 数量和 WorkingSet 合计。只统计还拿得到内存的进程：
/// 刚退出、句柄已失效的不算——否则用户会看到"0 个插件占 300MB"。
pub fn sidecar_memory() -> (usize, u64) {
    let pids: Vec<u32> = REG
        .lock()
        .ok()
        .map(|g| g.values().filter_map(|s| s.pid()).collect())
        .unwrap_or_default();
    let mut count = 0usize;
    let mut bytes = 0u64;
    for pid in pids {
        let b = pid_memory_bytes(pid);
        if b > 0 {
            count += 1;
            bytes += b;
        }
    }
    (count, bytes)
}

/* ================= 调用记录 ================= */
/*
 * 记「哪个插件调了哪个能力、多少次、成没成」，不记参数。
 *
 * 参数里什么都有：控件文字、消息正文、文件路径、要点的坐标。
 * 记录的目的是回答"声明了没用"和"谁在狂调"，这两个问题不需要参数；
 * 把参数抄进来只会把用户的屏幕内容复制到一份没人清理的日志里。
 * 所以这里只有方法名、能力名、结果、错误码。
 */

#[derive(Clone, Serialize, Deserialize)]
pub struct CallRec {
    /// epoch 毫秒。只在本次进程内有用，不落盘：跨重启的时间线归 P5 之后的审计做。
    pub at: u64,
    pub method: String,
    /// 这次调用归属的能力。插件自己的方法（ui.xxx）没有能力归属，是空串。
    pub cap: String,
    pub ok: bool,
    pub code: String,
}

/// 落盘格式。只存 CallRec 的字段，**参数永远不进来**——
/// 控件文字、消息正文、坐标都在参数里，记录只需要回答"用了没用、频率多少"。
#[derive(Serialize, Deserialize)]
struct CallFile {
    v: u32,
    calls: Vec<CallRec>,
}

static CALLS: LazyLock<Mutex<HashMap<String, VecDeque<CallRec>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CALLS_LOADED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
static CALLS_DIRTY: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// 每插件 200 条。高频插件一小时能刷几万条，不封顶就是一个稳定的内存泄漏；
/// 200 条足够看出"最近在调什么"，也足够回答"声明了没用"。
pub const CALL_LOG_MAX: usize = 200;

fn calls_path(plugin: &str) -> Option<PathBuf> {
    crate::plugin::data_dir(plugin).ok().map(|d| d.join("calls.json"))
}

fn read_calls_from(path: &Path) -> Vec<CallRec> {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_str::<CallFile>(&txt) else {
        return Vec::new();
    };
    let mut q: VecDeque<CallRec> = file.calls.into_iter().collect();
    while q.len() > CALL_LOG_MAX {
        q.pop_front();
    }
    q.into_iter().collect()
}

fn write_calls_to(path: &Path, calls: &[CallRec]) -> std::io::Result<()> {
    // data_dir 只保证 plugin-data/ 存在，插件自己的目录要这里建——
    // 第一次记录调用时目录通常还不存在，少了这句就会静默丢文件。
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = CallFile { v: 1, calls: calls.to_vec() };
    let txt = serde_json::to_string(&file).map_err(std::io::Error::other)?;
    // 和 store 一样：临时文件 → rename，崩溃最多丢最后一批，不会留半截 JSON
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, txt)?;
    std::fs::rename(&tmp, path)
}

fn flush_calls(plugin: &str) {
    let Some(path) = calls_path(plugin) else { return };
    let calls: Vec<CallRec> = CALLS
        .lock()
        .ok()
        .and_then(|g| g.get(plugin).cloned())
        .map(|q| q.into_iter().collect())
        .unwrap_or_default();
    if calls.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let _ = write_calls_to(&path, &calls);
}

/// 第一次用到某个插件的记录时从盘上读回来。
/// 文件里的历史在前、本次进程新产生的在后；两边都按 200 条截断。
fn ensure_calls_loaded(plugin: &str) {
    let first = CALLS_LOADED
        .lock()
        .map(|mut g| g.insert(plugin.to_string()))
        .unwrap_or(false);
    if !first {
        return;
    }
    let Some(path) = calls_path(plugin) else { return };
    let mut merged: VecDeque<CallRec> = read_calls_from(&path).into_iter().collect();
    if let Ok(mut g) = CALLS.lock() {
        let live: Vec<CallRec> = g.entry(plugin.to_string()).or_default().drain(..).collect();
        merged.extend(live);
        while merged.len() > CALL_LOG_MAX {
            merged.pop_front();
        }
        *g.entry(plugin.to_string()).or_default() = merged;
    }
}

/// 落盘是防抖的：每 1.5 秒把脏插件的整份环形缓冲写一次。
/// 不能每次调用都写——插件可能每秒调几十次，磁盘会被打成筛子；
/// 也没必要更勤，调用记录不是审计日志，最多丢最后 1.5 秒。
fn ensure_call_writer() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_millis(1500));
            let ids: Vec<String> = CALLS_DIRTY
                .lock()
                .map(|mut g| g.drain().collect())
                .unwrap_or_default();
            for id in ids {
                flush_calls(&id);
            }
        });
    });
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 记一次调用。规则：有归属能力的调用成功失败都记（频率要看全部）；
/// 没有归属的（界面 → 插件自己的方法）只记失败——成功的那部分会把环挤满，
/// 让"这个插件到底用没用设备能力"变得看不出来。
pub fn note_call(plugin: &str, method: &str, cap: &str, ok: bool, code: &str) {
    if cap.is_empty() && ok {
        return;
    }
    ensure_call_writer();
    ensure_calls_loaded(plugin);
    let Ok(mut g) = CALLS.lock() else { return };
    let q = g.entry(plugin.to_string()).or_default();
    q.push_back(CallRec {
        at: now_ms(),
        method: method.to_string(),
        cap: cap.to_string(),
        ok,
        code: code.to_string(),
    });
    while q.len() > CALL_LOG_MAX {
        q.pop_front();
    }
    drop(g);
    if let Ok(mut d) = CALLS_DIRTY.lock() {
        d.insert(plugin.to_string());
    }
}

pub fn call_log(plugin: &str) -> Vec<CallRec> {
    ensure_calls_loaded(plugin);
    CALLS
        .lock()
        .ok()
        .and_then(|g| g.get(plugin).cloned())
        .map(|q| q.into_iter().collect())
        .unwrap_or_default()
}

pub fn clear_call_log(plugin: &str) {
    if let Ok(mut g) = CALLS.lock() {
        g.remove(plugin);
    }
    if let Ok(mut l) = CALLS_LOADED.lock() {
        l.remove(plugin);
    }
    if let Ok(mut d) = CALLS_DIRTY.lock() {
        d.remove(plugin);
    }
    if let Some(p) = calls_path(plugin) {
        let _ = std::fs::remove_file(p);
    }
}

/// 最近一次失败。P5-5 把它当"失败可见"的一条，P5-3 详情页也复用它。
/// 只看环形缓冲里的记录，不额外维护第二份状态——两份状态一定会不同步。
pub fn last_failure(plugin: &str) -> Option<CallRec> {
    call_log(plugin).into_iter().rev().find(|c| !c.ok)
}

/* ================= 运行时登记表 ================= */

/// 谁在跑。用全局表而不是塞进 AppState：进程是进程级资源，
/// 和窗口、实例无关——窗口关了插件进程也该跟着走。
static REG: LazyLock<Mutex<HashMap<String, Arc<Sidecar>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 最近一次启动失败的原因。启动失败不该让"启用"这个动作失败
/// （清单没错，可能只是这台机器没装 Node），但也不能吞掉——
/// 插件列表里要看得见为什么它没跑起来。
static LAUNCH_ERR: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn start(
    id: &str,
    dir: &Path,
    entry: &str,
    caps: &[String],
    scopes: HashMap<String, Vec<String>>,
    config: Value,
) -> Result<(), String> {
    if let Some(old) = REG.lock().ok().and_then(|m| m.get(id).cloned()) {
        if old.alive() {
            return Ok(());
        }
        old.kill();
    }
    if let Ok(mut g) = CRASHES.lock() {
        g.remove(id);
    }
    match Sidecar::spawn_gated(dir, entry, id, caps, scopes, config) {
        Ok(sc) => {
            let pid = id.to_string();
            sc.rpc.on_note(move |method, params| {
                // 插件推来的通知先只落日志；分发到 surface 是 P2 的事
                eprintln!("[plugin {pid}] {method} {}", params);
            });

            if let Ok(mut e) = LAUNCH_ERR.lock() {
                e.remove(id);
            }
            register(id, Arc::new(sc));
            Ok(())
        }
        Err(e) => {
            if let Ok(mut m) = LAUNCH_ERR.lock() {
                m.insert(id.to_string(), e.clone());
            }
            Err(e)
        }
    }
}

pub(crate) fn check_started(id: &str) -> Result<(),String> {
    let sc = REG.lock().unwrap().get(id).cloned().ok_or("插件未启动")?;
    wait_ready_once(id, &sc);
    if sc.alive() { Ok(()) } else { Err("新版插件启动时退出".into()) }
}

const MAX_RESTARTS: u32 = 3;

/// 崩溃次数按插件记在全局表里。
///
/// 不能放在监控线程的局部变量里：每次重启都会新开一个监控线程，
/// 局部计数跟着从 0 开始，于是"退避 + 放弃"永远走不到——
/// 变成每 1 秒重启一次、无限重来，直到用户发现风扇一直在转。
static CRASHES: LazyLock<Mutex<HashMap<String, u32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn bump_crashes(id: &str) -> u32 {
    let mut g = match CRASHES.lock() {
        Ok(g) => g,
        Err(_) => return 1,
    };
    let n = g.entry(id.to_string()).or_insert(0);
    *n += 1;
    *n
}

fn register(id: &str, sc: Arc<Sidecar>) {
    // 新实例还没跑 setup：就绪状态必须跟着实例重置，否则界面会以为
    // 新进程已经能接活了，第一次调用照样撞 no_such_method
    if let Ok(mut g) = READY.lock() {
        g.remove(id);
    }
    if let Ok(mut g) = READY_WAITED.lock() {
        g.remove(id);
    }
    // 账本先记，再入表：中途失败时至少能看出它走到哪一步
    ledger_add(id, "runtime");
    if let Ok(mut m) = REG.lock() {
        m.insert(id.to_string(), sc.clone());
    }
    spawn_monitor(id.to_string(), Arc::downgrade(&sc));
}

/// 看住一个插件进程。崩了就按退避重启，连续崩几次就放弃并把原因写清楚。
///
/// 不做"无限重启"：一个启动就抛异常的插件会以每秒一次的频率把所有核吃满，
/// 而用户只会看到风扇突然响起来。停下来并说清原因，比反复试更接近帮忙。
fn spawn_monitor(id: String, owner: std::sync::Weak<Sidecar>) {
    std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(400));
            let Some(sc) = REG.lock().ok().and_then(|m| m.get(&id).cloned()) else {
                return; // 已经被 stop 掉了
            };
            if !owner.ptr_eq(&Arc::downgrade(&sc)) { return; }
            let Some(code) = sc.try_exit() else {
                continue; // 还活着
            };
            // 切换版本或撤销授权时，旧进程不能重启或移除同名的新进程。
            let Ok(guard) = crate::plugin::install::lock() else { continue; };
            let current = || REG.lock().is_ok_and(|m|m.get(&id).is_some_and(|v|Arc::ptr_eq(v,&sc)));
            if !current() || sc.stopping.load(Ordering::Relaxed) {
                return;
            }
            stop_fs_watches_for(&id);
            /* 正常退出（码 0）不算崩溃：插件把该做的事做完了自己退的，
               重启它只会变成一个不间断的重启循环。 */
            if code == Some(0) {
                if let Ok(mut m) = REG.lock() {
                    m.remove(&id);
                }
                ledger_clear(&id);
                eprintln!("[plugin {id}] 自己正常退出了");
                return;
            }

            let crashes = bump_crashes(&id);
            let why = match code {
                Some(c) => format!("退出码 {c}"),
                None => "被系统结束".to_string(),
            };
            if crashes > MAX_RESTARTS {
                eprintln!("[plugin {id}] 连续崩溃 {MAX_RESTARTS} 次（最后是{why}），停止重启");
                if let Ok(mut e) = LAUNCH_ERR.lock() {
                    e.insert(
                        id.clone(),
                        format!("运行时连续崩溃 {MAX_RESTARTS} 次后停止重启。看一眼它的 log.txt，多半是入口脚本一启动就抛异常。"),
                    );
                }
                if let Ok(mut m) = REG.lock() {
                    m.remove(&id);
                }
                ledger_clear(&id);
                if let Ok(mut g) = CRASHES.lock() {
                    g.remove(&id);
                }
                return;
            }

            let backoff = Duration::from_secs(crashes as u64);
            eprintln!("[plugin {id}] {why}，{} 秒后第 {crashes} 次重启", backoff.as_secs());
            drop(guard);
            std::thread::sleep(backoff);
            let _guard = crate::plugin::install::wait_lock();
            if !current() { return; }
            if let Ok(mut m) = REG.lock() { m.remove(&id); }

            let spec = sc.spec.clone();
            match Sidecar::spawn_gated(&spec.dir, &spec.entry, &id, &spec.caps, spec.scopes.clone(), spec.config.clone())
            {
                Ok(new_sc) => {
                    register(&id, Arc::new(new_sc));
                    return; // 新实例有自己的监控线程
                }
                Err(e) => {
                    eprintln!("[plugin {id}] 重启失败：{e}");
                    if let Ok(mut e2) = LAUNCH_ERR.lock() {
                        e2.insert(id.clone(), format!("重启失败：{e}"));
                    }
                    return;
                }
            }
    });
}

pub fn stop(id: &str) {
    let sc = REG.lock().ok().and_then(|mut m| m.remove(id));
    if let Some(sc) = sc {
        if sc.stop(Duration::from_millis(1200)) {
            eprintln!("[plugin {id}] 没有按时退出，已强制结束");
        }
    }
    // 注记是宿主侧的全局状态，进程死了它还在——不禁用插件就一直影响下一轮上下文
    if let Ok(svc) = agent_svc() {
        svc.forget(id);
    }
    stop_fs_watches_for(id);
    // 停之前把还没落盘的调用记录写掉：防抖线程可能正好没轮到它
    flush_calls(id);
    if let Ok(mut g) = READY.lock() {
        g.remove(id);
    }
    if let Ok(mut g) = READY_WAITED.lock() {
        g.remove(id);
    }
    ledger_clear(id);
    if let Ok(mut g) = CRASHES.lock() {
        g.remove(id);
    }
    if let Ok(mut e) = LAUNCH_ERR.lock() {
        e.remove(id);
    }
}

/// 应用退出时调用。漏一个 node.exe 在用户机器上挂着，下次启动就有两个，
/// 很快会被当成"这软件有毛病"。
pub fn stop_all() {
    stop_all_fs_watches();
    let all: Vec<Arc<Sidecar>> = REG
        .lock()
        .map(|mut m| m.drain().map(|(_, v)| v).collect())
        .unwrap_or_default();
    // 并行收：串行的话 5 个插件各等 1.2 秒，退出会明显卡一下
    let handles: Vec<_> = all
        .into_iter()
        .map(|sc| {
            std::thread::spawn(move || {
                sc.stop(Duration::from_millis(800));
            })
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
}

/// 把一个事件推给所有订阅了它的插件。
///
/// 串行发就够了：订阅者通常只有一两个，而串行保证了顺序——
/// 弹幕这类东西乱序比丢一条还难看。
pub fn broadcast(topic: &str, payload: &Value) {
    let targets: Vec<(String, Arc<Sidecar>)> = REG
        .lock()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    for (id, sc) in targets {
        let mut ok = false;
        if let Ok(mut g) = sc.subs.lock() {
            if g.has(topic) {
                ok = g.take();
            } else {
                continue; // 没订阅：连令牌都不该花
            }
        }
        if !ok {
            eprintln!("[plugin {id}] {topic} 事件被限流丢弃");
            continue;
        }
        if let Err(e) = sc.rpc.note("event.act", payload.clone()) {
            eprintln!("[plugin {id}] 推事件失败：{}", e.message);
        }
    }
}

/// 界面 → 自己的运行时。只按 id 取，**不接受调用方指定别的插件**：
/// id 由宿主从 iframe 归属推出来，不是消息里带的，所以伪造不了。
pub fn call_plugin(id: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    /* 宿主方法不能从界面直接走这条路。方向是反的：
       界面 → 插件自己的方法；插件进程 → 宿主方法（那边过闸门）。
       放行的话界面会绕开 manifest 的声明，而且失败时表现成超时，很难看懂。 */
    if METHODS.iter().any(|m| m.name == method) {
        return Err(format!(
            "{method} 是宿主方法，不能在界面里直接调；到插件进程里用 ctx 调它（那里会校验能力）"
        ));
    }
    let sc = match REG.lock().ok().and_then(|m| m.get(id).cloned()) {
        Some(sc) => sc,
        None => {
            // 没运行时也算一次失败：详情页要能回答"为什么这个按钮点了没反应"
            note_call(id, method, "", false, "unavailable");
            return Err(format!("{id} 的运行时没在跑"));
        }
    };
    wait_ready_once(id, &sc);
    let res = sc.rpc.call(method, params, timeout);
    if let Err(e) = &res {
        note_call(id, method, "", false, &e.code);
    }
    res.map_err(|e| format!("{}：{}", e.code, e.message))
}

/// 把一次工具调用交给插件进程。
///
/// 有运行时的插件直接走这条路，不再经过界面——界面在不在、用户有没有打开
/// 那个窗口，都不该影响 agent 能不能用它。
#[cfg(test)]
pub fn call_tool(id: &str, name: &str, args: &Value) -> Result<String, String> {
    call_tool_until(id,name,args,None,crate::plugin::ToolDuration::Normal,&||false)
}
pub fn call_tool_until(id:&str,name:&str,args:&Value,invocation:Option<&str>,duration:crate::plugin::ToolDuration,cancel:&dyn Fn()->bool)->Result<String,String>{
    let Some(sc) = REG.lock().ok().and_then(|m| m.get(id).cloned()) else {
        return Err(format!("{id} 的运行时没在跑"));
    };
    // agent 的工具表来自清单，但工具实现是在插件 setup 里注册的：
    // 启用后立刻调用同样会撞上"还没注册"，和界面那条路用同一个等待
    wait_ready_once(id, &sc);
    // 执行时限由宿主选择，不改变模型请求时限。
    let v = sc
        .rpc
        .wait_call(
            "tool.run",
            json!({ "name": name, "args": args, "invocation": invocation }),
            Duration::from_secs(match duration{crate::plugin::ToolDuration::Long=>120,_=>35}),cancel,
        )
        .map_err(|e| format!("{}：{}", e.code, e.message))?;
    Ok(match v {
        Value::String(s) => s,
        other => other.to_string(),
    })
}

pub fn running() -> Vec<String> {
    REG.lock()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

pub fn last_error(id: &str) -> Option<String> {
    LAUNCH_ERR.lock().ok().and_then(|m| m.get(id).cloned())
}

#[cfg(test)]
mod sidecar_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-rt-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 一个手写协议的最小插件。故意不用 SDK——先证明协议本身能跑通，
    /// SDK 只是把这几十行包起来，它坏了不该说明协议坏了。
    const FIXTURE: &str = r#"
process.stdin.setEncoding('utf8');
let buf = '';
function send(o) { process.stdout.write(JSON.stringify(o) + '\n'); }
process.stdin.on('data', (d) => {
  buf += d;
  let i;
  while ((i = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, i);
    buf = buf.slice(i + 1);
    if (!line.trim()) continue;
    let f;
    try { f = JSON.parse(line); } catch (e) { continue; }
    if (f.method === 'plugin.ping') {
      send({ id: f.id, ok: true, data: { pong: true, cwd: process.cwd(), pid: process.pid } });
    } else if (f.method === 'plugin.shutdown') {
      send({ id: f.id, ok: true, data: {} });
      setTimeout(() => process.exit(0), 10);
    } else {
      send({ id: f.id, ok: false, error: { code: 'no_such_method', message: '没有这个方法' } });
    }
  }
});
send({ method: 'plugin.ready', params: {} });
"#;

    fn node_ok() -> bool {
        crate::host::background(node_exe())
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[test]
    fn 真实进程能握手收尸() {
        if !node_ok() {
            // 明说跳过，不假装通过——这条验证的是"本机有没有 Node"，不是逻辑
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("ok");
        fs::write(dir.join("index.js"), FIXTURE).unwrap();

        let sc = Sidecar::spawn(&dir, "index.js", "com.test.rt").expect("应当能起来");
        let v = sc.rpc.call("plugin.ping", json!({}), Duration::from_secs(10)).unwrap();
        assert_eq!(v["pong"], true);
        // 工作目录必须是插件目录：插件按相对路径读自己的资源，靠的就是这一条
        assert!(
            v["cwd"].as_str().unwrap_or("").replace('\\', "/").ends_with(
                dir.file_name().unwrap().to_string_lossy().as_ref()
            ),
            "cwd 不对：{}",
            v["cwd"]
        );

        // 未实现的方法要拿到结构化错误，而不是超时或断开
        let e = sc.rpc.call("nope", json!({}), Duration::from_secs(10)).unwrap_err();
        assert_eq!(e.code, "no_such_method");

        sc.stop(Duration::from_secs(3));
        assert!(!sc.alive(), "停完不该还活着");
    }

    #[test]
    fn 插件崩了等待方立刻知道() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("crash");
        // 启动就崩：用来验证"进程没了"这件事会被立刻传出去，而不是让调用方等到超时
        fs::write(dir.join("index.js"), "process.exit(3);").unwrap();
        let sc = Sidecar::spawn(&dir, "index.js", "com.test.crash").expect("应当能起来");
        std::thread::sleep(Duration::from_millis(200));
        let e = sc
            .rpc
            .call("plugin.ping", json!({}), Duration::from_secs(3))
            .expect_err("应当失败");
        assert!(e.code == "closed" || e.code == "write_failed", "错误码不对：{e:?}");
    }
}

#[cfg(test)]
mod subscribe_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-sub-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 启动即订阅，之后每收到一条 event.act 就往 got.txt 追加一行
    const FIXTURE: &str = r#"
const fs = require('fs');
const path = require('path');
const dir = process.env.QGENIE_PLUGIN_DIR;
const got = path.join(dir, 'got.txt');
const send = (o) => process.stdout.write(JSON.stringify(o) + '\n');
send({ id: 1, method: 'agent.on', params: {} });

let buf = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (d) => {
  buf += d;
  let i;
  while ((i = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, i);
    buf = buf.slice(i + 1);
    if (!line.trim()) continue;
    let f;
    try { f = JSON.parse(line); } catch (e) { continue; }
    if (f.id === 1 && f.method === undefined) {
      fs.writeFileSync(path.join(dir, 'ready.txt'), f.ok ? 'yes' : 'no');
    }
    // Other runner tests broadcast concurrently on the same topic.
    if (f.method === 'event.act' && f.params?.serial === 'test-subscription') {
      fs.appendFileSync(got, (f.params && f.params.kind ? f.params.kind : '?') + '\n');
    }
  }
});
"#;

    fn node_ok() -> bool {
        crate::host::background(node_exe())
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn wait_for(p: &Path, secs: f64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs_f64(secs);
        while std::time::Instant::now() < deadline {
            if p.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        false
    }

    #[test]
    fn 订阅后能收到广播_停掉后不再发() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("act");
        fs::write(dir.join("index.js"), FIXTURE).unwrap();
        let id = "com.test.sub";
        start(id, &dir, "index.js", &["device.read".to_string()], HashMap::new(), json!({})).expect("应当能起来");

        assert!(wait_for(&dir.join("ready.txt"), 8.0), "插件没订阅成功");
        assert_eq!(fs::read_to_string(dir.join("ready.txt")).unwrap(), "yes");

        broadcast(TOPIC_ACT, &json!({ "kind": "tap", "serial":"test-subscription" }));
        let got = dir.join("got.txt");
        assert!(wait_for(&got, 5.0), "订阅了却没收到事件");
        assert_eq!(fs::read_to_string(&got).unwrap().trim(), "tap");

        // 停掉之后不能再往一个死进程里写。这里只要不 panic、不卡住就算对
        stop(id);
        broadcast(TOPIC_ACT, &json!({ "kind": "tap", "serial":"test-subscription" }));
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-life-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 会订阅、会写注记，然后一直等着
    const FIXTURE: &str = r#"
const send = (o) => process.stdout.write(JSON.stringify(o) + '\n');
send({ id: 1, method: 'agent.on', params: {} });
send({ id: 2, method: 'agent.note', params: { text: '我在盯着' } });
let buf = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (d) => {
  buf += d;
  let i;
  while ((i = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, i);
    buf = buf.slice(i + 1);
    if (!line.trim()) continue;
    const f = JSON.parse(line);
    if (f.id !== undefined && f.method === undefined) continue;
    if (f.method === 'plugin.shutdown') process.exit(0);
  }
});
"#;

    fn node_ok() -> bool {
        crate::host::background(node_exe())
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[test]
    fn 停掉之后宿主侧不留注册() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        // 测试里没有真正的 agent 服务（那是 setup 时注入的），给个空壳，
        // 好让 agent.note 这条路也能走到——不然账本里永远少一项，等于没测
        struct Stub;
        impl AgentSvc for Stub {
            fn note_target(&self,_:&Grants,_:&Value)->Result<String,RpcErr>{Ok("test".into())}
            fn note(&self, _p: &str, _avd:&str, _t: &str) -> Result<Value, String> {
                Ok(json!({ "pending": 1 }))
            }
        }
        set_agent(Arc::new(Stub));
        let dir = tmp("cycle");
        fs::write(dir.join("index.js"), FIXTURE).unwrap();
        let id = "com.test.life";
        start(id, &dir, "index.js", &["device.read".to_string(), "agent.invoke".to_string()], HashMap::new(), json!({}))
            .expect("应当能起来");
        std::thread::sleep(Duration::from_millis(700));

        // 起来之后账本上应当有这三样
        let l = ledger(id);
        assert!(l.contains(&"runtime".to_string()), "{l:?}");
        assert!(l.contains(&"sub:act".to_string()), "{l:?}");
        assert!(l.contains(&"note".to_string()), "{l:?}");

        stop(id);
        assert!(ledger(id).is_empty(), "停完账本必须清空：{:?}", ledger(id));
        assert!(!running().contains(&id.to_string()), "进程登记没清");
    }

    /// 启停多轮之后账本仍然是空的。
    /// 真实进程每轮都要起一个 node，跑 20 轮太慢，这里跑 5 轮——
    /// 而"20 轮"那份压力由 ledger_tests 里的纯逻辑测试覆盖着。
    #[test]
    fn 反复启停不累积() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("many");
        fs::write(dir.join("index.js"), FIXTURE).unwrap();
        let id = "com.test.life2";
        for i in 0..5 {
            start(id, &dir, "index.js", &["device.read".to_string(), "agent.invoke".to_string()], HashMap::new(), json!({}))
                .unwrap_or_else(|e| panic!("第 {i} 轮起不来：{e}"));
            std::thread::sleep(Duration::from_millis(300));
            stop(id);
            assert!(ledger(id).is_empty(), "第 {i} 轮之后账本没清空");
        }
    }
}

#[cfg(test)]
mod sdk_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-sdk-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn node_ok() -> bool {
        crate::host::background(node_exe())
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// 把真 SDK 拷进插件目录。测的是作者实际会用的那份代码，不是测试里另写一份。
    fn install_sdk(plugin_dir: &Path) {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk");
        let dst = plugin_dir.join("sdk");
        fs::create_dir_all(&dst).unwrap();
        for f in ["index.js", "index.d.ts", "package.json"] {
            fs::copy(src.join(f), dst.join(f)).unwrap_or_else(|e| panic!("拷 {f} 失败：{e}"));
        }
    }

    /// 用 SDK 写一个最小插件：注册一个工具、拿配置、订阅事件
    const PLUGIN: &str = r#"
import { definePlugin } from './sdk/index.js';

export default definePlugin(async (ctx) => {
  ctx.log('起来了，配置是 ' + JSON.stringify(ctx.config));
  ctx.tools.register({
    name: 'probe',
    run: async (args) => 'ok:' + (args && args.x),
  });
  ctx.on('act', (e) => ctx.log('收到 act ' + e.kind));
});
"#;

    #[test]
    fn 用sdk写的插件能被调起来() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("tool");
        install_sdk(&dir);
        fs::write(dir.join("index.mjs"), PLUGIN).unwrap();

        let id = "com.test.sdk";
        start(
            id,
            &dir,
            "index.mjs",
            &["device.read".to_string()],
            HashMap::new(),
            json!({ "greeting": "你好" }),
        )
        .expect("应当能起来");

        // 给它一点时间跑完 setup
        std::thread::sleep(Duration::from_millis(900));

        let out = call_tool(id, "probe", &json!({ "x": 7 })).expect("工具应当能跑");
        assert_eq!(out, "ok:7");

        // 没注册的工具要报清楚，而不是超时
        let e = call_tool(id, "nope", &json!({})).expect_err("应当失败");
        assert!(e.contains("no_such_tool"), "{e}");

        stop(id);
    }

    /// 界面那条路（plugin_rt_call）也要过闸门：界面不能绕过 manifest 的声明
    #[test]
    fn 界面不能直接调宿主方法() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("ui");
        install_sdk(&dir);
        fs::write(
            dir.join("index.mjs"),
            "import { definePlugin } from './sdk/index.js';
export default definePlugin(async (ctx) => {
  ctx.handle('ui.sum', (p) => (p.a || 0) + (p.b || 0));
});
",
        )
        .unwrap();
        let id = "com.test.sdk3";
        start(id, &dir, "index.mjs", &[], HashMap::new(), json!({})).expect("应当能起来");
        std::thread::sleep(Duration::from_millis(800));

        // 宿主方法：明确拒绝，而不是让它超时
        let e = call_plugin(id, "device.tap", json!({"serial":"x"}), Duration::from_secs(2))
            .expect_err("应当被拒");
        assert!(e.contains("宿主方法"), "{e}");

        // 插件自己的方法：界面能调到
        let v = call_plugin(id, "ui.sum", json!({"a":2,"b":3}), Duration::from_secs(3)).unwrap();
        assert_eq!(v, json!(5));

        stop(id);
    }
}

#[cfg(test)]
mod crash_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-crash-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn node_ok() -> bool {
        crate::host::background(node_exe())
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// 自己正常退出（码 0）不该被当成崩溃重启——
    /// 否则一个"干完活就退出"的插件会变成永不停歇的重启循环。
    #[test]
    fn 正常退出不重启() {
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("clean");
        fs::write(dir.join("index.js"), "process.exit(0);").unwrap();
        let id = "com.test.clean";
        start(id, &dir, "index.js", &[], HashMap::new(), json!({})).expect("应当能起来");
        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            !running().contains(&id.to_string()),
            "正常退出后不该还在运行表里"
        );
        assert!(ledger(id).is_empty(), "账本要清掉");
        assert!(last_error(id).is_none(), "正常退出不该留错误");
    }

    /// 连续崩溃会按退避重启，几次之后放弃并留下可读的原因。
    ///
    /// 这条要等 1+2+3 秒的退避，接近 8 秒，所以默认不跑：
    /// 每次保存都跑 8 秒会让人开始跳过测试，那比不测更糟。
    /// 想跑：`QGENIE_SLOW_TESTS=1 cargo test 崩溃会放弃`
    #[test]
    fn 崩溃会按退避重启然后放弃() {
        if std::env::var("QGENIE_SLOW_TESTS").is_err() {
            eprintln!("跳过：设 QGENIE_SLOW_TESTS=1 才跑（约 8 秒）");
            return;
        }
        if !node_ok() {
            eprintln!("跳过：本机没有 node");
            return;
        }
        let dir = tmp("boom");
        fs::write(dir.join("index.js"), "process.exit(1);").unwrap();
        let id = "com.test.boom";
        start(id, &dir, "index.js", &[], HashMap::new(), json!({})).expect("应当能起来");

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if last_error(id).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let e = last_error(id).expect("放弃重启后必须留下原因");
        assert!(e.contains("连续崩溃"), "{e}");
        assert!(!running().contains(&id.to_string()), "放弃后不该还在跑");
        assert!(ledger(id).is_empty(), "放弃后账本要清空");
        if let Ok(mut m) = LAUNCH_ERR.lock() {
            m.remove(id);
        }
    }
}


#[cfg(test)]
mod call_log_tests {
    use super::*;

    fn rec(at: u64, method: &str, cap: &str, ok: bool, code: &str) -> CallRec {
        CallRec { at, method: method.into(), cap: cap.into(), ok, code: code.into() }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qgenie-calls-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("calls.json")
    }

    /// 落盘只写方法/能力/结果码；参数里的控件文字、消息正文不能进文件。
    #[test]
    fn 调用记录落盘再读回() {
        let path = tmp("roundtrip");
        let calls = vec![
            rec(100, "device.list", "device.read", true, ""),
            rec(200, "device.tap", "device.input", false, "forbidden"),
        ];
        write_calls_to(&path, &calls).unwrap();
        let back = read_calls_from(&path);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].method, "device.list");
        assert_eq!(back[1].code, "forbidden");
        let txt = std::fs::read_to_string(&path).unwrap();
        assert!(!txt.contains("params"), "记录里不该有参数");
        assert!(!txt.contains("TextView"), "更不该有控件文字");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// 文件坏了当成空记录：调用统计不该让插件页打不开。
    #[test]
    fn 损坏的调用记录当成空() {
        let path = tmp("broken");
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_calls_from(&path).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// 第一次记录时插件数据目录还不存在，写文件要自己建目录。
    #[test]
    fn 写调用记录会自动建目录() {
        let root = std::env::temp_dir().join(format!("qgenie-calls-mk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("nested").join("calls.json");
        write_calls_to(&path, &[rec(1, "device.list", "device.read", true, "")]).unwrap();
        assert!(path.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn grants(caps: &[&str], scopes: &[(&str, &[&str])]) -> Grants {
        let caps: Vec<String> = caps.iter().map(|s| s.to_string()).collect();
        let scopes: HashMap<String, Vec<String>> = scopes
            .iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect();
        Grants::with_scopes(&caps, scopes)
    }

    /// 没设作用域 = 不限制。这条必须成立，否则老数据（只有 approved、没有 scopes）
    /// 升级后会把所有调用都拒掉。
    #[test]
    fn 没有作用域就是不限制() {
        let g = grants(&["device.read"], &[]);
        assert!(g.allows("device.read", "emulator-5554"));
        assert!(g.allows("device.read", "随便什么"));
    }

    /// 空列表和"没设"是同一个意思，不能变成"什么都不许"。
    #[test]
    fn 空作用域列表也当不限制() {
        let g = grants(&["device.read"], &[("device.read", &[])]);
        assert!(g.allows("device.read", "emulator-5554"));
    }

    #[test]
    fn 作用域只放行列出来的对象() {
        let g = grants(&["device.input"], &[("device.input", &["Pixel_8_API_34"])]);
        assert!(g.allows("device.input", "Pixel_8_API_34"));
        assert!(!g.allows("device.input", "emulator-5556"));
    }

    /// 作用域里出现没批准的能力，不能让它生效——授权表可能比清单旧。
    #[test]
    fn 未批准的能力带作用域也不生效() {
        let g = grants(&["device.read"], &[("device.input", &["x"])]);
        assert!(!g.has("device.input"));
        // 就算调用方绕过 has 直接问 allows，也不该拿到那条作用域
        assert!(g.scope_of("device.input").is_empty());
    }

    /// 域名后缀匹配要挡住"看起来像"的邻居域。
    #[test]
    fn 域名只放行自己和自己子域() {
        let list: Vec<String> = vec!["example.com".into()];
        assert!(host_allowed(&list, "example.com"));
        assert!(host_allowed(&list, "api.example.com"));
        assert!(!host_allowed(&list, "evilexample.com"), "不能被子串匹配骗过去");
        assert!(!host_allowed(&list, "example.com.evil.net"));
    }

    #[test]
    fn 空域名列表等于不限制() {
        assert!(host_allowed(&[], "anything.example"));
    }
}

#[cfg(test)]
mod node_tests {
    use super::*;

    /// 没找到 Node 时，错误里必须说清"怎么办"和"找过哪儿"。
    /// 这条盯的是真实踩到的坑：机器上没装 Node，界面只显示「启动 node 失败」，
    /// 用户不知道是没装、没权限、还是路径不对。
    #[test]
    fn 找不到node时给出三个办法和搜索路径() {
        let tried = vec![PathBuf::from(r"C:\Program Files\nodejs\node.exe")];
        let hint = spawn_hint("node", &tried);
        assert!(hint.contains("没有找到 Node"), "{hint}");
        assert!(hint.contains("QGENIE_NODE"), "{hint}");
        assert!(hint.contains("找过这些位置"), "{hint}");
        // 第一行必须自带完整指引：列表上只显示第一行
        let first = hint.lines().next().unwrap_or("");
        assert!(first.contains("装一个") && first.contains("QGENIE_NODE"), "第一行要能单独看懂：{first}");
        assert!(hint.contains("Program Files"), "要列出探测过的路径：{hint}");
    }

    /// 找到了但起不来是另一类问题：不该再让用户去装 Node。
    #[test]
    fn 找到了但起不来时不再提示安装() {
        let hint = spawn_hint(r"C:\some\node.exe", &[]);
        assert!(!hint.contains("nodejs.org"), "不该让人重装：{hint}");
        assert!(hint.contains("执行权限") || hint.contains("还在"), "{hint}");
    }

    /// 候选列表里必须有内置 Node 的约定位置，打包后靠它生效。
    #[test]
    fn 候选里包含内置node位置() {
        let list = node_candidates();
        let has_bundled = list.iter().any(|p| p.ends_with(crate::platform::executable("node"))
            && p.parent().map(|d| d.file_name() == Some(std::ffi::OsStr::new("node"))).unwrap_or(false));
        assert!(has_bundled, "缺少 <程序目录>/node/node.exe：{list:?}");
    }

    #[test]
    fn 高阶插件能力目录作用域防穿越与设置项校验() {
        let base = std::env::temp_dir().join(format!(
            "qgenie_fs_scope_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let allowed = base.join("proj");
        let sibling = base.join("proj_evil");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let ok_file = allowed.join("app-debug.apk");
        let evil_file = sibling.join("secret.txt");
        std::fs::write(&ok_file, b"ok").unwrap();
        std::fs::write(&evil_file, b"no").unwrap();

        let old_sig = fs_snapshot_sig(&allowed);
        let renamed = allowed.join("other.apk");
        std::fs::rename(&ok_file, &renamed).unwrap();
        assert_ne!(old_sig.4, fs_snapshot_sig(&allowed).4);
        std::fs::rename(&renamed, &ok_file).unwrap();
        let scopes = vec![allowed.to_string_lossy().to_string()];
        assert!(path_allowed(&scopes, &ok_file.to_string_lossy(), false).is_ok());
        assert!(
            path_allowed(&scopes, &allowed.join("sub/new.txt").to_string_lossy(), true).is_ok(),
            "授权目录内允许新建文件"
        );
        // 兄弟前缀绕过（proj_evil 不得命中 proj）
        assert!(
            path_allowed(&scopes, &evil_file.to_string_lossy(), false).is_err(),
            "兄弟前缀路径必须被拒绝"
        );
        // 禁止 .. 穿越
        assert!(
            path_allowed(&scopes, "../proj_evil/secret.txt", false).is_err(),
            ".. 目录穿越必须被拒绝"
        );

        // settings 命名空间与键名校验
        assert!(valid_setting_ns("global") && valid_setting_ns("system") && valid_setting_ns("secure"));
        assert!(!valid_setting_ns("global;rm -rf /"));
        assert!(valid_setting_key("http_proxy") && valid_setting_key("animator_duration_scale"));
        assert!(!valid_setting_key("http_proxy;id"));

        // 所有新注册的方法都正确关联了能力表里的有效能力
        for m in [
            "device.app.install",
            "device.app.launch",
            "device.app.stop",
            "device.app.clear",
            "device.app.restart",
            "device.shell",
            "device.settings.get",
            "device.settings.put",
            "device.settings.delete",
            "fs.stat",
            "fs.list",
            "fs.read",
            "fs.write",
            "fs.watch",
            "fs.unwatch",
            "avd.list",
            "avd.start",
            "avd.stop",
            "ui.set_button",
        ] {
            let def = METHODS.iter().find(|x| x.name == m).expect("METHODS 缺少高阶方法");
            if let Some(cap) = def.cap {
                assert!(
                    crate::tool::Cap::by_id(cap).is_some(),
                    "方法 {m} 引用了未登记能力 {cap}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn plugin_net_fetch_loopback_scope_redirect_and_limits() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        assert!(host_allowed(&["example.com".into()], "api.example.com."));
        assert!(!host_allowed(&["example.com".into()], "evilexample.com"));
        assert!(!host_allowed(&[], ""));

        let scopes = vec!["127.0.0.1".to_string()];
        // Userinfo spoofing & non-HTTP schemes rejected as bad_params before network
        for bad in [
            "http://127.0.0.1@evil.example/a",
            "http://user:secret@127.0.0.1/a",
            "file:///etc/passwd",
            "http://127.0.0.1/\r\nInjected: 1",
        ] {
            let err = plugin_net_fetch(bad, &scopes, Duration::from_secs(2), None).unwrap_err();
            assert_eq!(err.code, "bad_params", "{bad}");
            assert!(!err.message.contains("secret"));
        }

        // Disallowed initial host rejected as forbidden
        let denied = plugin_net_fetch("http://localhost:9/test?key=SECRET", &scopes, Duration::from_secs(2), None).unwrap_err();
        assert_eq!(denied.code, "forbidden");
        assert!(!denied.message.contains("SECRET"));

        // Target server on 127.0.0.1 (used for same-scope redirect destination)
        let allowed_dst = TcpListener::bind("127.0.0.1:0").unwrap();
        let allowed_dst_addr = allowed_dst.local_addr().unwrap();
        let dst_worker = std::thread::spawn(move || {
            let (mut s, _) = allowed_dst.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello plugin").unwrap();
        });

        // Unauthorized target listener (must NEVER receive any connection on cross-scope redirect!)
        let forbidden_dst = TcpListener::bind("127.0.0.1:0").unwrap();
        forbidden_dst.set_nonblocking(true).unwrap();
        let forbidden_port = forbidden_dst.local_addr().unwrap().port();
        let forbidden_hits = Arc::new(AtomicUsize::new(0));

        // Origin server on 127.0.0.1 serving 4 cases:
        // 0: 302 same-scope redirect -> allowed_dst_addr
        // 1: 302 cross-scope redirect -> http://localhost:<forbidden_port>/steal?tok=PRIV_TOK
        // 2: 200 oversized > 256 KB streaming body
        // 3: stalled response exceeding timeout
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_worker = std::thread::spawn(move || {
            for step in 0..4 {
                let (mut s, _) = origin.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                match step {
                    0 => write!(
                        s,
                        "HTTP/1.1 302 Found\r\nLocation: http://{allowed_dst_addr}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap(),
                    1 => write!(
                        s,
                        "HTTP/1.1 302 Found\r\nLocation: http://localhost:{forbidden_port}/steal?tok=PRIV_TOK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap(),
                    2 => {
                        s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
                        let _ = s.write_all(&vec![b'x'; 270_000]);
                    }
                    _ => {
                        std::thread::sleep(Duration::from_millis(350));
                    }
                }
            }
        });

        let mut scope_map = HashMap::new();
        scope_map.insert("net.egress".into(), scopes.clone());
        let grants = Grants::with_scopes(&["net.egress".into()], scope_map);
        let subs = Arc::new(Mutex::new(Subs::default()));

        // Case 0: same-scope redirect through `handle("net.fetch")` succeeds
        let ok = handle(
            "com.test.net",
            &grants,
            &subs,
            &json!({}),
            "net.fetch",
            json!({ "url": format!("http://{origin_addr}/start") }),
        )
        .unwrap();
        assert_eq!(ok["status"], 200);
        assert_eq!(ok["body"], "hello plugin");
        assert_eq!(ok["bytes"], 12);

        // Case 1: cross-scope redirect to `localhost` blocked before connecting, no query secret leaked
        let cross_err = handle(
            "com.test.net",
            &grants,
            &subs,
            &json!({}),
            "net.fetch",
            json!({ "url": format!("http://{origin_addr}/cross") }),
        )
        .unwrap_err();
        assert_eq!(cross_err.code, "forbidden");
        assert!(cross_err.message.contains("localhost") && !cross_err.message.contains("PRIV_TOK"), "{}", cross_err.message);
        if forbidden_dst.accept().is_ok() {
            forbidden_hits.fetch_add(1, Ordering::SeqCst);
        }
        assert_eq!(forbidden_hits.load(Ordering::SeqCst), 0, "禁止向未授权重定向目标发起连接");

        // Case 2: > 256 KB response rejected
        let big_err = plugin_net_fetch(&format!("http://{origin_addr}/big"), &scopes, Duration::from_secs(3), None).unwrap_err();
        assert_eq!(big_err.code, "net_failed");
        assert!(big_err.message.contains("256 KB"), "{}", big_err.message);

        // Case 3: timeout enforced promptly
        let t0 = std::time::Instant::now();
        let tm_err = plugin_net_fetch(&format!("http://{origin_addr}/slow"), &scopes, Duration::from_millis(120), None).unwrap_err();
        assert_eq!(tm_err.code, "net_failed");
        assert!(tm_err.message.contains("超时") && t0.elapsed() < Duration::from_secs(2), "{}", tm_err.message);

        dst_worker.join().unwrap();
        origin_worker.join().unwrap();
    }
}
