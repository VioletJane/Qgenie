//! Shared transport only. Payloads, callbacks and cancellation belong to one request.
#[cfg(test)]
mod tests;
use crate::token_trace::{Timing, Wire};
use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

use crate::http::{IO, Route};
thread_local! {static ROUTE:std::cell::RefCell<Option<Route>>=const { std::cell::RefCell::new(None) };}
pub(crate) struct RouteGuard(Option<Route>, std::marker::PhantomData<std::rc::Rc<()>>);
impl Drop for RouteGuard {
    fn drop(&mut self) {
        ROUTE.set(self.0.take());
    }
}
pub(crate) fn route_scope() -> RouteGuard {
    #[cfg(not(test))]
    let route = crate::host::model_proxy();
    #[cfg(test)]
    let route = None;
    RouteGuard(ROUTE.replace(Some(route)), std::marker::PhantomData)
}

struct Pool {
    client: Client,
    connections: Mutex<VecDeque<(std::net::SocketAddr, std::net::SocketAddr)>>,
}
type Cache = VecDeque<([u8; 32], Arc<Pool>)>;
static POOLS: Mutex<Cache> = Mutex::new(VecDeque::new());

fn pool(
    url: &Url,
    headers: &[(String, String)],
    proxy: Option<(String, Vec<String>)>,
) -> Result<Arc<Pool>, String> {
    let mut hash = Sha256::new();
    hash.update(url.origin().ascii_serialization());
    hash.update(serde_json::to_vec(&(headers, &proxy)).unwrap());
    let key: [u8; 32] = hash.finalize().into();
    let mut pools = POOLS.lock().unwrap();
    if let Some(i) = pools.iter().position(|(k, _)| k == &key) {
        let entry = pools.remove(i).unwrap();
        let pool = entry.1.clone();
        pools.push_back(entry);
        return Ok(pool);
    }
    let builder = crate::http::builder(proxy)?;
    let client = builder.build().map_err(|_| "无法初始化模型网络客户端")?;
    let pool = Arc::new(Pool {
        client,
        connections: Mutex::default(),
    });
    if pools.len() >= 16 {
        pools.pop_front();
    }
    pools.push_back((key, pool.clone()));
    Ok(pool)
}

enum Event {
    Headers(u16, Option<u64>, Timing),
    Data(Vec<u8>, u64),
    End,
    Error(bool, &'static str),
}
struct Pending(tokio::task::JoinHandle<()>);
impl Drop for Pending {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn send(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&serde_json::Value>,
    stream: bool,
    wire: &Wire,
    remaining: &dyn Fn() -> Result<u64, String>,
    idle: Duration,
    mut line: impl FnMut(&str) -> Result<bool, String>,
) -> Result<(String, u64), String> {
    let url = Url::parse(url).map_err(|_| "模型地址无效")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("模型地址无效".into());
    }
    let mut payload = body.map(|v| serde_json::to_vec(v).unwrap());
    let mut proxy = ROUTE
        .with_borrow(Clone::clone)
        .unwrap_or_else(crate::host::model_proxy);
    #[cfg(test)]
    if url.host_str() == Some("127.0.0.1") && ROUTE.with_borrow(|r| r.is_none()) {
        proxy = None;
    }
    'route: loop {
        let started = Instant::now();
        let timeout = Duration::from_secs(remaining()?.max(1));
        let pool = pool(&url, headers, proxy.clone())?;
        let mut req = pool
            .client
            .request(method.parse().map_err(|_| "无效请求方法")?, url.clone())
            .timeout(timeout);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        if stream {
            req = req.header("Accept", "text/event-stream, application/json");
        }
        let bytes = payload.as_ref().map_or(0, Vec::len);
        if let Some(data) = payload.take() {
            req = req.header("Content-Type", "application/json").body(data);
        }
        let (tx, rx) = mpsc::channel();
        let _pending = Pending(IO.spawn(async move {
            let ms = || started.elapsed().as_millis() as u64;
            let mut resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Event::Error(
                        e.is_connect(),
                        if e.is_timeout() {
                            "模型请求超时"
                        } else if e.is_builder() {
                            "模型请求参数无效"
                        } else {
                            "模型连接失败"
                        },
                    ));
                    return;
                }
            };
            let reused = resp
                .extensions()
                .get::<hyper_util::client::legacy::connect::HttpInfo>()
                .map(|info| {
                    let pair = (info.local_addr(), info.remote_addr());
                    let mut list = pool.connections.lock().unwrap();
                    let found = list.contains(&pair);
                    if !found {
                        if list.len() >= 32 {
                            list.pop_front();
                        }
                        list.push_back(pair);
                    }
                    found
                });
            let timing = Timing {
                bytes,
                protocol: format!("{:?}", resp.version()),
                reused,
                headers_ms: Some(ms()),
                ..Default::default()
            };
            let retry = resp
                .headers()
                .get("retry-after")
                .and_then(|h| h.to_str().ok()?.parse().ok());
            if tx
                .send(Event::Headers(resp.status().as_u16(), retry, timing))
                .is_err()
            {
                return;
            }
            let mut size = 0;
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        size += chunk.len();
                        if size > 64 * 1024 * 1024 {
                            let _ = tx.send(Event::Error(false, "模型响应过大"));
                            return;
                        }
                        if tx.send(Event::Data(chunk.to_vec(), ms())).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(Event::End);
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(Event::Error(
                            false,
                            if e.is_timeout() {
                                "模型请求超时"
                            } else {
                                "模型响应传输中断"
                            },
                        ));
                        return;
                    }
                }
            }
        }));
        let mut last = started;
        let mut check = started;
        let mut status = 0;
        let mut retry = None;
        let mut data = Vec::new();
        let mut scanned = 0;
        let mut finished = false;
        loop {
            if check.elapsed() >= Duration::from_millis(80) {
                remaining()?;
                check = Instant::now();
            }
            if last.elapsed() >= idle || started.elapsed() >= timeout {
                return Err(if last == started && stream {
                    "模型首段响应超时"
                } else {
                    "模型请求超时"
                }
                .into());
            }
            match rx.recv_timeout(Duration::from_millis(80)) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err("模型响应传输中断".into()),
                Ok(Event::Headers(code, wait, timing)) => {
                    status = code;
                    retry = wait;
                    wire.network.replace(Some(timing));
                }
                Ok(Event::Error(connect, e)) => {
                    if connect && status == 0 && proxy.take().is_some() {
                        payload = body.map(|v| serde_json::to_vec(v).unwrap());
                        wire.fallback("Proxy");
                        continue 'route;
                    }
                    return Err(e.into());
                }
                Ok(Event::Data(chunk, ms)) => {
                    if let Some(t) = wire.network.borrow_mut().as_mut() {
                        t.first_ms.get_or_insert(ms);
                    }
                    data.extend(chunk);
                    if stream && status == 200 {
                        let mut consumed = 0;
                        for end in (scanned..data.len()).filter(|&i| data[i] == b'\n') {
                            let raw = &data[consumed..=end];
                            consumed = end + 1;
                            let text = std::str::from_utf8(raw).map_err(|_| "读取模型响应失败")?;
                            if !finished && line(text)? {
                                last = Instant::now();
                            }
                            finished |= text.trim() == "data: [DONE]";
                        }
                        data.drain(..consumed);
                        scanned = data.len();
                    } else {
                        last = Instant::now();
                    }
                }
                Ok(Event::End) => break,
            }
        }
        let text = String::from_utf8(data).map_err(|_| "读取模型响应失败")?;
        if status != 200 {
            let suffix = retry
                .map(|n| format!(" Retry-After={n}"))
                .unwrap_or_default();
            return Err(format!(
                "模型返回 HTTP {status}: {}{suffix}",
                super::extract_error_message(&text)
            ));
        }
        if stream && !finished && !text.is_empty() {
            line(&text)?;
        }
        return Ok((text, started.elapsed().as_millis() as u64));
    }
}
