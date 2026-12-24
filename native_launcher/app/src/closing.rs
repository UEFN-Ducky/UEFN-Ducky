//! How a Ducky ends: its window is gone within [`LIMIT`] whatever hangs, and after an update the
//! next Ducky first waits for the last one, and ends a window that stayed ([`see_off`]).
//!
//! Dec 24 2026: the last window hung after an update, hidden and without its backend, and kept
//! the port. The new one came up on another port, so agents and chat pictures were refused until
//! a restart. What hung isn't known: the next time [`step`] tells it in the next start's record.

use std::ffi::OsString;
use std::time::{Duration, Instant};

use backend::proc::{self, Table};
use ducky_instance::process::{is_ducky, is_ducky_name};

/// A closing window is gone by then. The slowest it closes when nothing hangs: 5 s for its
/// backend, 7 s for the browser's files, then the logins are locked (cut short, a helper does it).
pub const LIMIT: Duration = Duration::from_secs(20);
/// The next Ducky gives the last window this long once its backend has ended.
const HANGS_AFTER: Duration = Duration::from_secs(LIMIT.as_secs() + 5);
/// And that backend this long, which still ends its terminals. One that is there even then goes
/// on: this start goes to its Ducky, as any other does.
const BACKEND_LIMIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(50);

/// A start after an update (`--after-update <the last backend>`) waits here until the last Ducky
/// has ended, its window too: it would hand this start to that one. True when the window hung and
/// was ended here.
pub fn see_off(args: &[OsString], cfg: &ducky_instance::Config) -> bool {
    let at = args.iter().position(|arg| arg == crate::rollback::AFTER_UPDATE_ARG);
    let Some(last) = at.and_then(|at| args.get(at + 1)?.to_str()?.parse().ok()) else { return false };
    // Read before the wait: a window that closes clears it.
    let window = ducky_instance::pidfile::read_panel_pid(&cfg.panel_pid_path());
    if !ends(last, BACKEND_LIMIT) {
        return false;
    }
    let Some(window) = window.filter(|pid| !ends(*pid, HANGS_AFTER)) else { return false };
    let procs = proc::table();
    let left = left_behind(&procs, window, std::process::id(), is_backend);
    left.is_some_and(|name| end(window, name)) && ends(window, HANGS_AFTER)
}

/// End the window called `name`, whatever hangs in it.
#[cfg(windows)]
fn end(window: u32, name: &str) -> bool {
    proc::terminate(window.into(), name)
}

/// The same on Linux and macOS. `proc::terminate` only asks there (SIGTERM), and a window takes
/// that itself (`linux::on_end_signals`): one that hangs never answers.
#[cfg(unix)]
fn end(window: u32, _name: &str) -> bool {
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    // SAFETY: no pointers; a window that is gone answers -1.
    i32::try_from(window).is_ok_and(|pid| pid > 0 && unsafe { kill(pid, SIGKILL) } == 0)
}

/// The Ducky `pid` ends within `limit`.
fn ends(pid: u32, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while is_ducky(pid) {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(POLL);
    }
    true
}

fn is_backend(pid: i64) -> bool {
    proc::cmdline(pid).0.iter().any(|arg| arg == crate::argv::BACKEND_FLAG)
}

/// The program name of `window` when it is the last Ducky's and may be ended: older than this
/// start (`me`) and without a backend. A Ducky the person opened meanwhile has one.
fn left_behind(procs: &Table, window: u32, me: u32, is_backend: impl Fn(i64) -> bool) -> Option<&str> {
    let (window, me) = (procs.get(&window.into())?, procs.get(&me.into())?);
    let lives = procs.values().any(|proc| proc.ppid == window.pid && is_backend(proc.pid));
    (is_ducky_name(&window.name) && window.started < me.started && !lives).then_some(window.name.as_str())
}

#[cfg(windows)]
pub use limit::{end_within, step, take_note};

#[cfg(windows)]
mod limit {
    use std::path::Path;
    use std::sync::{Mutex, Once, PoisonError};
    use std::time::Duration;

    /// In the crash folder: the step a window hung in.
    const NOTE: &str = "closing_hung.txt";
    static STEP: Mutex<&str> = Mutex::new("running");

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn TerminateProcess(process: *mut std::ffi::c_void, code: u32) -> i32;
    }

    /// What the closing window does now.
    pub fn step(name: &'static str) {
        *STEP.lock().unwrap_or_else(PoisonError::into_inner) = name;
    }

    /// End this process after `limit` if it still runs then, and leave its step in `folder`. Only
    /// the first call counts.
    pub fn end_within(limit: Duration, folder: &Path) {
        static ASKED: Once = Once::new();
        let note = folder.join(NOTE);
        ASKED.call_once(|| {
            std::thread::spawn(move || {
                std::thread::sleep(limit);
                let hung = *STEP.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = std::fs::write(note, hung);
                // SAFETY: this process' own handle. Not `exit`: that runs every library's end
                // first, which may wait for what hangs.
                unsafe { TerminateProcess(GetCurrentProcess(), 0) };
            });
        });
    }

    /// The step the last window hung in, told once.
    pub fn take_note(folder: &Path) -> Option<String> {
        let note = folder.join(NOTE);
        let hung = std::fs::read_to_string(&note).ok()?;
        let _ = std::fs::remove_file(note);
        Some(hung)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_window_without_a_backend_is_ended() {
        const DUCKY: &str = "UEFN-Ducky.exe";
        let me = (9, 1, DUCKY, 100.0);
        let window = (5, 1, DUCKY, 50.0);
        // Process 6 is a backend.
        let ended = |rows: &[(i64, i64, &str, f64)]| {
            let row = |(pid, ppid, name, started): &(i64, i64, &str, f64)| {
                (*pid, proc::Proc { pid: *pid, ppid: *ppid, name: name.to_string(), started: *started, ..Default::default() })
            };
            left_behind(&rows.iter().map(row).collect(), 5, 9, |pid| pid == 6).is_some()
        };
        assert!(ended(&[me, window]));
        assert!(ended(&[me, window, (7, 5, DUCKY, 51.0)]), "its helper for the browser's logins is no backend");
        assert!(ended(&[me, window, (6, 9, DUCKY, 101.0)]), "another window's backend");
        assert!(!ended(&[me, window, (6, 5, DUCKY, 51.0)]), "it runs");
        assert!(!ended(&[me, (5, 1, DUCKY, 101.0)]), "started after this one");
        assert!(!ended(&[me, (5, 1, "chrome.exe", 50.0)]), "another program has its number now");
        assert!(!ended(&[me]), "gone");
    }

    #[cfg(unix)]
    #[test]
    fn a_window_that_never_answers_is_ended_anyway() {
        use std::io::{BufRead, BufReader};
        // It takes SIGTERM and does nothing about it; left alone it finishes after 10 s.
        let script = "trap '' TERM; echo ready; for i in 1 2 3 4 5 6 7 8 9 10; do sleep 1; done";
        let mut child = std::process::Command::new("sh").args(["-c", script]).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut said = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut said).unwrap();
        assert!(end(child.id(), "sh"));
        assert!(!child.wait().unwrap().success(), "ended, not finished");
    }

    #[cfg(windows)]
    const CHILD_ENV: &str = "DUCKY_TEST_HANGING_CLOSE_DIR";

    /// Not a real test: a window that hangs while it closes, when the next test starts it.
    #[cfg(windows)]
    #[test]
    fn hanging_child() {
        let Some(folder) = std::env::var_os(CHILD_ENV).map(std::path::PathBuf::from) else { return };
        step("browser_pages");
        end_within(Duration::from_millis(300), &folder);
        end_within(Duration::from_secs(3600), &folder);
        loop {
            std::thread::park();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_window_that_hangs_ends_by_itself_and_leaves_its_step() {
        let folder = std::env::temp_dir().join(format!("ducky-hanging-close-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "closing::tests::hanging_child", "--test-threads=1"])
            .env(CHILD_ENV, &folder)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > until {
                let _ = child.kill();
                panic!("it still hangs");
            }
            std::thread::sleep(POLL);
        };
        assert!(status.success(), "no crash for whoever waits for it: {status}");
        assert_eq!(take_note(&folder).as_deref(), Some("browser_pages"));
        assert_eq!(take_note(&folder), None, "told once");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
