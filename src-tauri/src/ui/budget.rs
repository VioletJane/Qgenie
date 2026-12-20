//! 一次感知共享绝对截止时间。嵌套调用只能缩短预算，不能重置它。
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub struct Budget<'a> {
    pub end: Instant,
    pub cancel: &'a AtomicBool,
}

impl<'a> Budget<'a> {
    pub fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            end: Instant::now() + Duration::from_secs(5),
            cancel,
        }
    }

    pub fn cap(self, ms: u64) -> Self {
        Self {
            end: self.end.min(Instant::now() + Duration::from_millis(ms)),
            ..self
        }
    }

    pub fn remaining(self) -> Result<Duration, String> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err("设备读取超时".into())
        } else {
            Ok(left)
        }
    }

    // 边读边等，避免大 XML / PNG 写满管道。超时只回收本次启动的 adb 客户端。
    pub fn output(self, cmd: &mut Command) -> Result<Vec<u8>, String> {
        let out = self.output_with_status(cmd)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(format!("adb {} {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
        }
    }

    // Shell 调用方还需要退出码和标准错误。
    pub fn output_with_status(self, cmd: &mut Command) -> Result<std::process::Output, String> {
        self.remaining()?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let (tx, rx) = std::sync::mpsc::channel();
        let drain = |pipe: Box<dyn Read + Send>, index: usize| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let result = pipe
                    .take(4 * 1024 * 1024 + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| e.to_string())
                    .and_then(|n| {
                        if n > 4 * 1024 * 1024 {
                            Err("设备输出超过 4 MiB".into())
                        } else {
                            Ok(buf)
                        }
                    });
                let _ = tx.send((index, result));
            });
        };
        drain(Box::new(child.stdout.take().unwrap()), 0);
        drain(Box::new(child.stderr.take().unwrap()), 1);
        drop(tx);
        let result = (|| {
            let mut data = [Vec::new(), Vec::new()];
            let mut count = 0;
            loop {
                let left = self.remaining()?;
                if count < 2 {
                    match rx.recv_timeout(left.min(Duration::from_millis(50))) {
                        Ok((index, bytes)) => {
                            data[index] = bytes?;
                            count += 1;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(_) => return Err("设备输出中断".into()),
                    }
                } else if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                    let [stdout, stderr] = data;
                    return Ok(std::process::Output { status, stdout, stderr });
                } else {
                    std::thread::sleep(left.min(Duration::from_millis(5)));
                }
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }
}

#[test]
fn 大输出同时排空双管道并保留退出码() {
    let mut cmd = Command::new(crate::runtime::node_exe());
    cmd.args(["-e", "process.stdout.write('x'.repeat(262144)); process.stderr.write('y'.repeat(262144)); process.exitCode=7"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = Budget::default().output_with_status(&mut cmd).unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout.len(), 262144);
    assert_eq!(out.stderr.len(), 262144);
}

impl Default for Budget<'_> {
    fn default() -> Self {
        static NEVER: AtomicBool = AtomicBool::new(false);
        Self::new(&NEVER)
    }
}
