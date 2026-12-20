use base64::Engine;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use crate::bridge::{AppHandle, Manager};

#[derive(Clone, serde::Serialize)]
pub struct Frame {
    pub serial: String,
    #[serde(rename = "streamId")]
    pub stream_id: u64,
    pub data: String,
    pub ms: u64,
    pub bytes: usize,
}

/// 循环抓帧。当前用 `exec-out screencap -p`，软件渲染下约 700ms/帧。
/// 这是骨架阶段的可用下限，后续换成 scrcpy-server（H.264 推流）即可到 60fps，
/// 只需替换本模块，前端不必改动。
pub fn spawn(app: AppHandle, adb: String, serial: String, stream_id: u64, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut fails = 0u32;
        let min_gap = Duration::from_millis(60);

        while !stop.load(Ordering::Relaxed) {
            let t0 = Instant::now();

            let out = crate::host::background(&adb)
                .args(["-s", &serial, "exec-out", "screencap", "-p"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output();

            if stop.load(Ordering::Relaxed) { break; }
            match out {
                Ok(o) if o.status.success() && o.stdout.len() > 64 => {
                    fails = 0;
                    let frame = Frame {
                        serial: serial.clone(),
                        stream_id,
                        data: format!(
                            "data:image/png;base64,{}",
                            base64::engine::general_purpose::STANDARD.encode(&o.stdout)
                        ),
                        ms: t0.elapsed().as_millis() as u64,
                        bytes: o.stdout.len(),
                    };

                    // 缓存最新帧，供前端轮询兜底
                    if let Some(st) = app.try_state::<crate::AppState>() {
                        let mut slots = st.preview.lock().unwrap();
                        let Some(slot) = slots.get_mut(&serial).filter(|s| s.id == stream_id) else { break };
                        slot.latest = Some(frame.clone());
                    }

                    // 事件推送，供前端与 WebUI 订阅
                    crate::emit_both(&app, "frame", frame);
                }
                _ => {
                    fails += 1;
                    if fails > 20 {
                        crate::emit_both(&app, "preview-lost", serde_json::json!({"serial":serial,"streamId":stream_id}));
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(350));
                }
            }

            let spent = t0.elapsed();
            if spent < min_gap {
                std::thread::sleep(min_gap - spent);
            }
        }
    });
}
