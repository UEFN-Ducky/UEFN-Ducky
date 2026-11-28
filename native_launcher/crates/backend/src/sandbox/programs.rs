//! Apps and servers a sandbox launched (`backend/sandbox/jobs.py` and the program half of
//! `service.py`): started with the sandbox's environment, their output in a capped log, and
//! stopped whole (everything they started too).
//!
//! The child is a std process so its output can be copied to the log on two plain threads;
//! nothing ever waits on it blocking: liveness is `try_wait`, a stop polls it on tokio's clock.
//!
//! ponytail: no Job Object yet (windows-sys lacks `Win32_System_JobObjects` here), so the
//! memory cap is not set and a stop ends the process tree it can see. Add the feature and
//! a job per program when the cap matters.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::paths;

pub const LOG_CAP_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_PROGRAMS_PER_CHAT: usize = 8;
pub const MAX_PROGRAMS: usize = 24;

pub struct Program {
    pub conv_id: String,
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub started: f64,
    pub ports: Map<String, Value>,
    pub log: PathBuf,
    pub pid: u32,
    child: Mutex<Child>,
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Running programs in launch order.
static PROGRAMS: LazyLock<Mutex<Vec<Arc<Program>>>> = LazyLock::new(Mutex::default);

impl Program {
    pub fn alive(&self) -> bool {
        matches!(locked(&self.child).try_wait(), Ok(None))
    }

    fn exit_code(&self) -> Option<i64> {
        locked(&self.child).try_wait().ok().flatten().and_then(|status| status.code()).map(i64::from)
    }

    /// The program and everything it started (none once it ended).
    pub fn tree(&self, procs: &crate::proc::Table) -> Vec<i64> {
        if !self.alive() {
            return Vec::new();
        }
        let tree = crate::proc::tree(procs, i64::from(self.pid));
        if tree.is_empty() { vec![i64::from(self.pid)] } else { tree }
    }

    /// End it and everything it started; its exit code.
    pub async fn stop(&self, timeout: Duration) -> Option<i64> {
        let pid = i64::from(self.pid);
        let _ = tokio::task::spawn_blocking(move || {
            let name = crate::proc::table().get(&pid).map(|proc| proc.name.clone()).unwrap_or_default();
            crate::proc::terminate_tree(pid, &name)
        })
        .await;
        let _ = locked(&self.child).kill();
        let deadline = tokio::time::Instant::now() + timeout;
        while self.alive() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.exit_code()
    }

    pub fn row(&self, detail: Option<(&crate::proc::Table, &BTreeMap<i64, Vec<u16>>)>) -> Value {
        let mut row = json!({
            "pid": self.pid, "name": self.name, "started": (self.started * 10.0).round() / 10.0, "ports": self.ports,
            "alive": self.alive(), "log": self.log.to_string_lossy(),
        });
        if let Some((procs, listening)) = detail {
            let tree = self.tree(procs);
            let memory: u64 = tree.iter().filter_map(|pid| procs.get(pid)).map(|proc| proc.rss).sum();
            let mut ports: Vec<u16> = tree.iter().flat_map(|pid| listening.get(pid).cloned().unwrap_or_default()).collect();
            ports.sort_unstable();
            ports.dedup();
            row["command"] = json!(self.argv);
            row["cwd"] = json!(self.cwd);
            row["processes"] = json!(tree.len());
            row["memory_mb"] = json!(((memory as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0);
            row["listening"] = json!(ports);
        }
        row
    }
}

/// Listening TCP ports by process.
/// ponytail: no port table is read here yet (Python's psutil.net_connections); a program's
/// ports are the ones the sandbox gave it. Read `GetExtendedTcpTable` when that falls short.
pub fn listening() -> BTreeMap<i64, Vec<u16>> {
    BTreeMap::new()
}

pub fn all() -> Vec<Arc<Program>> {
    locked(&PROGRAMS).clone()
}

pub fn of(conv_id: &str) -> Vec<Arc<Program>> {
    locked(&PROGRAMS).iter().filter(|prog| prog.conv_id == conv_id).cloned().collect()
}

fn forget(pid: u32) {
    locked(&PROGRAMS).retain(|prog| prog.pid != pid);
}

/// Drop programs that ended on their own, each noted in its sandbox's record.
pub async fn reap() {
    let ended: Vec<Arc<Program>> = all().into_iter().filter(|prog| !prog.alive()).collect();
    for prog in ended {
        forget(prog.pid);
        let (code, conv, name, pid) = (prog.exit_code(), prog.conv_id.clone(), prog.name.clone(), prog.pid);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(dir) = paths::sandbox_dir(&conv, false) {
                paths::record(&dir, "exited", json!({"pid": pid, "name": name, "exit_code": code}));
            }
        })
        .await;
    }
}

/// Copy a program's output into `log`; past `LOG_CAP_BYTES` a fresh file starts and the
/// previous one is kept as `.old`, so a chatty program never fills the disk.
fn pump(mut stream: impl Read, log: Arc<Mutex<(PathBuf, u64)>>) {
    let mut chunk = vec![0u8; 65536];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let mut held = locked(&log);
        let path = held.0.clone();
        if held.1 + n as u64 > LOG_CAP_BYTES {
            let mut old = path.clone().into_os_string();
            old.push(".old");
            let _ = std::fs::rename(&path, old);
            held.1 = 0;
        }
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path);
        if file.and_then(|mut file| file.write_all(&chunk[..n])).is_ok() {
            held.1 += n as u64;
        }
    }
}

/// The end of a program's output (the previous file too when the current one is short).
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn read_tail(log: &Path, max_chars: usize) -> String {
    let mut old = log.as_os_str().to_owned();
    old.push(".old");
    let mut bytes = Vec::new();
    for path in [PathBuf::from(old), log.to_path_buf()] {
        if let Ok(data) = std::fs::read(&path) {
            let from = data.len().saturating_sub(max_chars * 2);
            bytes.extend_from_slice(&data[from..]);
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    crate::terminals::output::tail_chars(&text, max_chars).to_string()
}

/// Start `argv` in `cwd` with `env` (the whole environment), its output going to `log`.
pub fn start(conv_id: &str, name: &str, argv: Vec<String>, cwd: &Path, env: &BTreeMap<String, String>, log: PathBuf, ports: Map<String, Value>) -> Result<Arc<Program>, String> {
    let (program, args) = argv.split_first().ok_or("nothing to start")?;
    if let Some(folder) = log.parent() {
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    let mut command = std::process::Command::new(program);
    command.args(args).current_dir(cwd).env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let shared = Arc::new(Mutex::new((log.clone(), 0u64)));
    if let Some(out) = child.stdout.take() {
        let shared = Arc::clone(&shared);
        std::thread::Builder::new().name(format!("sandbox-log-{}", child.id())).spawn(move || pump(out, shared)).map_err(|error| error.to_string())?;
    }
    if let Some(err) = child.stderr.take() {
        std::thread::Builder::new().name(format!("sandbox-err-{}", child.id())).spawn(move || pump(err, shared)).map_err(|error| error.to_string())?;
    }
    let prog = Arc::new(Program {
        conv_id: conv_id.to_string(),
        name: name.to_string(),
        argv,
        cwd: cwd.to_string_lossy().into_owned(),
        started: paths::now(),
        ports,
        log,
        pid: child.id(),
        child: Mutex::new(child),
    });
    locked(&PROGRAMS).push(Arc::clone(&prog));
    Ok(prog)
}

/// Stop the chat's programs (one, when `pid` is given).
pub async fn stop(conv_id: &str, pid: u32) -> Value {
    let targets: Vec<Arc<Program>> = of(conv_id).into_iter().filter(|prog| pid == 0 || prog.pid == pid).collect();
    if pid != 0 && targets.is_empty() {
        reap().await;
        return json!({"ok": false, "error": format!("No running sandbox program {pid} in this chat.")});
    }
    let mut stopped = Vec::new();
    for prog in targets {
        let code = prog.stop(Duration::from_secs(5)).await;
        forget(prog.pid);
        stopped.push(json!({"pid": prog.pid, "name": prog.name, "exit_code": code}));
        let (conv, name, p) = (conv_id.to_string(), prog.name.clone(), prog.pid);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(dir) = paths::sandbox_dir(&conv, false) {
                paths::record(&dir, "stop", json!({"pid": p, "name": name}));
            }
        })
        .await;
    }
    json!({"ok": true, "stopped": stopped})
}

/// Every sandbox program of every chat (Ducky quitting); how many there were.
pub async fn stop_everything() -> usize {
    let items = all();
    for prog in &items {
        prog.stop(Duration::from_secs(3)).await;
        forget(prog.pid);
    }
    items.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_past_its_cap_starts_over_and_keeps_one_old_file() {
        let dir = std::env::temp_dir().join(format!("ducky-sandbox-log-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("t.log");
        let data = vec![b'x'; (LOG_CAP_BYTES as usize) * 3];
        pump(&data[..], Arc::new(Mutex::new((log.clone(), 0))));
        assert!(std::fs::metadata(&log).unwrap().len() <= LOG_CAP_BYTES);
        assert!(dir.join("t.log.old").is_file());
        assert_eq!(read_tail(&log, 100).len(), 100);
        let _ = std::fs::remove_dir_all(dir);
    }
}
