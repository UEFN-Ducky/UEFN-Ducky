//! Start and supervise one coding-agent CLI per chat (`coding_agents/proc_exec.py`).
//!
//! Every CLI dies with the backend: on Windows it sits in one job object that kills its
//! members when the backend's last handle to it closes (a crash too), on Linux the kernel
//! sends it SIGKILL when the backend goes, and everywhere it runs in a process group of
//! its own. Stop never waits on the child: it asks the adapter to stop, gives the turn
//! `grace_s`, then kills the whole tree; a second Stop ([`terminate`]) kills at once.
//!
//! ponytail: the per-CLI event readers and their argv stay with the coding-agent Store
//! plugins (`register_coding_agent`); they hand this module an argv and read `on_line`.
//! A tree that had a git in it gets its repo's lock files cleaned after the kill
//! ([`super::git_locks`]).
//! ponytail: on macOS a backend crash leaves the CLI running (no parent-death signal
//! there); the startup orphan sweep is the place to end it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

pub const STOP_GRACE_S: f64 = 15.0;
/// The process role a CLI must not inherit, or its own tool server starts as an agent host.
pub const ROLE_ENV: &str = "UEFN_DUCKY_PROCESS_ROLE";
const STDERR_TAIL: usize = 8000;
const STDOUT_TAIL: usize = 4000;
const TOO_LONG: &str = "Prompt/command too long for Windows to launch the coding agent. Ducky should pipe the prompt via stdin/file — restart UEFN-Ducky and update the Anthropic (Claude Code) Store plugin if this persists.";

/// What to run.
#[derive(Clone, Debug, Default)]
pub struct Spec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub conv_id: String,
    /// `<= 0`: no time limit.
    pub timeout_s: f64,
    /// Written on its own task after the readers start, so a big prompt never deadlocks.
    pub stdin: Option<String>,
    /// Leave stdin open for [`stdin`] writes while the CLI runs.
    pub keep_stdin_open: bool,
    /// Windows: its own console group, so a CTRL_BREAK reaches it and not the backend.
    pub new_group: bool,
    /// Pids Stop never kills, nor what they started (the shared MCP daemon).
    pub spare: Vec<i64>,
    pub grace_s: f64,
}

/// `ProcResult`, without the writer (that is [`stdin`]).
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Outcome {
    pub returncode: i64,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stderr_tail: String,
    pub stdout_lines: u64,
    /// Last stdout text, for error surfaces when no JSON arrived.
    pub raw_tail: String,
}

/// Lines for a running CLI's open stdin. A write never waits on the child.
#[derive(Clone, Debug)]
pub struct Stdin(mpsc::UnboundedSender<String>);

impl Stdin {
    /// False once the CLI's stdin is closed.
    /// ponytail: true means queued, not written (Python's answers after the write).
    pub fn write_line(&self, text: &str) -> bool {
        self.0.send(format!("{}\n", text.trim_end_matches(['\r', '\n']))).is_ok()
    }
}

struct Running {
    id: u64,
    pid: u32,
    spare: Vec<i64>,
    cwd: String,
    stdin: Option<Stdin>,
}

type Asker = Arc<dyn Fn() -> bool + Send + Sync>;

static RUNNING: Mutex<Option<HashMap<String, Running>>> = Mutex::new(None);
static ASKERS: Mutex<Option<HashMap<String, Asker>>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn running<T>(work: impl FnOnce(&mut HashMap<String, Running>) -> T) -> T {
    work(RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_or_insert_with(HashMap::new))
}

/// The adapter's polite stop for this chat's turn (`None` clears it). It answers false
/// when it could not ask; Stop then kills at once.
pub fn set_stop_requester(conv_id: &str, ask: Option<Asker>) {
    let mut askers = ASKERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let askers = askers.get_or_insert_with(HashMap::new);
    match ask {
        Some(ask) => askers.insert(conv_id.to_string(), ask),
        None => askers.remove(conv_id),
    };
}

fn asker(conv_id: &str) -> Option<Asker> {
    ASKERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref()?.get(conv_id).cloned()
}

/// The open stdin of the chat's running `keep_stdin_open` CLI.
pub fn stdin(conv_id: &str) -> Option<Stdin> {
    running(|all| all.get(conv_id)?.stdin.clone())
}

/// The pid of the chat's running CLI.
pub fn pid(conv_id: &str) -> Option<u32> {
    running(|all| all.get(conv_id).map(|run| run.pid))
}

/// A second Stop: kill the chat's CLI tree now. False when none runs.
pub async fn terminate(conv_id: &str) -> bool {
    let Some((pid, spare, cwd)) = running(|all| all.get(conv_id).map(|run| (run.pid, run.spare.clone(), run.cwd.clone()))) else { return false };
    kill_tree(pid, spare, cwd).await;
    true
}

/// The shared MCP daemon's pid from its state file in `data_dir` (0: none), spared by Stop.
pub async fn shared_daemon_pid(data_dir: std::path::PathBuf) -> i64 {
    let slot = std::env::var("UEFN_DUCKY_SHARED_MCP_SLOT").unwrap_or_default();
    let slot = slot.trim();
    let name = if !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit()) { format!("shared_mcp-h{slot}.json") } else { "shared_mcp.json".to_string() };
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let read = move || std::fs::read(data_dir.join(name)).ok();
    let raw = tokio::task::spawn_blocking(read).await.ok().flatten().unwrap_or_default();
    serde_json::from_slice::<serde_json::Value>(&raw).ok().and_then(|state| state["pid"].as_i64()).unwrap_or(0)
}

/// Run `spec`, handing each non-empty stdout line to `on_line`, until the CLI exits, its
/// time is up, or `cancel` turns true.
pub async fn run(spec: Spec, mut on_line: impl FnMut(&str) + Send, mut cancel: watch::Receiver<bool>) -> Result<Outcome, String> {
    let (program, args) = spec.argv.split_first().ok_or("argv is empty")?;
    let mut cmd = Command::new(program);
    cmd.args(args).env_remove(ROLE_ENV).kill_on_drop(true);
    for (key, value) in spec.env.iter().filter(|(key, _)| !key.is_empty()) {
        cmd.env(key, value);
    }
    let cwd = spec.cwd.trim().to_string();
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let is_dir = tokio::task::spawn_blocking({
        let cwd = cwd.clone();
        move || !cwd.is_empty() && std::path::Path::new(&cwd).is_dir()
    });
    if is_dir.await.unwrap_or(false) {
        cmd.current_dir(&cwd);
    }
    let use_stdin = spec.stdin.is_some() || spec.keep_stdin_open;
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    cmd.stdin(if use_stdin { std::process::Stdio::piped() } else { std::process::Stdio::null() });
    own_group(&mut cmd, spec.new_group);
    let mut child = cmd.spawn().map_err(|err| if err.raw_os_error() == Some(206) || err.to_string().to_lowercase().contains("too long") { TOO_LONG.to_string() } else { err.to_string() })?;
    let pid = child.id().unwrap_or_default();
    die_with_backend(&child);

    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut writer = None;
    if let Some(pipe) = child.stdin.take() {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(prompt) = spec.stdin.clone() {
            let _ = tx.send(prompt);
        }
        tokio::spawn(feed(pipe, rx));
        writer = spec.keep_stdin_open.then_some(Stdin(tx));
    }
    let previous = running(|all| all.insert(spec.conv_id.clone(), Running { id, pid, spare: spec.spare.clone(), cwd: cwd.clone(), stdin: writer }));
    if let Some(previous) = previous {
        tokio::spawn(kill_tree(previous.pid, previous.spare, previous.cwd));
    }

    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let stderr = child.stderr.take().map(|pipe| tokio::spawn(drain_stderr(pipe, stderr_tail.clone())));
    let (lines_tx, mut lines) = mpsc::channel::<String>(256);
    let stdout = child.stdout.take().map(|pipe| tokio::spawn(read_lines(pipe, lines_tx)));

    let mut outcome = Outcome { returncode: -1, ..Outcome::default() };
    let mut on_text = |line: String, outcome: &mut Outcome| {
        outcome.stdout_lines += 1;
        outcome.raw_tail = format!("{}\n{}", outcome.raw_tail, last_chars(&line, STDOUT_TAIL));
        outcome.raw_tail = last_chars(&outcome.raw_tail, STDOUT_TAIL).trim_start_matches('\n').to_string();
        on_line(&line);
    };
    let deadline = (spec.timeout_s > 0.0).then(|| tokio::time::Instant::now() + Duration::from_secs_f64(spec.timeout_s));
    let mut kill_at: Option<tokio::time::Instant> = None;
    let (mut stopping, mut reading) = (false, true);
    let status = loop {
        tokio::select! {
            line = lines.recv(), if reading => match line {
                Some(line) => on_text(line, &mut outcome),
                None => reading = false,
            },
            status = child.wait() => break status.ok(),
            // A bool, not the watch::Ref: holding the Ref across the await below is not Send.
            true = async { cancel.wait_for(|stop| *stop).await.is_ok() }, if !stopping => {
                stopping = true;
                outcome.cancelled = true;
                // The polite ask may block (it writes to the CLI); it gets its own thread.
                let asked = match asker(&spec.conv_id) {
                    Some(ask) => tokio::task::spawn_blocking(move || ask()).await.unwrap_or(false),
                    None => false,
                };
                let grace = if asked { spec.grace_s.max(0.0) } else { 0.0 };
                kill_at = Some(tokio::time::Instant::now() + Duration::from_secs_f64(grace));
            },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(far)), if deadline.is_some() && !stopping => {
                stopping = true;
                outcome.timed_out = true;
                kill_at = Some(tokio::time::Instant::now());
            },
            _ = tokio::time::sleep_until(kill_at.unwrap_or_else(far)), if kill_at.is_some() => {
                kill_at = None;
                kill_tree(pid, spec.spare.clone(), cwd.clone()).await;
                let _ = child.start_kill();
            },
        }
    };
    running(|all| {
        if all.get(&spec.conv_id).is_some_and(|run| run.id == id) {
            all.remove(&spec.conv_id);
        }
    });
    // What the CLI wrote before it went; a grandchild holding the pipe gets 5 s. After a
    // Stop the tree is dead: whatever still holds a pipe (a process started elsewhere that
    // inherited the handle) is no part of the CLI, so Stop waits only for what is buffered.
    let drain = if outcome.cancelled { Duration::from_millis(300) } else { Duration::from_secs(5) };
    let until = Instant::now() + drain;
    while reading {
        match tokio::time::timeout(until.saturating_duration_since(Instant::now()), lines.recv()).await {
            Ok(Some(line)) => on_text(line, &mut outcome),
            _ => reading = false,
        }
    }
    if let Some(task) = stdout {
        task.abort();
    }
    if let Some(mut task) = stderr {
        let drain = if outcome.cancelled { Duration::from_millis(300) } else { Duration::from_secs(2) };
        if tokio::time::timeout(drain, &mut task).await.is_err() {
            task.abort();
        }
    }
    outcome.stderr_tail = stderr_tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    // A second Stop killed it while the first one waited: the turn was still stopped.
    if *cancel.borrow() && !outcome.timed_out {
        outcome.cancelled = true;
    }
    outcome.returncode = status.map_or(-1, exit_code);
    Ok(outcome)
}

fn far() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_secs(86_400 * 365)
}

fn last_chars(text: &str, count: usize) -> &str {
    let skip = text.chars().count().saturating_sub(count);
    text.char_indices().nth(skip).map_or("", |(at, _)| &text[at..])
}

async fn feed(mut pipe: tokio::process::ChildStdin, mut rx: mpsc::UnboundedReceiver<String>) {
    while let Some(text) = rx.recv().await {
        if pipe.write_all(text.as_bytes()).await.is_err() || pipe.flush().await.is_err() {
            return;
        }
    }
}

async fn read_lines(pipe: tokio::process::ChildStdout, tx: mpsc::Sender<String>) {
    let mut reader = BufReader::new(pipe);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\r', '\n']);
        if !line.is_empty() && tx.send(line.to_string()).await.is_err() {
            return;
        }
    }
}

async fn drain_stderr(pipe: tokio::process::ChildStderr, tail: Arc<Mutex<String>>) {
    let mut reader = BufReader::new(pipe);
    let mut chunk = vec![0u8; 8192];
    let mut pending = Vec::new();
    loop {
        let got = reader.read(&mut chunk).await.unwrap_or(0);
        if got == 0 {
            break;
        }
        pending.extend_from_slice(&chunk[..got]);
        // Whole UTF-8 only; a split character waits for its rest, and a last `\r` for a `\n`.
        let mut cut = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(err) if err.error_len().is_none() => err.valid_up_to(),
            Err(_) => pending.len(),
        };
        if cut > 0 && pending[cut - 1] == b'\r' {
            cut -= 1;
        }
        // Python reads it in text mode: every `\r\n` and lone `\r` is a `\n`.
        // ponytail: a `\r` the stream ends on is dropped.
        let text = String::from_utf8_lossy(&pending[..cut]).replace("\r\n", "\n").replace('\r', "\n");
        pending.drain(..cut);
        let mut tail = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let joined = format!("{tail}{text}");
        *tail = last_chars(&joined, STDERR_TAIL).to_string();
    }
}

/// `pid` and everything it started, children first, except `spare` and what they started.
/// A git among them leaves its locks in the repo at `cwd`: they go once no git runs.
pub async fn kill_tree(pid: u32, spare: Vec<i64>, cwd: String) {
    let work = move || {
        let procs = crate::proc::table();
        let spared: std::collections::HashSet<i64> = spare.iter().filter(|pid| **pid > 0).flat_map(|pid| crate::proc::tree(&procs, *pid)).collect();
        let order: Vec<i64> = crate::proc::tree(&procs, i64::from(pid)).into_iter().filter(|pid| !spared.contains(pid)).collect();
        let had_git = order.iter().any(|pid| procs.get(pid).is_some_and(|proc| super::git_locks::is_git(&proc.name)));
        #[cfg(unix)]
        if spared.is_empty() {
            unix::kill_group(pid);
        }
        for target in order.into_iter().rev() {
            // ponytail: one process table read per kill; a CLI tree is a handful of processes.
            #[cfg(windows)]
            if let Some(proc) = procs.get(&target) {
                crate::proc::terminate(target, &proc.name);
            }
            #[cfg(unix)]
            unix::kill_one(target);
        }
        // The cancel path never waits on dying processes: the cleanup runs on after it.
        if had_git && !cwd.is_empty() {
            if let Some(repo) = super::git_locks::repo_top(std::path::Path::new(&cwd)) {
                std::thread::spawn(move || super::git_locks::clean(&[repo], Duration::from_secs(3)));
            }
        }
    };
    let _ = tokio::task::spawn_blocking(work).await;
}

#[cfg(windows)]
fn exit_code(status: std::process::ExitStatus) -> i64 {
    status.code().map_or(-1, i64::from)
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt;
    status.code().map(i64::from).or_else(|| status.signal().map(|sig| -i64::from(sig))).unwrap_or(-1)
}

#[cfg(windows)]
fn own_group(cmd: &mut Command, new_group: bool) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(CREATE_NO_WINDOW | if new_group { CREATE_NEW_PROCESS_GROUP } else { 0 });
}

#[cfg(unix)]
fn own_group(cmd: &mut Command, _new_group: bool) {
    cmd.process_group(0);
    unix::die_with_parent(cmd);
}

/// The child ends with the backend, however the backend ends (Windows: the backend's job).
#[cfg(windows)]
pub fn die_with_backend(child: &tokio::process::Child) {
    if let Some(handle) = child.raw_handle() {
        windows::join(handle);
    }
}

#[cfg(unix)]
pub fn die_with_backend(_child: &tokio::process::Child) {}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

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

    /// The backend's one job. Its handle is never closed: Windows closes it when the
    /// backend ends, however it ends, and every CLI in it goes too.
    fn job() -> usize {
        static JOB: OnceLock<usize> = OnceLock::new();
        *JOB.get_or_init(|| {
            // SAFETY: no name, default security; the handle lives as long as the backend.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return 0;
            }
            let mut limits = Limits::default();
            limits.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `limits` is the class's layout and says its own size.
            let set = unsafe { SetInformationJobObject(job, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, (&limits as *const Limits).cast(), std::mem::size_of::<Limits>() as u32) };
            if set == 0 {
                return 0;
            }
            job as usize
        })
    }

    /// Put a just-started CLI in the job; what it starts after this joins it too.
    /// ponytail: a grandchild started before this line is outside the job; Stop's tree
    /// kill still ends it. A suspended start closes that gap if it ever matters.
    pub fn join(process: std::os::windows::io::RawHandle) {
        let job = job();
        if job != 0 {
            // SAFETY: both handles are open: the job forever, the process while `Child` lives.
            unsafe { AssignProcessToJobObject(job as *mut c_void, process.cast()) };
        }
    }
}

#[cfg(unix)]
mod unix {
    const SIGKILL: i32 = 9;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        #[cfg(target_os = "linux")]
        fn prctl(option: i32, ...) -> i32;
    }

    pub fn kill_group(pgid: u32) {
        // SAFETY: a plain signal to the CLI's own process group.
        unsafe { kill(-(pgid as i32), SIGKILL) };
    }

    pub fn kill_one(pid: i64) {
        // SAFETY: a plain signal.
        unsafe { kill(pid as i32, SIGKILL) };
    }

    /// SIGKILL for the CLI when the backend goes.
    /// ponytail: the signal comes when the *thread* that forked exits; tokio's worker
    /// threads live as long as the backend, so spawn from async code, never spawn_blocking.
    #[cfg(target_os = "linux")]
    pub fn die_with_parent(cmd: &mut tokio::process::Command) {
        const PR_SET_PDEATHSIG: i32 = 1;
        // SAFETY: prctl is async-signal-safe and takes one signal number here; nothing
        // else runs between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                prctl(PR_SET_PDEATHSIG, SIGKILL as std::ffi::c_ulong);
                Ok(())
            });
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn die_with_parent(_cmd: &mut tokio::process::Command) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake CLI: replays `lines` on stdout, says `err` on stderr, echoes its stdin, then
    /// sleeps `sleep_s` (with a grandchild that sleeps too) and exits with `code`.
    fn fake(lines: &[&str], err: &str, sleep_s: u32, code: i32) -> Vec<String> {
        #[cfg(windows)]
        {
            let mut parts: Vec<String> = lines.iter().map(|line| format!("echo {line}")).collect();
            if !err.is_empty() {
                parts.push(format!("echo {err} 1>&2"));
            }
            if sleep_s > 0 {
                parts.push(format!("start /b ping -n {} 127.0.0.1 >nul", sleep_s + 1));
                parts.push(format!("ping -n {} 127.0.0.1 >nul", sleep_s + 1));
            }
            parts.push(format!("exit /b {code}"));
            vec!["cmd".into(), "/d".into(), "/c".into(), parts.join(" & ")]
        }
        #[cfg(unix)]
        {
            let mut script: String = lines.iter().map(|line| format!("echo '{line}'\n")).collect();
            if !err.is_empty() {
                script.push_str(&format!("echo {err} 1>&2\n"));
            }
            if sleep_s > 0 {
                script.push_str(&format!("sleep {sleep_s} &\nsleep {sleep_s}\n"));
            }
            script.push_str(&format!("exit {code}\n"));
            vec!["sh".into(), "-c".into(), script]
        }
    }

    fn spec(argv: Vec<String>, conv: &str) -> Spec {
        Spec { argv, conv_id: conv.into(), grace_s: STOP_GRACE_S, ..Spec::default() }
    }

    #[tokio::test]
    async fn a_recorded_stream_comes_back_line_by_line() {
        let (_stop, cancel) = watch::channel(false);
        let mut seen = Vec::new();
        let argv = fake(&[r#"{"type":"text","text":"hi"}"#, r#"{"type":"done"}"#], "warn", 0, 3);
        let outcome = run(spec(argv, "t-stream"), |line| seen.push(line.to_string()), cancel).await.unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[1].contains("done"));
        assert_eq!((outcome.returncode, outcome.stdout_lines, outcome.cancelled, outcome.timed_out), (3, 2, false, false));
        assert!(outcome.stderr_tail.contains("warn"));
        assert!(outcome.raw_tail.ends_with(seen[1].as_str()));
        assert!(pid("t-stream").is_none(), "the run leaves the registry");
    }

    /// `check` on a fresh process table every 50 ms until it answers, for up to 5 s: a loaded
    /// machine starts and ends processes later than any one fixed wait allows.
    async fn within_5s<T: Send + 'static>(check: impl Fn(&crate::proc::Table) -> Option<T> + Send + Sync + 'static) -> Option<T> {
        let check = Arc::new(check);
        for _ in 0..100 {
            let check = Arc::clone(&check);
            if let Some(found) = tokio::task::spawn_blocking(move || check(&crate::proc::table())).await.unwrap() {
                return Some(found);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    #[tokio::test]
    async fn stop_ends_the_cli_and_what_it_started_within_two_seconds() {
        let (stop, cancel) = watch::channel(false);
        let argv = fake(&["started"], "", 30, 0);
        let task = tokio::spawn(run(spec(argv, "t-stop"), |_| {}, cancel));
        // Each process with its start time: a pid Windows hands to a new process later is not ours.
        let tree = within_5s(|procs| {
            let tree = crate::proc::tree(procs, i64::from(pid("t-stop")?));
            (tree.len() >= 2).then(|| tree.into_iter().map(|pid| (pid, procs[&pid].started)).collect::<Vec<_>>())
        });
        let tree = tree.await.expect("the CLI started a grandchild");
        let asked = Instant::now();
        stop.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), task).await.expect("stopped in 2 s").unwrap().unwrap();
        assert!(asked.elapsed() < Duration::from_secs(2));
        assert!(outcome.cancelled && !outcome.timed_out);
        // Killed is not yet out of the table: a busy machine takes a moment to end them.
        let ours = tree.clone();
        let gone = within_5s(move |procs| ours.iter().all(|(pid, started)| procs.get(pid).is_none_or(|proc| proc.started.to_bits() != started.to_bits())).then_some(()));
        assert!(gone.await.is_some(), "no process outlives Stop: {tree:?}");
    }

    #[tokio::test]
    async fn the_time_limit_kills_it() {
        let (_stop, cancel) = watch::channel(false);
        let mut run_spec = spec(fake(&[], "", 30, 0), "t-limit");
        run_spec.timeout_s = 0.5;
        let outcome = tokio::time::timeout(Duration::from_secs(5), run(run_spec, |_| {}, cancel)).await.unwrap().unwrap();
        assert!(outcome.timed_out && !outcome.cancelled);
    }

    #[tokio::test]
    async fn a_polite_stop_gets_its_grace_and_a_refused_one_none() {
        let (stop, cancel) = watch::channel(false);
        set_stop_requester("t-ask", Some(Arc::new(|| false)));
        let mut run_spec = spec(fake(&[], "", 30, 0), "t-ask");
        run_spec.grace_s = 60.0;
        let task = tokio::spawn(run(run_spec, |_| {}, cancel));
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task).await.expect("a refused ask kills at once").unwrap().unwrap();
        set_stop_requester("t-ask", None);
    }

    #[tokio::test]
    async fn the_prompt_goes_in_on_stdin() {
        let (_stop, cancel) = watch::channel(false);
        #[cfg(windows)]
        let argv = vec!["findstr".into(), ".*".into()];
        #[cfg(unix)]
        let argv = vec!["cat".into()];
        let mut run_spec = spec(argv, "t-stdin");
        run_spec.stdin = Some("first\nsecond\n".into());
        let mut seen = Vec::new();
        run(run_spec, |line| seen.push(line.to_string()), cancel).await.unwrap();
        assert_eq!(seen, ["first", "second"]);
    }

    #[test]
    fn tails_keep_the_last_characters() {
        assert_eq!(last_chars("héllo", 3), "llo");
        assert_eq!(last_chars("hé", 5), "hé");
        assert_eq!(last_chars("", 2), "");
    }
}
