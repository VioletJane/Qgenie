//! `adb track-devices` 客户端退出绑定：Windows 独立 Job Object，Linux `PDEATHSIG`。
use std::{
    ffi::OsStr,
    process::{Child, Command, Stdio},
};

fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = crate::host::background(program);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let ppid = unsafe { libc::getpid() };
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 && libc::getppid() != ppid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    cmd
}

pub(super) fn spawn(adb: &str) -> std::io::Result<Child> {
    let mut cmd = command(adb);
    cmd.arg("track-devices");
    cmd.spawn()
}

#[cfg(windows)]
pub(super) struct Job(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0); }
    }
}

#[cfg(windows)]
pub(super) fn bind(child: &Child) -> Option<Job> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let guard = Job(job);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
            && AssignProcessToJobObject(job, child.as_raw_handle() as _) != 0;
        ok.then_some(guard)
    }
}

#[cfg(not(windows))]
pub(super) struct Job;
#[cfg(not(windows))]
pub(super) fn bind(_child: &Child) -> Option<Job> { None }

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn track子进程随宿主句柄回收且不连带孙进程() {
        const ROLE: &str = "QGENIE_TRACK_ROLE";
        const META: &str = "QGENIE_TRACK_META";
        let arg = "avd::track::tests::track子进程随宿主句柄回收且不连带孙进程";
        match std::env::var(ROLE).as_deref() {
            Ok("grand") => {
                let done = std::path::PathBuf::from(std::env::var(META).unwrap()).with_extension("done");
                let t0 = Instant::now();
                while !done.exists() && t0.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                return;
            }
            Ok("child") => {
                #[cfg(windows)]
                {
                    #[link(name = "kernel32")]
                    extern "system" { fn GetConsoleWindow() -> isize; }
                    assert_eq!(unsafe { GetConsoleWindow() }, 0);
                }
                let meta = std::env::var(META).unwrap();
                let grand = crate::host::background(std::env::current_exe().unwrap())
                    .env(ROLE, "grand").env(META, &meta).args(["--exact", arg]).spawn().unwrap();
                std::fs::write(&meta, grand.id().to_string()).unwrap();
                std::thread::sleep(Duration::from_secs(10));
                return;
            }
            _ => {}
        }

        let meta = std::env::temp_dir().join(format!("qgenie-track-{}.pid", std::process::id()));
        let done = meta.with_extension("done");
        let (_a, _b) = (std::fs::remove_file(&meta), std::fs::remove_file(&done));
        let (meta_s, exe) = (meta.to_string_lossy().into_owned(), std::env::current_exe().unwrap());
        let (mut child, job, gpid) = std::thread::spawn(move || {
            let mut c = command(&exe);
            let child = c.env(ROLE, "child").env(META, &meta_s).args(["--exact", arg]).spawn().unwrap();
            let (job, t0) = (bind(&child), Instant::now());
            loop {
                if let Some(id) = std::fs::read_to_string(&meta_s).ok().and_then(|s| s.trim().parse().ok()) {
                    break (child, job, id);
                }
                assert!(t0.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(20));
            }
        }).join().unwrap();

        #[cfg(windows)]
        assert!(job.is_some() && child.try_wait().unwrap().is_none());
        let t_reap = Instant::now();
        drop(job);
        let _ = child.wait().unwrap();
        assert!(t_reap.elapsed() < Duration::from_secs(3), "track client was not reaped promptly");
        let grand_survived = crate::platform::pid_alive(gpid);
        let _ = std::fs::write(&done, b"1");
        let _ = std::fs::remove_file(&meta);
        std::thread::sleep(Duration::from_millis(50));
        let _ = std::fs::remove_file(&done);
        assert!(grand_survived, "grandchild (simulated adb server) must stay alive");
    }
}
