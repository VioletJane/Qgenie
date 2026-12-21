//! Platform-specific discovery and process control. No startup probing.
use std::{path::{Path,PathBuf}, process::Command};
#[cfg(windows)]
use std::process::Stdio;

pub(crate) const OS: &str = std::env::consts::OS;
pub(crate) fn executable(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

pub(crate) fn background(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    configure(&mut cmd);
    cmd
}

pub(crate) fn configure(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

#[cfg(windows)]
pub(crate) fn kill_tree(pid: u32) {
    let mut cmd = background("taskkill");
    cmd.args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = cmd.output();
}

#[cfg(not(windows))]
pub(crate) fn kill_tree(pid: u32) {
    // Only signal our own isolated process group, never the server's group.
    if pid > 1 {
        let _ = background("kill").args(["-KILL","--",&format!("-{pid}")]).status();
    }
}

#[cfg(windows)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    // Only a missing PID or a signalled process is proof of exit.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let alive = WaitForSingleObject(h, 0) != 0;
        CloseHandle(h);
        alive
    }
}

#[cfg(windows)]
#[test]
fn current_process_is_alive() {
    assert!(pid_alive(std::process::id()));
}

#[cfg(target_os="linux")]
pub(crate) fn pid_alive(pid:u32)->bool {
    std::path::Path::new("/proc").join(pid.to_string()).try_exists().unwrap_or(true)
}
#[cfg(not(any(target_os="linux", windows)))]
pub(crate) fn pid_alive(_:u32)->bool { true }

pub(crate) fn kill_pid(pid: u32) {
    if pid <= 1 || pid > i32::MAX as u32 {
        return;
    }
    #[cfg(windows)]
    {
        let _ = crate::host::background("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
    }
    #[cfg(not(windows))]
    {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}

// Agent programs require a real absolute file. WindowsApps aliases may open the store.
pub(crate) fn usable_program(path: &Path) -> bool {
    path.is_absolute() && path.is_file() && !path.parent().and_then(Path::file_name)
        .is_some_and(|dir| dir.eq_ignore_ascii_case("WindowsApps"))
}

fn discover(name: &str, extensions: &[&str], accept: fn(&Path)->bool) -> PathBuf {
    if Path::new(name).is_absolute() || name.contains(['/', '\\']) {
        return name.into();
    }
    let suffixes = if Path::new(name).extension().is_some() { &[""][..] } else { extensions };
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for ext in suffixes {
                let candidate = dir.join(format!("{name}{ext}"));
                if accept(&candidate) { return candidate; }
            }
        }
    }
    name.into()
}

pub(crate) fn resolve_host_program(name: &str) -> PathBuf {
    #[cfg(windows)]
    let suffixes = [".exe", ".EXE", ".cmd", ".CMD", ".bat", ".BAT", ".com", ".COM"];
    #[cfg(not(windows))]
    let suffixes = [""];
    discover(name, &suffixes, usable_program)
}

pub(crate) fn resolve_mcp_program(name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let ext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let suffixes = ext.split(';').map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>();
        discover(name, &suffixes, Path::is_file)
    }
    #[cfg(not(windows))]
    { name.into() }
}

pub fn node_exe() -> String {
    if let Ok(v) = std::env::var("QGENIE_NODE") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    for p in node_candidates() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if !p.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0) { continue; }
        }
        if p.is_file() {
            return p.to_string_lossy().to_string();
        }
    }
    "node".to_string()
}

/// 探测过的候选路径。单独抽出来是为了让错误信息能列出「我找过哪儿」——
/// 用户照着列表一看就知道自己的安装位置在不在里面。
pub fn node_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    out.push(crate::paths::runtime().join("node").join(executable("node")));
    #[cfg(target_os="linux")]
    {
        if let Some(path) = std::env::var_os("PATH") {
            out.extend(std::env::split_paths(&path).filter(|d| d.is_absolute()).map(|d| d.join("node")));
        }
        for bin in ["/usr/local/bin/node", "/usr/bin/node", "/bin/node"] {
            let p = PathBuf::from(bin);
            if !out.contains(&p) { out.push(p); }
        }
    }
    #[cfg(windows)]
    {
        for env in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(env) {
                out.push(PathBuf::from(base).join("nodejs").join("node.exe"));
            }
        }
        // nvm-windows：%APPDATA%\nvm\v22.1.0\node.exe，版本目录名排序不保证新，
        // 所以取"能读到的最新一个"——老版本也能跑，只是不如新的稳。
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let nvm = PathBuf::from(appdata).join("nvm");
            let mut found: Vec<PathBuf> = std::fs::read_dir(&nvm)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.path().join("node.exe"))
                        .filter(|p| p.is_file())
                        .collect()
                })
                .unwrap_or_default();
            found.sort();
            found.reverse();
            out.extend(found);
        }
    }
    out
}
