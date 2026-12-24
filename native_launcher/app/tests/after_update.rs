//! After an update the new Ducky takes the last one's place, on the usual port.
//!
//! Dec 24 2026: the last window stayed, hidden and without its backend, and kept the port. The
//! new window came up on another one, so an agent's browser tools and chat pictures were refused
//! until a restart. And a Ducky updated in the tray gave its start to the closing one: none was
//! left. This runs the real launcher and its real backend, hidden, as an update starts them.
#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// A start of the debug build, on a busy PC too.
const START: Duration = Duration::from_secs(120);

#[link(name = "ntdll")]
extern "system" {
    fn NtSuspendProcess(process: *mut std::ffi::c_void) -> i32;
}

/// One hidden Ducky; ended with the test (its backend ends with its stdin).
struct Ducky(Child);

impl Ducky {
    fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Ducky {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

/// A PC of its own for the Duckies of one test: data folder, home, port and page.
struct Pc {
    dir: PathBuf,
    /// The panel port; the window's page is one below.
    port: u16,
}

impl Pc {
    fn new(name: &str) -> Pc {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("after-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let page = dir.join("app/frontend/ui_web/web/dist");
        std::fs::create_dir_all(&page).unwrap();
        std::fs::write(page.join("index.html"), "<html>own page</html>").unwrap();
        // Below the numbers Windows hands out to anybody.
        let free = |port: u16| TcpListener::bind(("127.0.0.1", port)).is_ok();
        let first = 20_000 + (std::process::id() % 10_000) as u16;
        let port = (first..first + 1_000).step_by(2).find(|p| free(*p) && free(*p - 1)).expect("a free pair of ports");
        Pc { dir, port }
    }

    fn data(&self) -> PathBuf {
        self.dir.join("UEFN-Ducky")
    }

    fn start(&self, args: &[&str]) -> Ducky {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_Ducky-Launcher"));
        // A run from a Ducky terminal inherits that app's hand-off, ports and services: none here.
        for (name, _) in std::env::vars() {
            if name.starts_with("UEFN_DUCKY_") || name.starts_with("DUCKY_") {
                cmd.env_remove(name);
            }
        }
        // The real app's files are never touched, no site called, no UEFN, no workflow run.
        for name in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME"] {
            cmd.env(name, &self.dir);
        }
        for name in ["DUCKY_SERVICES", "DUCKY_WORKFLOW_SCHEDULER"] {
            cmd.env(name, "off");
        }
        // Hidden without `--background` too: that flag also decides who takes a start.
        for name in ["UEFN_DUCKY_START_HIDDEN", "UEFN_DUCKY_LAUNCHER_HOP", "UEFN_DUCKY_NO_DIALOGS"] {
            cmd.env(name, "1");
        }
        cmd.env("UEFN_DUCKY_PANEL_PORT", self.port.to_string()).env("UEFN_DUCKY_BACKEND_EXE", self.dir.join("app/UEFN-Ducky.exe"));
        Ducky(cmd.args(args).stdin(Stdio::null()).spawn().unwrap())
    }

    /// The backend that published its `/mcp` last.
    fn backend(&self) -> Option<i64> {
        let raw = std::fs::read(self.data().join("rust_mcp.json")).ok()?;
        serde_json::from_slice::<Value>(&raw).ok()?["pid"].as_i64()
    }

    /// The Ducky a second launch goes to.
    fn living(&self) -> Option<u32> {
        ducky_instance::pidfile::read_panel_pid(&self.data().join("panel.pid"))
    }

    /// What the usual port answers to the window's page.
    fn page(&self) -> String {
        let mut out = String::new();
        if let Ok(mut to) = TcpStream::connect(("127.0.0.1", self.port - 1)) {
            let _ = to.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = to.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
            let _ = to.read_to_string(&mut out);
        }
        out
    }

    /// Exit in Settings.
    fn exit(&self) {
        let secret = ducky_instance::http::local_secret(&self.data());
        let told = ducky_instance::http::post_json_with(self.port - 1, "/__panel_api/exit_all", b"{}", Duration::from_secs(10), secret.as_deref());
        assert!(told, "the living Ducky takes Exit");
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait<T>(what: &str, limit: Duration, mut look: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + limit;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < until, "waited {limit:?} for {what}");
        thread::sleep(Duration::from_millis(100));
    }
}

/// `ducky` is the one: its backend runs (not `last`, the one before), later launches go to it and
/// its page is on the usual port. The backend's pid.
fn is_up(pc: &Pc, ducky: &mut Ducky, last: Option<i64>) -> i64 {
    let backend = wait("its backend", START, || {
        assert!(ducky.runs(), "this Ducky left its place to another one");
        pc.backend().filter(|pid| Some(*pid) != last)
    });
    let pid = ducky.0.id();
    wait("its place in panel.pid", START, || (pc.living() == Some(pid)).then_some(()));
    let page = pc.page();
    assert!(page.starts_with("HTTP/1.1 200") && page.contains("own page"), "the usual port answers {page:?}");
    backend
}

#[test]
fn an_update_in_the_tray_leaves_the_new_ducky() {
    let pc = Pc::new("tray");
    let mut last = pc.start(&["--background"]);
    let backend = is_up(&pc, &mut last, None);

    // The switch: the backend starts the next version, ends its terminals, then its Ducky closes.
    let mut next = pc.start(&["--after-update", &backend.to_string(), "--background"]);
    thread::sleep(Duration::from_secs(2));
    pc.exit();
    wait("the last Ducky's end", Duration::from_secs(30), || (!last.runs()).then_some(()));
    is_up(&pc, &mut next, Some(backend));
}

#[test]
fn a_last_window_that_hangs_is_ended_and_the_new_one_has_its_port() {
    let pc = Pc::new("hangs");
    let mut last = pc.start(&[]);
    let backend = is_up(&pc, &mut last, None);

    // As on Dec 24 2026: its backend has ended, the window hangs and holds the port.
    // SAFETY: the test's own child, whose handle `last` holds.
    assert_eq!(unsafe { NtSuspendProcess(last.0.as_raw_handle()) }, 0);
    let killed = Command::new("taskkill").args(["/F", "/PID", &backend.to_string()]).output().unwrap();
    assert!(killed.status.success(), "{}", String::from_utf8_lossy(&killed.stderr));

    let mut next = pc.start(&["--after-update", &backend.to_string()]);
    is_up(&pc, &mut next, Some(backend));
    assert!(!last.runs(), "the hanging window is gone");
}
