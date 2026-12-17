//! `Ducky-Launcher.exe` and `Ducky-Backend.exe` of a Windows install: this one small EXE under
//! both names, handing the start to `UEFN-Ducky.exe` beside it (the launcher, with the backend
//! built in). Each used to be its own ~55 MB copy, and three of them pushed the update pack
//! over the Store's upload limit (1.2.543).
//!
//! - `Ducky-Launcher.exe` (old shortcuts, the Run key, an older root's hop): starts
//!   `UEFN-Ducky.exe` with the same arguments and exits, as the launcher's own rename hop does.
//! - `Ducky-Backend.exe` (IDE configs' stdio `mcp`, `migrate`, `--ensure-panel` …): runs
//!   `UEFN-Ducky.exe --backend` with the same arguments, stdio and environment, waits, and
//!   exits with its code. Killing this process ends that one too (a kill-on-close job).
//! - `host\UEFN-Ducky-Bridge.exe` (IDE configs from before `Ducky-Backend mcp`): runs
//!   `UEFN-Ducky.exe bridge` the same way; it was a second 37 MB copy of the Python app
//!   that only handed the session on to the backend.
//!
//! A copy inside `host\` starts the launcher one folder up, never the Python app beside it.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const TARGET: &str = "UEFN-Ducky.exe";
const BACKEND_FLAG: &str = "--backend";
const BRIDGE: &str = "bridge";
const HOST_DIR: &str = "host";

/// What to start for an EXE named `name`: its arguments, `--backend` first for the backend
/// name (`bridge` for the bridge's), and whether to wait for it.
fn plan(name: &str, args: Vec<OsString>) -> (Vec<OsString>, bool) {
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let lead = if stem.eq_ignore_ascii_case("Ducky-Backend") {
        BACKEND_FLAG
    } else if stem.eq_ignore_ascii_case("UEFN-Ducky-Bridge") {
        BRIDGE
    } else {
        // `--version` is read back (the installer check compares it): wait for the answer
        let asks = args.first().is_some_and(|a| a.as_os_str() == "--version");
        return (args, asks);
    };
    // `UEFN-Ducky-Bridge.exe bridge --port N` (what configs say) and the bare form alike
    let mut out = vec![OsString::from(lead)];
    out.extend(args.into_iter().skip_while(|a| lead == BRIDGE && a.as_os_str() == BRIDGE));
    (out, true)
}

/// The child's exit code as one byte. Windows crash codes (0xC0000005) are negative as i32:
/// clamping made them 0, so an IDE saw a crashed backend as success. Anything out of range
/// is a failure.
fn exit_byte(code: Option<i32>) -> u8 {
    match code {
        Some(c @ 0..=255) => c as u8,
        _ => 1,
    }
}

/// The launcher: beside this EXE, or one folder up from `host\`.
fn target(me: &Path) -> PathBuf {
    let dir = me.parent().unwrap_or(Path::new("."));
    let in_host = dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case(HOST_DIR));
    match dir.parent() {
        Some(root) if in_host => root.join(TARGET),
        _ => dir.join(TARGET),
    }
}

fn main() -> ExitCode {
    let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("Ducky-Launcher.exe"));
    let name = me.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (args, wait) = plan(&name, std::env::args_os().skip(1).collect());
    let mut cmd = Command::new(target(&me));
    cmd.args(&args);
    if !wait {
        return if cmd.spawn().is_ok() { ExitCode::SUCCESS } else { ExitCode::from(1) };
    }
    let Ok(mut child) = cmd.spawn() else { return ExitCode::from(1) };
    #[cfg(windows)]
    job::join(&child);
    match child.wait() {
        Ok(status) => ExitCode::from(exit_byte(status.code())),
        Err(_) => ExitCode::from(1),
    }
}

/// One kill-on-close job: when this forwarder ends, however it ends, its backend goes too.
/// Breakaway stays allowed, so the updater's `CREATE_BREAKAWAY_FROM_JOB` Setup outlives it.
#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const BREAKAWAY_OK: u32 = 0x0800;

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)] // Windows' layout: every field has its place
    struct BasicLimits {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct Limits {
        basic: BasicLimits,
        io: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, length: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    /// ponytail: a failed job only loses the kill-on-close; the forward itself still works.
    pub fn join(child: &std::process::Child) {
        // SAFETY: no name, default security; the handle is left open for this process's life.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return;
        }
        let mut limits = Limits::default();
        limits.basic.limit_flags = KILL_ON_JOB_CLOSE | BREAKAWAY_OK;
        // SAFETY: `limits` is the class's layout and says its own size; both handles are open.
        unsafe {
            if SetInformationJobObject(job, EXTENDED_LIMIT_INFORMATION, (&limits as *const Limits).cast(), std::mem::size_of::<Limits>() as u32) != 0 {
                AssignProcessToJobObject(job, child.as_raw_handle().cast());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_backend_name_runs_the_backend_and_waits() {
        assert_eq!(plan("Ducky-Backend.exe", os(&["mcp", "--x"])), (os(&["--backend", "mcp", "--x"]), true));
        assert_eq!(plan("ducky-backend.EXE", vec![]), (os(&["--backend"]), true));
    }

    #[test]
    fn the_launcher_name_starts_the_window_and_returns() {
        let args = os(&["uefn-ducky://store/x", "--background", "C:/a b.verse"]);
        assert_eq!(plan("Ducky-Launcher.exe", args.clone()), (args, false));
        // release/verify_installer_panel.py reads `Ducky-Launcher.exe --version`
        assert_eq!(plan("Ducky-Launcher.exe", os(&["--version"])), (os(&["--version"]), true));
    }

    #[test]
    fn the_bridge_name_runs_the_bridge_once() {
        assert_eq!(plan("UEFN-Ducky-Bridge.exe", os(&["bridge", "--port", "4200"])), (os(&["bridge", "--port", "4200"]), true));
        assert_eq!(plan("UEFN-Ducky-Bridge.exe", os(&["--port", "4200"])), (os(&["bridge", "--port", "4200"]), true));
        assert_eq!(plan("UEFN-Ducky-Bridge.exe", vec![]), (os(&["bridge"]), true));
    }

    #[test]
    fn a_crash_code_is_a_failure_never_success() {
        assert_eq!(exit_byte(Some(-1073741819)), 1); // 0xC0000005
        assert_eq!(exit_byte(Some(3)), 3);
        assert_eq!(exit_byte(Some(0)), 0);
        assert_eq!(exit_byte(Some(256)), 1);
        assert_eq!(exit_byte(None), 1);
    }

    #[test]
    fn it_starts_the_launcher_beside_it_or_above_host() {
        assert_eq!(target(Path::new("C:/Ducky/Ducky-Backend.exe")), Path::new("C:/Ducky").join("UEFN-Ducky.exe"));
        // host\UEFN-Ducky.exe is the Python app: a copy in host\ goes one folder up.
        assert_eq!(target(Path::new("C:/Ducky/host/UEFN-Ducky-Bridge.exe")), Path::new("C:/Ducky").join("UEFN-Ducky.exe"));
        assert_eq!(target(Path::new("C:/Ducky/Host/Ducky-Backend.exe")), Path::new("C:/Ducky").join("UEFN-Ducky.exe"));
    }
}
