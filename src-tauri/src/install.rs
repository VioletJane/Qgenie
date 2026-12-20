//! 安装生命周期。临时文件名只含宿主生成的数字，不把本机文件名插入设备 shell。
use std::sync::atomic::{AtomicU64, Ordering};
use std::{path::Path, time::Instant};

#[derive(Default, Debug)]
pub(crate) struct Timing {
    pub push_ms: Option<u64>,
    pub install_ms: Option<u64>,
    pub bytes: u64,
    pub remote: bool,
    pub combined: bool,
    pub retry_abi: bool,
    pub cleanup_failed: bool,
}
impl Timing {
    pub fn describe(&self) -> String {
        let mode = if self.remote {
            "网络 ADB"
        } else {
            "本地 ADB"
        };
        let mut fields = vec![mode.to_owned(), crate::host::human_size(self.bytes)];
        if let Some(ms) = self.push_ms {
            fields.push(format!("传输 {ms} ms"));
        }
        if let Some(ms) = self.install_ms {
            let phase = if self.combined {
                "ADB 传输与安装合计"
            } else {
                "设备安装"
            };
            fields.push(format!("{phase} {ms} ms"));
        }
        if self.retry_abi {
            fields.push("设备不支持指定 ABI，已重试".into());
        }
        if self.cleanup_failed {
            fields.push("设备临时包清理失败".into());
        }
        fields.join(" · ")
    }
}

fn unsupported(text: &str, flag: &str) -> bool {
    let s = text.to_ascii_lowercase();
    (s.contains(flag) || (flag == "-z" && s.contains("'z'")))
        && [
            "unknown option",
            "unrecognized option",
            "invalid option",
            "unknown argument",
            "unsupported option",
        ]
        .iter()
        .any(|p| s.contains(p))
}
fn successful(ok: bool, text: &str) -> bool {
    ok && text.lines().any(|s| s.trim() == "Success")
}

pub fn install(
    adb: &str,
    serial: &str,
    local: &str,
    timing: &mut Timing,
) -> Result<String, String> {
    install_with_options(adb, serial, local, timing, false)
}

pub(crate) fn install_with_options(
    adb: &str,
    serial: &str,
    local: &str,
    timing: &mut Timing,
    allow_test: bool,
) -> Result<String, String> {
    let path = Path::new(local);
    timing.bytes = path
        .metadata()
        .map_err(|e| format!("读取 APK 失败：{e}"))?
        .len();
    timing.remote = crate::avd::is_wireless_serial(serial);
    let apk = crate::apk_abi_counts(path);
    let mut abis = Vec::new();
    if !apk.is_empty() {
        if let Ok(o) = crate::host::background(adb)
            .args(["-s", serial, "shell", "getprop", "ro.product.cpu.abilist"])
            .output()
        {
            if o.status.success() {
                abis = String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
        }
    }
    let forced = crate::pick_install_abi(&abis, &apk);
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let note = execute(
        local,
        forced.as_ref().map(|p| p.0.as_str()),
        timing,
        allow_test,
        |args| {
            let out = crate::host::background(adb)
                .args(["-s", serial])
                .args(args)
                .output()
                .map_err(|e| format!("调用 adb 失败：{e}"))?;
            Ok((
                out.status.success(),
                format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
                .trim()
                .to_string(),
            ))
        },
    );
    match note {
        Ok(()) => {
            let extra = forced
                .filter(|_| !timing.retry_abi)
                .map(|p| format!("（{}）", p.1))
                .unwrap_or_default();
            Ok(format!(
                "已安装：{file}{extra}。设备已确认成功，无需再查 installed。"
            ))
        }
        Err(e) => {
            let mut detail = crate::explain_install_error(&e);
            if e.contains("NO_MATCHING_ABIS") {
                detail.push_str(&format!(" 设备 ABI={abis:?}，安装包 ABI={apk:?}"));
            }
            Err(format!("安装失败：{detail}"))
        }
    }
}

fn execute(
    local: &str,
    abi: Option<&str>,
    timing: &mut Timing,
    allow_test: bool,
    mut run: impl FnMut(&[&str]) -> Result<(bool, String), String>,
) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = format!(
        "/data/local/tmp/qgenie-{}-{nonce}-{}.apk",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    // 网络 ADB 的 APK 大部分内容已经压缩，避免重复压缩。旧 adb 不支持 -Z 时使用普通 push。
    let t = Instant::now();
    let mut push = if timing.remote {
        run(&["push", "-Z", local, &tmp])
    } else {
        run(&["push", local, &tmp])
    };
    if timing.remote && matches!(&push,Ok((false,msg)) if unsupported(msg,"-z")) {
        push = run(&["push", local, &tmp]);
    }
    timing.push_ms = Some(t.elapsed().as_millis() as u64);
    let result = (|| {
        let (ok, msg) = push?;
        if !ok {
            let lower = msg.to_ascii_lowercase();
            // 设备禁止临时目录写入或剩余空间不足时，尝试原有 adb 流式安装。
            if ![
                "permission denied",
                "read-only file system",
                "no space left",
            ]
            .iter()
            .any(|k| lower.contains(k))
            {
                return Err(format!("APK 传输失败：{msg}"));
            }
            timing.combined = true;
            let _ = run(&["shell", "rm", "-f", &tmp]);
        }
        let start = Instant::now();
        let mut selected = abi;
        loop {
            let mut args = if timing.combined {
                vec!["install", "-r"]
            } else {
                vec!["shell", "pm", "install", "-r"]
            };
            if allow_test {
                args.push("-t");
            }
            if let Some(a) = selected {
                args.extend(["--abi", a]);
            }
            args.push(if timing.combined { local } else { &tmp });
            let answer = run(&args);
            timing.install_ms = Some(start.elapsed().as_millis() as u64);
            let (ok, msg) = answer?;
            if successful(ok, &msg) {
                return Ok(());
            }
            if selected.is_some() && unsupported(&msg, "--abi") {
                selected = None;
                timing.retry_abi = true;
                continue;
            }
            return Err(if msg.is_empty() {
                "设备未确认安装成功".into()
            } else {
                msg
            });
        }
    })();
    timing.cleanup_failed = !matches!(run(&["shell", "rm", "-f", &tmp]), Ok((true, _)));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 热装允许测试包但不强制降级() {
        for dev in [true, false] {
            let mut installed = false;
            execute("debug.apk", None, &mut Timing::default(), dev, |args| {
                if args.contains(&"install") {
                    assert_eq!(args.contains(&"-t"), dev);
                    assert!(!args.contains(&"-d"));
                    installed = true;
                }
                Ok((true, "Success".into()))
            }).unwrap();
            assert!(installed);
        }
    }

    #[test]
    fn 网络安装只传一次且复用临时包重试架构() {
        let mut timing = Timing {
            remote: true,
            ..Default::default()
        };
        let mut calls = Vec::new();
        execute("a b.apk", Some("arm64-v8a"), &mut timing, false, |args| {
            calls.push(args.iter().map(|v| v.to_string()).collect::<Vec<_>>());
            if args.contains(&"--abi") {
                Ok((false, "Unknown option --abi".into()))
            } else {
                Ok((true, "Success".into()))
            }
        })
        .unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0][..3], ["push", "-Z", "a b.apk"]);
        assert_eq!(calls[3][..3], ["shell", "rm", "-f"]);
        assert!(calls.iter().all(|c| c.last() == calls[0].last()));
        assert!(timing.push_ms.is_some() && timing.install_ms.is_some() && timing.retry_abi);
    }
    #[test]
    fn 安装失败不重传不误判且清理临时文件() {
        let mut timing = Timing::default();
        let mut count = 0;
        let e = execute("x.apk", Some("x86"), &mut timing, false, |args| {
            count += 1;
            if args.contains(&"install") {
                return Ok((false, "Failure [NOT_Success]".into()));
            }
            Ok((true, "".into()))
        })
        .unwrap_err();
        assert!(e.contains("Failure"));
        assert_eq!(count, 3);
        assert!(!timing.cleanup_failed);
        assert!(!successful(false, "Success"));
    }
    #[test]
    fn 旧推送与禁止临时目录都有回退() {
        let mut timing = Timing {
            remote: true,
            ..Default::default()
        };
        execute("local.apk", None, &mut timing, false, |args| {
            if args.contains(&"-Z") {
                return Ok((false, "unknown option -Z".into()));
            }
            if args[0] == "push" {
                return Ok((false, "Permission denied".into()));
            }
            if args[0] == "install" {
                assert_eq!(args.last(), Some(&"local.apk"));
            }
            Ok((true, "Success".into()))
        })
        .unwrap();
        assert!(timing.combined);
    }
}
