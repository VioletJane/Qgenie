//! Windows 原生选择器。所有入口共享一个非排队的占用标记。
use std::sync::atomic::{AtomicBool, Ordering};

static OPEN: AtomicBool = AtomicBool::new(false);
struct Guard;
impl Guard {
    fn take() -> Option<Self> {
        OPEN.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
pub async fn choose(
    window: tauri::WebviewWindow,
    folder: bool,
    title: &'static str,
) -> Result<Option<String>, String> {
    let Some(guard) = Guard::take() else {
        return Ok(None);
    };
    let owner = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    // 选择器需要独立 STA 和消息循环，不在 Tauri 的异步执行线程上阻塞。
    let (tx, mut rx) = tauri::async_runtime::channel(1);
    std::thread::Builder::new()
        .name("qgenie-picker".into())
        .spawn(move || {
            let result = show(owner, folder, title).map_err(|e| format!("打开选择窗口失败：{e}"));
            drop(guard);
            let _ = tx.blocking_send(result);
        })
        .map_err(|e| e.to_string())?;
    rx.recv().await.ok_or("选择窗口已退出")?
}

#[cfg(not(windows))]
pub async fn choose(
    _: tauri::WebviewWindow,
    _: bool,
    _: &'static str,
) -> Result<Option<String>, String> {
    Err("当前系统不支持原生选择窗口".into())
}

#[cfg(windows)]
fn show(owner: isize, folder: bool, title: &str) -> windows::core::Result<Option<String>> {
    use windows::{
        core::{w, HSTRING},
        Win32::{
            Foundation::{ERROR_CANCELLED, HWND},
            System::Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
            },
            UI::Shell::{
                Common::COMDLG_FILTERSPEC, FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM,
                FOS_NOCHANGEDIR, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
            },
        },
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    // COM 对象在同一线程创建和释放，路径内存由 Shell 分配。
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = Apartment;
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut opts = dlg.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR;
        if folder {
            opts |= FOS_PICKFOLDERS;
        } else {
            dlg.SetFileTypes(&[
                COMDLG_FILTERSPEC {
                    pszName: w!("所有文件"),
                    pszSpec: w!("*.*"),
                },
                COMDLG_FILTERSPEC {
                    pszName: w!("图片"),
                    pszSpec: w!("*.png;*.jpg;*.jpeg;*.webp"),
                },
                COMDLG_FILTERSPEC {
                    pszName: w!("文本"),
                    pszSpec: w!("*.txt;*.xml;*.json"),
                },
            ])?;
        }
        dlg.SetOptions(opts)?;
        dlg.SetTitle(&HSTRING::from(title))?;
        if let Err(e) = dlg.Show(Some(HWND(owner as _))) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(e);
        }
        let raw = dlg.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(Some(path?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_pickers_do_not_queue() {
        let first = Guard::take().unwrap();
        assert!(std::thread::spawn(|| Guard::take().is_none())
            .join()
            .unwrap());
        drop(first);
        assert!(Guard::take().is_some());
    }
}
