//! Apps and servers a sandbox launched (`backend/sandbox/jobs.py` and the program half of
//! `service.py`): started with the sandbox's environment, their output in a capped log, and
//! stopped whole (everything they started too).
//!
//! The child is a std process so its output can be copied to the log on two plain threads;
//! nothing ever waits on it blocking: liveness is `try_wait`, a stop polls it on tokio's clock.
//!
//! Windows: each program runs in its own Job Object, started suspended and resumed once it is
//! in the job, so everything it starts is in it too: the job caps their memory together and
//! ends them all with the program's stop (or with Ducky). Elsewhere it leads its own process
//! group with an address-space limit (Linux: it also dies with Ducky).
//!
//! Walls (S3.4): in a sandbox with walls the program starts as the walls helper wrapping its
//! argv. The Job Object and limits stay on the helper; the helper writes the walled child's
//! pid to `logs/<log name>.pid`, and the program's tree, stop, memory, ports and windows
//! cover both.
//!
//! VM (S6.6): in a sandbox whose walls are Ducky's Linux VM the program is the local `podman`
//! client running the app in the sandbox's box in its own session (`vm/apps.rs`); stop also
//! ends that session's group inside the box, and the box's listening ports are its own.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::paths;
use super::walls::{Leases, Wrap};

// The one shared module: start-up connects its `connect_vm` slot (MCP sessions read it too).
use super::vm::apps as vm_apps;
pub use vm_apps::{connect_vm, VmBox, VmFor};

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
    /// The memory cap asked at start; [`Program::memory_cap_mb`] is the one now.
    pub memory_mb: i64,
    child: Mutex<Child>,
    /// The caps now: memory MB and cores (0 = none), changed live by [`Program::set_caps`].
    caps: Mutex<(i64, f64)>,
    /// The OS holds its caps: every process of it is in its Job Object (Windows only).
    os_holds: AtomicBool,
    /// Where the walls helper writes the walled child's pid (`None`: not walled).
    pidfile: Option<PathBuf>,
    walled: OnceLock<u32>,
    /// The sandbox's drive letters its walled start holds (Windows, S1.18m): kept while it runs,
    /// given back when it is seen ended or is forgotten.
    held: Mutex<Leases>,
    /// A VM app: its box and the pid file (in the box's `/tmp`) holding its group id.
    vm: Option<(VmBox, String)>,
    #[cfg(windows)]
    job: Option<job::Job>,
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Running programs in launch order.
static PROGRAMS: LazyLock<Mutex<Vec<Arc<Program>>>> = LazyLock::new(Mutex::default);

/// Chats with a program still running (the team keeper's WAITING hold).
pub fn live_chats() -> std::collections::BTreeSet<String> {
    locked(&PROGRAMS).iter().filter(|p| p.alive()).map(|p| p.conv_id.clone()).collect()
}

impl Program {
    pub fn alive(&self) -> bool {
        let alive = matches!(locked(&self.child).try_wait(), Ok(None));
        if !alive {
            self.release();
        }
        alive
    }

    /// Give its drive letters back: it ended or was stopped.
    fn release(&self) {
        *locked(&self.held) = Leases::default();
    }

    /// The drive letters it holds now (none off Windows letters, or once it ended).
    pub fn letters(&self) -> Option<super::walls::windows::Letters> {
        locked(&self.held).letters()
    }

    pub fn exit_code(&self) -> Option<i64> {
        locked(&self.child).try_wait().ok().flatten().and_then(|status| status.code()).map(i64::from)
    }

    /// The walled child's pid, once the walls helper has written its pid file. Only Ducky
    /// writes it: `logs/` is read-only to the walled program on every OS (`walls::*` rules).
    #[allow(clippy::disallowed_methods)] // a few bytes, read once
    pub fn walled_pid(&self) -> Option<u32> {
        if let Some(pid) = self.walled.get() {
            return Some(*pid);
        }
        let pid = pid_in(&std::fs::read_to_string(self.pidfile.as_ref()?).ok()?)?;
        let mut first = false;
        let pid = *self.walled.get_or_init(|| {
            first = true;
            pid
        });
        // A walled child outside the helper's job joins it; refused, the watchdog holds its caps.
        #[cfg(windows)]
        if first && !self.job.as_ref().is_some_and(|job| job.adopt_pid(pid)) {
            self.os_holds.store(false, Ordering::SeqCst);
        }
        let _ = first;
        Some(pid)
    }

    /// The memory cap now in MB (0: none).
    pub fn memory_cap_mb(&self) -> i64 {
        locked(&self.caps).0
    }

    /// The CPU cap now in cores, if any.
    pub fn cpus(&self) -> Option<f64> {
        Some(locked(&self.caps).1).filter(|cores| *cores > 0.0)
    }

    /// The OS holds its caps (its Job Object); false: Ducky's watchdog does.
    pub fn held_by_os(&self) -> bool {
        self.os_holds.load(Ordering::SeqCst)
    }

    /// New caps at once (memory MB, cores; 0 = none): the Job on Windows, the watchdog's
    /// numbers everywhere. True when the OS holds them.
    pub fn set_caps(&self, memory_mb: i64, cpus: f64) -> bool {
        *locked(&self.caps) = (memory_mb.max(0), cpus.max(0.0));
        #[cfg(windows)]
        if let Some(job) = &self.job {
            if !(job.set_memory(memory_mb) & job.set_cpu(cpus)) {
                self.os_holds.store(false, Ordering::SeqCst);
            }
        }
        wake_watchdog();
        self.held_by_os()
    }

    /// The program and everything it started, the walled child's tree too (none once it ended).
    pub fn tree(&self, procs: &crate::proc::Table) -> Vec<i64> {
        if !self.alive() {
            return Vec::new();
        }
        joined_tree(procs, self.pid, self.walled_pid())
    }

    /// End it and everything it started (the walled child's tree first); its exit code.
    pub async fn stop(&self, timeout: Duration) -> Option<i64> {
        // ponytail: the walled pid is only trusted while the helper still runs (no reused pid).
        let walled = if self.alive() { self.walled_pid().map(i64::from) } else { None };
        if let Some((vm, pidfile)) = self.vm.clone() {
            // Killing the local podman client alone leaves the app running in the box.
            let _ = tokio::task::spawn_blocking(move || vm_apps::run(&vm, &vm_apps::stop_args(&vm, &pidfile), Duration::from_secs(10))).await;
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let pid = i64::from(self.pid);
        let _ = tokio::task::spawn_blocking(move || {
            for pid in walled.into_iter().chain([pid]) {
                let name = crate::proc::table().get(&pid).map(|proc| proc.name.clone()).unwrap_or_default();
                crate::proc::terminate_tree(pid, &name);
            }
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

/// The chat's app `name` gets new caps at once (`sandbox_limits`, S8.26); `None`: no such
/// running app; else whether the OS holds them.
pub fn set_caps_of(conv_id: &str, name: &str, memory_mb: i64, cpus: f64) -> Option<bool> {
    of(conv_id).into_iter().find(|prog| prog.name == name && prog.alive()).map(|prog| prog.set_caps(memory_mb, cpus))
}

/// The apps budget (S8.32) for apps, background runs, sandbox terminals and MCP servers
/// outside the VM: the setting (S8.23), or at 0 a quarter of the PC's memory (2,048 to
/// 8,192 MB) and half its threads.
pub fn apps_budget(setting: super::settings::Budget) -> super::vm::Budget {
    let (total, _) = crate::proc::memory();
    let threads = std::thread::available_parallelism().map_or(2, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
    apps_budget_for(setting, total / (1024 * 1024), threads)
}

fn apps_budget_for(setting: super::settings::Budget, total_mb: u64, threads: u32) -> super::vm::Budget {
    let memory_mb = if setting.memory_gb > 0.0 { (setting.memory_gb * 1024.0).round() as u64 } else { (total_mb / 4).clamp(2048, 8192) };
    let cpus = if setting.cores > 0 { setting.cores } else { (threads / 2).max(1) };
    super::vm::Budget { memory_mb, cpus }
}

/// The watchdog's `wake` (S8.31): every start and cap change calls it.
static WATCHDOG: OnceLock<fn()> = OnceLock::new();

/// The wiring connects `watchdog::wake` here once at startup.
pub fn connect_watchdog(wake: fn()) {
    let _ = WATCHDOG.set(wake);
}

fn wake_watchdog() {
    if let Some(wake) = WATCHDOG.get() {
        wake();
    }
}

/// The helper's tree plus the walled pid's tree (when it still runs), each pid once.
fn joined_tree(procs: &crate::proc::Table, helper: u32, walled: Option<u32>) -> Vec<i64> {
    let mut tree = crate::proc::tree(procs, i64::from(helper));
    if tree.is_empty() {
        tree.push(i64::from(helper));
    }
    for pid in walled.map(|pid| crate::proc::tree(procs, i64::from(pid))).unwrap_or_default() {
        if !tree.contains(&pid) {
            tree.push(pid);
        }
    }
    tree
}

/// `walls::for_path` as programs use it, given the program's folder, its argv, the env names
/// it keeps and the pid file the helper writes: `None` = no walls here (start as is);
/// `Some(Ok)` = start this wrapped launch; `Some(Err)` = refused, the error is the fix.
pub type Walls = fn(cwd: &Path, argv: &[String], env_keep: &[String], pidfile: &Path) -> Option<Result<Wrap, String>>;

static WALLS: OnceLock<Walls> = OnceLock::new();

/// The walls owner connects `walls::for_path` here once at startup.
pub fn connect_walls(walls: Walls) {
    let _ = WALLS.set(walls);
}

/// For tests that start a real program in a sandbox folder: connects walls that are off
/// (never connected = refused).
#[cfg(test)]
pub(crate) fn connect_walls_off() {
    connect_walls(|_, _, _, _| None);
}

/// The walls were never connected: a program in a sandbox folder is refused, never started
/// unwalled; one outside every sandbox starts as it is.
fn walls_unconnected(cwd: &Path, _: &[String], _: &[String], _: &Path) -> Option<Result<Wrap, String>> {
    super::walls::wrapper::unconnected(cwd).map(Err)
}

/// A VM PC's walls answer `IN_THE_VM` when the box lookup gave nothing: the chat's box is
/// still starting or its start failed. Say that and what to do; any other fix as it is.
fn box_not_ready_or(fix: String) -> String {
    if fix == super::walls::wrapper::IN_THE_VM { vm_apps::BOX_NOT_READY.to_string() } else { fix }
}

/// The pid in a pid file: the walls helper's `{"pid": N}` (`walls::helper::write_pidfile`),
/// or a bare number.
fn pid_in(text: &str) -> Option<u32> {
    let text = text.trim();
    serde_json::from_str::<Value>(text).ok().and_then(|v| v["pid"].as_u64()).and_then(|pid| u32::try_from(pid).ok()).or_else(|| text.parse().ok())
}

/// The helper's pid file for a program logging to `log` (`logs/<log name>.pid`).
fn pid_file(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".pid");
    PathBuf::from(name)
}

/// The command for `argv` in `cwd` with exactly `env`, or for the walls helper wrapping it.
fn command_for(argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, wrapped: Option<&Wrap>) -> std::process::Command {
    let mut command = match wrapped {
        Some(wrap) => {
            let mut command = std::process::Command::new(&wrap.program);
            command.args(&wrap.args);
            command
        }
        None => {
            let mut command = std::process::Command::new(&argv[0]);
            command.args(&argv[1..]);
            command
        }
    };
    // On a Windows letter the walls give the folder spelled on it (`S:\work`): never the real path.
    command.current_dir(wrapped.and_then(Wrap::cwd).unwrap_or_else(|| cwd.to_path_buf())).env_clear().envs(env);
    // The walls' environment (spelled on the letter) wins over the program's own values.
    if let Some(wrap) = wrapped {
        command.envs(wrap.env.iter().map(|(key, value)| (key, value)));
    }
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

/// Listening TCP ports by process (of `pids`; Windows gives every process's at no extra cost).
/// Call from `spawn_blocking`.
pub fn listening(pids: &[i64]) -> BTreeMap<i64, Vec<u16>> {
    let mut out: BTreeMap<i64, Vec<u16>> = BTreeMap::new();
    for (pid, port) in ports::listening(pids) {
        let ports = out.entry(pid).or_default();
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    // A VM app's box ports are its podman client's: one look per box.
    let mut boxes: HashMap<String, Vec<u16>> = HashMap::new();
    for prog in all().into_iter().filter(|prog| pids.contains(&i64::from(prog.pid))) {
        let Some((vm, _)) = &prog.vm else { continue };
        let held = boxes.entry(vm.container.clone()).or_insert_with(|| box_listening(&vm_apps::run(vm, &vm_apps::ports_args(vm), Duration::from_secs(10)).unwrap_or_default()));
        let ports = out.entry(i64::from(prog.pid)).or_default();
        for port in held.iter() {
            if !ports.contains(port) {
                ports.push(*port);
            }
        }
    }
    for ports in out.values_mut() {
        ports.sort_unstable();
    }
    out
}

/// The LISTEN ports of a box's `cat /proc/net/tcp /proc/net/tcp6`, each once.
fn box_listening(text: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = ports::parse_proc_net(text).into_iter().map(|(_, port)| port).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Where a VM sandbox's box finds `program` for an app started in `cwd` (`launch` asks this
/// instead of the PC's PATH): `None` = not a VM sandbox. Blocking.
pub fn look_up_in_box(cwd: &Path, program: &str) -> Option<Result<String, String>> {
    vm_apps::vm_for()(cwd).map(|vm| vm_apps::which(&vm, program))
}

/// A launched program's memory cap: what was asked, never more than one job may hold.
pub fn memory_cap(asked_mb: i64) -> i64 {
    let (total, _) = crate::proc::memory();
    let total_mb = i64::try_from(total / (1024 * 1024)).unwrap_or(i64::MAX);
    if total_mb <= 0 {
        return asked_mb.max(1);
    }
    asked_mb.min(crate::terminals::resource_guard::memory_cap_mb(total_mb)).max(1)
}

pub fn all() -> Vec<Arc<Program>> {
    locked(&PROGRAMS).clone()
}

pub fn of(conv_id: &str) -> Vec<Arc<Program>> {
    locked(&PROGRAMS).iter().filter(|prog| prog.conv_id == conv_id).cloned().collect()
}

/// The Linux boxes (`ducky-<chat>`) a program runs in now.
pub fn boxes_at_work() -> Vec<String> {
    all().iter().filter(|prog| prog.alive()).filter_map(|prog| prog.vm.as_ref().map(|(vm, _)| vm.container.clone())).collect()
}

fn forget(pid: u32) {
    locked(&PROGRAMS).retain(|prog| {
        let keep = prog.pid != pid;
        if !keep {
            prog.release();
        }
        keep
    });
}

/// Sockets one program's process tree may hold before the guard stops it. A healthy test
/// Ducky holds about 150; 1.2.548's self-forwarding loop held about 3,700 and ran Windows
/// out of ports until the PC crashed (Dec 13 2026).
pub const SOCKET_CAP: usize = 1500;

/// Open TCP sockets per owning process, from one look at the system's table.
pub fn sockets_by_pid() -> HashMap<i64, usize> {
    let mut counts = HashMap::new();
    for pid in ports::owners() {
        *counts.entry(pid).or_insert(0) += 1;
    }
    counts
}

/// The sockets the processes of `tree` hold together.
pub fn tree_sockets(tree: &[i64], counts: &HashMap<i64, usize>) -> usize {
    tree.iter().map(|pid| counts.get(pid).copied().unwrap_or(0)).sum()
}

/// Drop programs that ended on their own, each noted in its sandbox's record.
pub async fn reap() {
    let ended: Vec<Arc<Program>> = all().into_iter().filter(|prog| !prog.alive()).collect();
    for prog in ended {
        forget(prog.pid);
        let (code, conv, name, pid, log, cap) = (prog.exit_code(), prog.conv_id.clone(), prog.name.clone(), prog.pid, prog.log.clone(), prog.memory_cap_mb());
        let _ = tokio::task::spawn_blocking(move || {
            let said = read_tail(&log, 400);
            crate::api::usage_events::walls_failed(code, &said);
            if let Ok(dir) = paths::sandbox_dir(&conv, false) {
                let mut fields = json!({"pid": pid, "name": name, "exit_code": code, "said": said});
                if cap > 0 && read_tail(&log, 2000).to_ascii_lowercase().contains("memory allocation") {
                    fields["reason"] = json!("hit its memory cap");
                }
                paths::record(&dir, "exited", fields);
            }
        })
        .await;
    }
}

/// Copy a program's output into `log`; past `LOG_CAP_BYTES` a fresh file starts and the
/// previous one is kept as `.old`, so a chatty program never fills the disk.
#[allow(clippy::disallowed_methods)] // runs on its own log thread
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
            // A reader holding the file can refuse the rename: start the file over instead. When
            // neither works this chunk is dropped, so the cap holds (the next one tries again).
            if std::fs::rename(&path, old).is_ok() || std::fs::File::create(&path).is_ok() {
                held.1 = 0;
            } else {
                continue;
            }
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

/// Start `argv` in `cwd` with `env` (the whole environment), its output going to `log`, its
/// memory capped at `memory_mb` (0: none). In a sandbox with walls it starts through the
/// walls helper; `argv` stays the command as given (the manifest and `relaunch` use it).
#[allow(clippy::too_many_arguments)]
pub fn start(conv_id: &str, name: &str, argv: Vec<String>, cwd: &Path, env: &BTreeMap<String, String>, log: PathBuf, ports: Map<String, Value>, memory_mb: i64) -> Result<Arc<Program>, String> {
    start_with(WALLS.get().copied().unwrap_or(walls_unconnected), vm_apps::vm_for(), conv_id, name, argv, cwd, env, log, ports, memory_mb)
}

#[allow(clippy::too_many_arguments)]
fn start_with(walls: Walls, vm: VmFor, conv_id: &str, name: &str, argv: Vec<String>, cwd: &Path, env: &BTreeMap<String, String>, log: PathBuf, ports: Map<String, Value>, memory_mb: i64) -> Result<Arc<Program>, String> {
    if argv.is_empty() {
        return Err("nothing to start".into());
    }
    if let Some(folder) = log.parent() {
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    // ponytail: every name of the run env is kept: `launch` built it whole (env_clear), so
    // each variable in it is one Ducky or the agent chose for this program.
    let env_keep: Vec<String> = env.keys().cloned().collect();
    let pidfile = pid_file(&log);
    let (mut wrapped, mut vm_app) = (None, None);
    let mut command = match vm(cwd) {
        Some(vm) => {
            // ponytail: memory_mb caps the podman client; the box's own cap (S6.4) holds the app.
            let mut box_argv = argv.clone();
            box_argv[0] = vm_apps::box_program(&vm, &argv[0])?;
            let tag = log.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let box_pid = vm_apps::pid_file(&tag);
            let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let args = vm_apps::start_args(&vm, &box_argv, cwd, &vm_apps::box_env(&vm, &env), &box_pid)?;
            let mut command = vm_apps::podman(&vm, &args);
            command.current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            vm_app = Some((vm, box_pid));
            command
        }
        None => {
            wrapped = match walls(cwd, &argv, &env_keep, &pidfile) {
                None => None,
                Some(Ok(wrap)) => Some(wrap),
                Some(Err(fix)) => return Err(box_not_ready_or(fix)),
            };
            command_for(&argv, cwd, env, wrapped.as_ref())
        }
    };
    #[cfg(windows)]
    let job = job::Job::new(memory_mb);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP, suspended until it is in its job.
        command.creation_flags(0x0800_0000 | 0x0000_0200 | if job.is_some() { 0x0000_0004 } else { 0 });
    }
    #[cfg(unix)]
    posix::limit(&mut command, memory_mb);
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    #[cfg(windows)]
    let job = job.and_then(|job| job.adopt(&child).then_some(job));
    #[cfg(windows)]
    let os_holds = job.is_some();
    // ponytail: macOS/Linux: only the watchdog holds a tree's caps there.
    #[cfg(not(windows))]
    let os_holds = false;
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
        memory_mb,
        child: Mutex::new(child),
        caps: Mutex::new((memory_mb.max(0), 0.0)),
        os_holds: AtomicBool::new(os_holds),
        pidfile: wrapped.is_some().then_some(pidfile),
        walled: OnceLock::new(),
        held: Mutex::new(wrapped.as_ref().map(|wrap| wrap.held.clone()).unwrap_or_default()),
        vm: vm_app,
        #[cfg(windows)]
        job,
    });
    locked(&PROGRAMS).push(Arc::clone(&prog));
    wake_watchdog();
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
        let (conv, held) = (conv_id.to_string(), Arc::clone(&prog));
        let _ = tokio::task::spawn_blocking(move || mark_ducky_stopped(&conv, &held.tree(&crate::proc::table()))).await;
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

/// A test Ducky this sandbox runs, stopped on purpose: `stopped.json` beside its boot record
/// names its pid, so its next start reports no "Ducky closed by itself" crash
/// (`boot_report.mark_stopped`, which only Python's `sandbox_stop` called; S9.23).
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn mark_ducky_stopped(conv: &str, tree: &[i64]) {
    let Ok(dir) = paths::sandbox_dir(conv, false) else { return };
    let crash = dir.join("appdata").join("Local").join("UEFN-Ducky").join("crash");
    if let Some(pid) = stopped_ducky(&crash, tree) {
        let _ = std::fs::write(crash.join("stopped.json"), json!({"pid": pid, "at": paths::now()}).to_string());
    }
}

/// The pid `crash/boot.json` names when it is one of `tree` (the program being stopped).
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn stopped_ducky(crash: &Path, tree: &[i64]) -> Option<i64> {
    let boot: Value = serde_json::from_slice(&std::fs::read(crash.join("boot.json")).ok()?).ok()?;
    let pid = boot["pid"].as_i64().or_else(|| boot["pid"].as_f64().map(|p| p as i64))?;
    tree.contains(&pid).then_some(pid)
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

#[cfg(windows)]
#[allow(non_snake_case)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    type Handle = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct Basic {
        per_process_user_time: i64,
        per_job_user_time: i64,
        limit_flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Extended {
        basic: Basic,
        io: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    /// `JOBOBJECT_CPU_RATE_CONTROL_INFORMATION` with a hard cap (`CpuRate` in 1/100 percent).
    #[repr(C)]
    #[derive(Default)]
    struct CpuRate {
        flags: u32,
        rate: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: u32, info: *mut c_void, length: u32) -> i32;
        fn QueryInformationJobObject(job: Handle, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        #[cfg(test)]
        fn IsProcessInJob(process: Handle, job: Handle, result: *mut i32) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: Handle) -> i32;
    }

    const KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const LIMIT_JOB_MEMORY: u32 = 0x0200;
    const EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const CPU_RATE_CONTROL_INFORMATION: u32 = 15;
    const CPU_RATE_ENABLE: u32 = 0x1;
    const CPU_RATE_HARD_CAP: u32 = 0x4;
    // PROCESS_TERMINATE | PROCESS_SET_QUOTA: what AssignProcessToJobObject needs.
    const ADOPT_ACCESS: u32 = 0x0001 | 0x0100;
    const MB: usize = 1024 * 1024;

    /// `cpus` cores of `threads` as the job's rate: 1/100 percent of the whole PC, 1 to 10,000.
    pub fn cpu_rate(cpus: f64, threads: usize) -> u32 {
        ((cpus / threads.max(1) as f64) * 10_000.0).round().clamp(1.0, 10_000.0) as u32
    }

    /// One Job Object, closed (ending what is still in it) when dropped.
    pub struct Job(isize);

    impl Job {
        pub fn new(memory_mb: i64) -> Option<Job> {
            // SAFETY: a nameless job with default security; the handle is owned by the `Job`.
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Job(handle as isize);
            job.set_memory(memory_mb).then_some(job)
        }

        fn set<T>(&self, class: u32, info: &mut T) -> bool {
            // SAFETY: `info` is the struct `class` names, its size passed with it.
            unsafe { SetInformationJobObject(self.0 as Handle, class, (info as *mut T).cast(), std::mem::size_of::<T>() as u32) != 0 }
        }

        fn limits(&self) -> Extended {
            let mut info = Extended::default();
            let size = std::mem::size_of::<Extended>() as u32;
            // SAFETY: `info` is the extended limit struct, `size` its size. A failed query leaves the defaults.
            unsafe { QueryInformationJobObject(self.0 as Handle, EXTENDED_LIMIT_INFORMATION, (&mut info as *mut Extended).cast(), size, std::ptr::null_mut()) };
            info
        }

        /// The job's memory cap now, in MB (0: none).
        #[cfg(test)]
        pub fn memory_mb(&self) -> usize {
            let info = self.limits();
            if info.basic.limit_flags & LIMIT_JOB_MEMORY == 0 { 0 } else { info.job_memory_limit / MB }
        }

        /// Cap everything in the job together at `memory_mb` (0: no cap), live.
        pub fn set_memory(&self, memory_mb: i64) -> bool {
            let mut info = self.limits();
            info.basic.limit_flags |= KILL_ON_JOB_CLOSE;
            if memory_mb > 0 {
                info.basic.limit_flags |= LIMIT_JOB_MEMORY;
                info.job_memory_limit = usize::try_from(memory_mb).unwrap_or(0).saturating_mul(MB);
            } else {
                info.basic.limit_flags &= !LIMIT_JOB_MEMORY;
                info.job_memory_limit = 0;
            }
            self.set(EXTENDED_LIMIT_INFORMATION, &mut info)
        }

        /// Hold everything in the job to `cpus` cores (0: no cap), live.
        pub fn set_cpu(&self, cpus: f64) -> bool {
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
            let mut info = if cpus > 0.0 { CpuRate { flags: CPU_RATE_ENABLE | CPU_RATE_HARD_CAP, rate: cpu_rate(cpus, threads) } } else { CpuRate::default() };
            self.set(CPU_RATE_CONTROL_INFORMATION, &mut info)
        }

        /// Put the (suspended) child in the job, then let it run; it is resumed even when
        /// joining failed (false: it runs without the job).
        pub fn adopt(&self, child: &std::process::Child) -> bool {
            let process = child.as_raw_handle();
            // SAFETY: the child's own process handle, alive while `child` is.
            unsafe {
                let joined = AssignProcessToJobObject(self.0 as Handle, process) != 0;
                NtResumeProcess(process);
                joined
            }
        }

        /// Put a running process (the walled child the helper started) in the job.
        pub fn adopt_pid(&self, pid: u32) -> bool {
            // SAFETY: a handle opened here and closed here.
            unsafe {
                let process = OpenProcess(ADOPT_ACCESS, 0, pid);
                if process.is_null() {
                    return false;
                }
                let joined = AssignProcessToJobObject(self.0 as Handle, process) != 0;
                CloseHandle(process);
                joined
            }
        }

        pub fn terminate(&self) {
            // SAFETY: the job's own handle.
            unsafe { TerminateJobObject(self.0 as Handle, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closed once, here.
            unsafe { CloseHandle(self.0 as Handle) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_limit_struct_has_windows_size() {
            assert_eq!(std::mem::size_of::<super::Extended>(), 144);
            assert_eq!(std::mem::size_of::<super::CpuRate>(), 8);
        }

        #[test]
        fn a_job_cap_changes_live() {
            let job = Job::new(0).expect("a job");
            assert_eq!(job.memory_mb(), 0);
            assert!(job.set_memory(256));
            assert_eq!(job.memory_mb(), 256);
            assert!(job.limits().basic.limit_flags & KILL_ON_JOB_CLOSE != 0, "it still ends with Ducky");
            assert!(job.set_memory(0));
            assert_eq!(job.memory_mb(), 0);
            assert!(job.set_cpu(1.0) && job.set_cpu(0.0));
            assert_eq!((cpu_rate(2.0, 8), cpu_rate(100.0, 8), cpu_rate(0.0001, 8)), (2500, 10_000, 1));
        }

        #[test]
        fn a_walled_pid_outside_the_job_is_adopted() {
            let ping = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join(r"System32\PING.EXE");
            let mut child = std::process::Command::new(ping).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
            let job = Job::new(512).unwrap();
            let mut inside = 0;
            // SAFETY: the child's handle and the job's, both alive.
            unsafe { IsProcessInJob(child.as_raw_handle(), job.0 as Handle, &mut inside) };
            assert_eq!(inside, 0, "started outside the job");
            assert!(job.adopt_pid(child.id()));
            // SAFETY: as above.
            unsafe { IsProcessInJob(child.as_raw_handle(), job.0 as Handle, &mut inside) };
            assert_ne!(inside, 0, "now in the job, under its cap");
            assert!(!job.adopt_pid(0), "no such process");
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
mod posix {
    use std::os::unix::process::CommandExt;

    #[cfg(target_os = "linux")]
    unsafe extern "C" {
        fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
    }

    /// Its own process group; on Linux it dies with Ducky. Its memory is the watchdog's to
    /// hold (resident memory, the whole tree). Never an address-space rlimit: that counts
    /// reservations, not use, and the walls helper, bwrap, a threaded program or Node reserve
    /// far more than their cap, so the start died at once with no output.
    pub fn limit(command: &mut std::process::Command, _memory_mb: i64) {
        command.process_group(0);
        #[cfg(target_os = "linux")]
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                prctl(1, 9, 0, 0, 0); // PR_SET_PDEATHSIG, SIGKILL
                Ok(())
            });
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn a_small_cap_never_stops_the_start() {
            // A 1 MB address space would fail this exec; the cap is the watchdog's, not an rlimit.
            let mut sh = std::process::Command::new("/bin/sh");
            sh.args(["-c", "echo started"]);
            super::limit(&mut sh, 1);
            let out = sh.output().expect("sh starts");
            assert!(out.status.success(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "started");
        }
    }
}

/// The listening-socket tables.
mod ports {
    /// (pid, port) of every listening TCP socket of `pids` (all of them on Windows).
    #[cfg(windows)]
    pub fn listening(_pids: &[i64]) -> Vec<(i64, u16)> {
        tcp_table(3) // TCP_TABLE_OWNER_PID_LISTENER
    }

    /// The owner pid of every TCP socket that has one (TIME_WAIT rows have none).
    #[cfg(windows)]
    pub fn owners() -> Vec<i64> {
        tcp_table(5).into_iter().map(|(pid, _)| pid).filter(|pid| *pid != 0).collect() // TCP_TABLE_OWNER_PID_ALL
    }

    /// ponytail: Windows only; a POSIX sandbox program has its rlimits instead.
    #[cfg(not(windows))]
    pub fn owners() -> Vec<i64> {
        Vec::new()
    }

    #[cfg(windows)]
    fn tcp_table(class: u32) -> Vec<(i64, u16)> {
        use std::ffi::c_void;
        #[link(name = "iphlpapi")]
        unsafe extern "system" {
            fn GetExtendedTcpTable(table: *mut c_void, size: *mut u32, order: i32, family: u32, class: u32, reserved: u32) -> u32;
        }
        let mut out = Vec::new();
        // (family, row size, port offset, pid offset): the same rows for every owner-pid class.
        for (family, row, port_at, pid_at) in [(2u32, 24usize, 8usize, 20usize), (23, 56, 20, 52)] {
            let mut size = 0u32;
            // SAFETY: a null table asks for the size only.
            unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, family, class, 0) };
            let mut buf = vec![0u8; size as usize + 4096];
            let mut size = buf.len() as u32;
            // SAFETY: `buf` holds `size` bytes.
            if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, family, class, 0) } != 0 {
                continue;
            }
            out.extend(parse_table(&buf[..size as usize], row, port_at, pid_at));
        }
        out
    }

    /// `MIB_TCP(6)TABLE_OWNER_PID`: a count, then rows; each port in network order.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn parse_table(buf: &[u8], row: usize, port_at: usize, pid_at: usize) -> Vec<(i64, u16)> {
        let word = |at: usize| buf.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let count = word(0) as usize;
        (0..count)
            .map(|i| 4 + i * row)
            .take_while(|start| start + row <= buf.len())
            .map(|start| {
                let raw = word(start + port_at);
                (i64::from(word(start + pid_at)), u16::from_be_bytes([raw as u8, (raw >> 8) as u8]))
            })
            .collect()
    }

    /// Each process's own `/proc/<pid>/net/tcp(6)` LISTEN rows by socket inode (read once per
    /// network namespace), owners found in `/proc/<pid>/fd`. A walled program runs in its own
    /// namespace, so Ducky's `/proc/net/tcp` never lists its sockets.
    #[cfg(target_os = "linux")]
    #[allow(clippy::disallowed_methods)] // called in spawn_blocking
    pub fn listening(pids: &[i64]) -> Vec<(i64, u16)> {
        let mut tables: std::collections::HashMap<String, std::collections::HashMap<String, u16>> = std::collections::HashMap::new();
        let mut out = Vec::new();
        for pid in pids {
            // Unreadable namespace link: a table of its own (never another pid's).
            let ns = std::fs::read_link(format!("/proc/{pid}/ns/net")).map_or_else(|_| format!("pid:{pid}"), |l| l.to_string_lossy().into_owned());
            let by_inode = tables.entry(ns).or_insert_with(|| {
                ["tcp", "tcp6"].iter().flat_map(|table| parse_proc_net(&std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).unwrap_or_default())).collect()
            });
            for fd in std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten() {
                let link = std::fs::read_link(fd.path()).map(|l| l.to_string_lossy().into_owned()).unwrap_or_default();
                let inode = link.strip_prefix("socket:[").and_then(|rest| rest.strip_suffix(']')).unwrap_or_default();
                if let Some(port) = by_inode.get(inode) {
                    out.push((*pid, *port));
                }
            }
        }
        out
    }

    /// inode to port of a `/proc/net/tcp` table's LISTEN (`0A`) rows.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn parse_proc_net(text: &str) -> Vec<(String, u16)> {
        text.lines()
            .skip(1)
            .filter_map(|line| {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 10 || cols[3] != "0A" {
                    return None;
                }
                let port = u16::from_str_radix(cols[1].rsplit(':').next()?, 16).ok()?;
                Some((cols[9].to_string(), port))
            })
            .collect()
    }

    /// `lsof`'s listening TCP sockets of `pids`.
    #[cfg(all(unix, not(target_os = "linux")))]
    #[allow(clippy::disallowed_methods)] // called in spawn_blocking
    pub fn listening(pids: &[i64]) -> Vec<(i64, u16)> {
        if pids.is_empty() {
            return Vec::new();
        }
        let list = pids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let Ok(out) = std::process::Command::new("lsof").args(["-nP", "-a", "-p", &list, "-iTCP", "-sTCP:LISTEN", "-F", "pn"]).output() else { return Vec::new() };
        let (mut pid, mut found) = (0i64, Vec::new());
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(p) = line.strip_prefix('p') {
                pid = p.parse().unwrap_or(0);
            } else if let Some(port) = line.strip_prefix('n').and_then(|n| n.rsplit(':').next()).and_then(|p| p.parse().ok()) {
                found.push((pid, port));
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_test_ducky_is_marked_by_its_boot_pid_only() {
        let crash = std::env::temp_dir().join(format!("ducky-stopped-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&crash).unwrap();
        assert_eq!(stopped_ducky(&crash, &[10, 11]), None, "no boot record: not a Ducky");
        std::fs::write(crash.join("boot.json"), r#"{"pid": 11, "state": "ok"}"#).unwrap();
        // The backend is a child of the launched program: anywhere in the stopped tree counts.
        assert_eq!(stopped_ducky(&crash, &[10, 11]), Some(11));
        assert_eq!(stopped_ducky(&crash, &[10, 12]), None, "another program of the sandbox is not that Ducky");
        std::fs::remove_dir_all(crash).unwrap();
    }

    #[test]
    fn port_tables_read_their_rows() {
        let mut buf = 1u32.to_le_bytes().to_vec();
        let mut row = vec![0u8; 24];
        row[8..12].copy_from_slice(&[0x1F, 0x90, 0, 0]); // 8080 in network order
        row[20..24].copy_from_slice(&4242u32.to_le_bytes());
        buf.extend(row);
        assert_eq!(ports::parse_table(&buf, 24, 8, 20), vec![(4242, 8080)]);
        let net = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 555 1\n   1: 0100007F:0050 00000000:0000 01 00000000:00000000 00:00000000 00000000  1000        0 556 1\n";
        assert_eq!(ports::parse_proc_net(net), vec![("555".to_string(), 8080)]);
    }

    #[test]
    fn a_tree_counts_every_process_s_sockets_and_only_those() {
        let counts = std::collections::HashMap::from([(10, 3000), (11, 900), (99, 5000)]);
        assert_eq!(super::tree_sockets(&[10, 11, 12], &counts), 3900);
        assert!(super::tree_sockets(&[10, 11], &counts) > super::SOCKET_CAP);
        assert_eq!(super::tree_sockets(&[12], &counts), 0);
    }

    #[cfg(windows)]
    #[test]
    fn the_socket_count_sees_this_process_s_own_sockets() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (_accepted, _) = server.accept().unwrap();
        let mine = super::sockets_by_pid().get(&i64::from(std::process::id())).copied().unwrap_or(0);
        assert!(mine >= 3, "listener + both ends, got {mine}");
        drop(client);
    }

    // ---- walls (S3.4) ------------------------------------------------------------------

    /// A process that runs for a minute and opens no window.
    #[allow(clippy::needless_return)]
    fn sleeper() -> (PathBuf, Vec<String>) {
        #[cfg(windows)]
        return (
            PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join(r"System32\PING.EXE"),
            ["-n", "60", "127.0.0.1"].map(String::from).to_vec(),
        );
        #[cfg(not(windows))]
        return (PathBuf::from("/bin/sleep"), vec!["60".to_string()]);
    }

    /// What the fake walls were asked: (cwd, argv, env_keep, pidfile).
    static ASKED: Mutex<Vec<(PathBuf, Vec<String>, Vec<String>, PathBuf)>> = Mutex::new(Vec::new());

    /// Walls that start the sleeper as the "helper" and record what they were asked.
    fn fake_walls(cwd: &Path, argv: &[String], env_keep: &[String], pidfile: &Path) -> Option<Result<Wrap, String>> {
        locked(&ASKED).push((cwd.to_path_buf(), argv.to_vec(), env_keep.to_vec(), pidfile.to_path_buf()));
        let (program, args) = sleeper();
        Some(Ok(Wrap { program, args, env: vec![("DUCKY_WALLS_POLICY".into(), "{}".into())], held: Leases::default() }))
    }

    fn no_walls(_: &Path, _: &[String], _: &[String], _: &Path) -> Option<Result<Wrap, String>> {
        Some(Err("no walls on this PC: the fix".into()))
    }

    /// A walled program started through the fake helper, in a fresh folder; its log path too.
    fn walled_program(argv: &[String]) -> (Arc<Program>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-walled-app-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("logs").join("1.log");
        let env = BTreeMap::from([("PATH".to_string(), std::env::var("PATH").unwrap_or_default()), ("PORT".to_string(), "8000".to_string())]);
        let prog = start_with(fake_walls, |_| None, "walls-test", "app", argv.to_vec(), &dir, &env, log.clone(), Map::new(), 0).unwrap();
        (prog, log)
    }

    /// The walled child: started on its own (not under the helper), its pid in the pid file in
    /// the helper's own format (`walls::helper::write_pidfile`: `{"pid": N}`).
    #[allow(clippy::disallowed_methods)]
    fn walled_child(log: &Path) -> Child {
        let (program, args) = sleeper();
        let child = std::process::Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        std::fs::write(pid_file(log), serde_json::json!({"pid": child.id()}).to_string()).unwrap();
        child
    }

    #[test]
    fn the_pid_file_is_read_in_the_helpers_format() {
        assert_eq!(pid_in("{\"pid\": 4242}"), Some(4242));
        assert_eq!(pid_in(" 4242\n"), Some(4242));
        assert_eq!(pid_in("{\"pid\": -1}"), None);
        assert_eq!(pid_in(""), None);
    }

    fn cleanup(prog: &Program, log: &Path, mut walled: Option<Child>) {
        if let Some(child) = walled.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = locked(&prog.child).kill();
        forget(prog.pid);
        let _ = std::fs::remove_dir_all(log.parent().and_then(Path::parent).unwrap());
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn a_program_in_a_sandbox_starts_through_the_helper_with_its_pid_file() {
        let wrap = Wrap { program: "/opt/ducky/UEFN-Ducky".into(), args: argv(&["sandbox-exec", "--", "python", "-m", "http.server"]), env: vec![("DUCKY_WALLS_POLICY".into(), "{\"v\":1}".into())], held: Leases::default() };
        let env = BTreeMap::from([("PATH".to_string(), "/sbx/bin".to_string())]);
        let command = command_for(&argv(&["python", "-m", "http.server"]), Path::new("/sbx/work"), &env, Some(&wrap));
        assert_eq!(command.get_program(), "/opt/ducky/UEFN-Ducky");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["sandbox-exec", "--", "python", "-m", "http.server"]);
        assert_eq!(command.get_current_dir(), Some(Path::new("/sbx/work")));
        let envs: Vec<_> = command.get_envs().filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string()))).collect();
        assert!(envs.contains(&("DUCKY_WALLS_POLICY".into(), "{\"v\":1}".into())), "the rules ride in the env");
        assert!(envs.contains(&("PATH".into(), "/sbx/bin".into())));
        let plain = command_for(&argv(&["python"]), Path::new("/sbx/work"), &env, None);
        assert_eq!(plain.get_program(), "python");

        let (prog, log) = walled_program(&argv(&["python", "-m", "http.server", "8000"]));
        assert!(prog.alive(), "the helper runs");
        let asked = locked(&ASKED).iter().find(|a| a.3 == pid_file(&log)).cloned().expect("the walls were asked");
        assert_eq!(asked.3, log.parent().unwrap().join("1.log.pid"), "logs/<log name>.pid");
        assert_eq!(asked.1, argv(&["python", "-m", "http.server", "8000"]));
        assert!(asked.2.contains(&"PORT".to_string()) && asked.2.contains(&"PATH".to_string()), "env_keep = the names it was given");
        assert_eq!(prog.walled_pid(), None, "no pid file yet");
        cleanup(&prog, &log, None);

        let dir = std::env::temp_dir();
        let refused = start_with(no_walls, |_| None, "walls-test", "app", argv(&["python"]), &dir, &BTreeMap::new(), dir.join("never.log"), Map::new(), 0);
        assert_eq!(refused.err().as_deref(), Some("no walls on this PC: the fix"), "refused, never started unwalled");
    }

    #[test]
    fn walls_that_never_connected_refuse_a_sandbox_program() {
        let root = paths::root().join(format!("unconnected-{}", crate::api::uuid4()));
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let (program, args) = sleeper();
        let given: Vec<String> = std::iter::once(program.to_string_lossy().into_owned()).chain(args).collect();
        let refused = start_with(walls_unconnected, |_| None, "unconnected-test", "app", given.clone(), &work, &BTreeMap::new(), root.join("logs").join("1.log"), Map::new(), 0);
        assert_eq!(refused.err().as_deref(), Some(crate::sandbox::walls::wrapper::NO_RULES), "refused, never started unwalled");
        assert!(of("unconnected-test").is_empty(), "no process was started");
        let _ = std::fs::remove_dir_all(&root);
        // Outside every sandbox nothing is walled: it starts as it is.
        let dir = std::env::temp_dir().join(format!("ducky-unconnected-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(walls_unconnected(&dir, &given, &[], Path::new("p")).is_none());
        // logs/<name>: cleanup removes the log's grandparent, `dir`, never the temp folder itself
        let log = dir.join("logs").join("1.log");
        let prog = start_with(walls_unconnected, |_| None, "unconnected-outside", "app", given, &dir, &BTreeMap::new(), log.clone(), Map::new(), 0).unwrap();
        assert!(prog.alive());
        cleanup(&prog, &log, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_manifest_keeps_the_command_the_agent_gave() {
        let given = argv(&["node", "server.js", "--port", "8000"]);
        let (prog, log) = walled_program(&given);
        assert_eq!(prog.argv, given, "the unwrapped command, so relaunch wraps it again");
        assert_eq!(prog.row(None)["name"], "app");
        cleanup(&prog, &log, None);
    }

    #[test]
    fn a_programs_tree_joins_the_helpers_and_the_walled_pids() {
        let (prog, log) = walled_program(&argv(&["app"]));
        let walled = walled_child(&log);
        assert_eq!(prog.walled_pid(), Some(walled.id()));
        let tree = prog.tree(&crate::proc::table());
        assert!(tree.contains(&i64::from(prog.pid)), "the helper's tree");
        assert!(tree.contains(&i64::from(walled.id())), "the walled pid's tree");
        assert_eq!(tree.iter().filter(|pid| **pid == i64::from(prog.pid)).count(), 1, "each pid once");
        assert_eq!(joined_tree(&crate::proc::Table::new(), 7, Some(9)), vec![7], "an ended walled pid adds nothing");
        cleanup(&prog, &log, Some(walled));
    }

    #[test]
    fn a_port_held_by_the_walled_process_is_the_programs_own() {
        let (prog, log) = walled_program(&argv(&["python", "-m", "http.server", "8000"]));
        let walled = walled_child(&log);
        let procs = crate::proc::table();
        let listening = BTreeMap::from([(i64::from(walled.id()), vec![8000u16]), (1_999_999, vec![9999])]);
        let row = prog.row(Some((&procs, &listening)));
        assert_eq!(row["listening"], json!([8000]));
        assert!(row["processes"].as_u64().unwrap() >= 2, "the helper and the walled child");
        cleanup(&prog, &log, Some(walled));
    }

    #[tokio::test]
    async fn stopping_a_program_ends_both_trees() {
        let (prog, log) = walled_program(&argv(&["app"]));
        let mut walled = walled_child(&log);
        assert!(prog.walled_pid().is_some());
        prog.stop(Duration::from_secs(5)).await;
        assert!(!prog.alive(), "the helper ended");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while walled.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(walled.try_wait().unwrap().is_some(), "the walled child ended too");
        cleanup(&prog, &log, Some(walled));
    }

    // ---- VM apps (S6.6) ----------------------------------------------------------------

    /// A box rooted at the temp folder whose "podman" is the sleeper: it rejects podman's
    /// arguments and exits, but starting it is all these tests need.
    fn fake_vm(_: &Path) -> Option<VmBox> {
        Some(VmBox { podman: sleeper().0, podman_args: Vec::new(), podman_env: Vec::new(), container: "ducky-chat-1".into(), host_root: std::env::temp_dir(), box_root: "/sandbox".into() })
    }

    #[test]
    fn a_vm_program_starts_through_podman_with_the_command_as_given() {
        let dir = std::env::temp_dir().join(format!("ducky-vm-app-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("logs").join("7.log");
        let given = argv(&["python3", "-m", "http.server", "8000"]);
        let prog = start_with(fake_walls, fake_vm, "vm-test", "app", given.clone(), &dir, &BTreeMap::new(), log.clone(), Map::new(), 0).unwrap();
        assert_eq!(prog.argv, given, "the manifest keeps the agent's command");
        let (vm, pid) = prog.vm.clone().expect("a VM app");
        assert_eq!((vm.container.as_str(), pid.as_str()), ("ducky-chat-1", "/tmp/ducky-7.log.pid"));
        assert_eq!(prog.pidfile, None, "the native walls are not asked");
        assert!(!locked(&ASKED).iter().any(|a| a.3 == pid_file(&log)));
        cleanup(&prog, &log, None);
    }

    #[test]
    fn listening_ports_are_read_from_the_boxs_proc_net() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000:1F40 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 555 1\n   1: 0100007F:0050 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 556 1\n";
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000000000000000000000000000:1F40 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 557 1\n   1: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 558 1\n";
        assert_eq!(box_listening(&format!("{tcp}{tcp6}")), vec![3000, 8000], "LISTEN rows of both tables, each port once");
        assert!(box_listening("").is_empty());
        assert_eq!(look_up_in_box(&std::env::temp_dir(), "python3"), None, "no VM connected: the PC's sandbox PATH");
    }

    /// Read through the process's own `/proc/<pid>/net` (its network namespace's table).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_listening_port_is_found_in_its_own_net_table() {
        let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (pid, port) = (i64::from(std::process::id()), socket.local_addr().unwrap().port());
        let found = super::ports::listening(&[pid, pid]);
        assert!(found.contains(&(pid, port)), "{found:?}");
    }

    // ---- budget and live caps (S8.32) --------------------------------------------------

    #[test]
    fn the_apps_budget_is_the_setting_or_a_quarter() {
        use super::super::settings::Budget;
        let auto = Budget { memory_gb: 0.0, cores: 0 };
        let b = apps_budget_for(auto, 16_384, 12);
        assert_eq!((b.memory_mb, b.cpus), (4096, 6), "a quarter and half the threads");
        let reported = apps_budget_for(auto, 16_382, 4);
        assert_eq!((reported.memory_mb, reported.cpus), (4095, 2), "a quarter of what the PC reports, never rounded up");
        assert_eq!(apps_budget_for(auto, 4096, 1).memory_mb, 2048, "never below 2,048 MB");
        assert_eq!(apps_budget_for(auto, 4096, 1).cpus, 1, "at least one core");
        assert_eq!(apps_budget_for(auto, 65_536, 32).memory_mb, 8192, "never above 8,192 MB");
        let set = apps_budget_for(Budget { memory_gb: 1.5, cores: 3 }, 65_536, 32);
        assert_eq!((set.memory_mb, set.cpus), (1536, 3), "the setting wins");
        assert!(apps_budget(auto).memory_mb >= 2048);
    }

    static WAKES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn count_wake() {
        WAKES.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn a_new_cap_reaches_the_watchdog_at_once() {
        connect_watchdog(count_wake);
        let (prog, log) = walled_program(&argv(&["app"]));
        assert_eq!((prog.memory_cap_mb(), prog.cpus()), (0, None));
        assert_eq!(prog.held_by_os(), cfg!(windows), "the Job holds it on Windows, the watchdog elsewhere");
        let before = WAKES.load(Ordering::SeqCst);
        let held = prog.set_caps(512, 1.5);
        assert_eq!((prog.memory_cap_mb(), prog.cpus()), (512, Some(1.5)), "the numbers the watchdog reads");
        assert!(WAKES.load(Ordering::SeqCst) > before, "the watchdog is woken");
        assert_eq!(held, cfg!(windows));
        // Parallel tests run apps named "app" in this chat too: any of them may take it, one
        // being stopped included (its Job no longer holds), so only "found" is asserted here.
        assert!(set_caps_of("walls-test", "app", 1024, 0.0).is_some());
        assert_eq!(set_caps_of("walls-test", "nope", 1024, 0.0), None);
        cleanup(&prog, &log, None);
    }

    fn vm_walls(_: &Path, _: &[String], _: &[String], _: &Path) -> Option<Result<Wrap, String>> {
        Some(Err(super::super::walls::wrapper::IN_THE_VM.into()))
    }

    fn other_fix(_: &Path, _: &[String], _: &[String], _: &Path) -> Option<Result<Wrap, String>> {
        Some(Err("Turn on virtualization.".into()))
    }

    #[test]
    fn a_box_that_is_not_ready_says_so_and_starts_nothing() {
        let dir = std::env::temp_dir();
        let before = of("box-not-ready").len();
        let refused = start_with(vm_walls, |_| None, "box-not-ready", "app", argv(&["python3"]), &dir, &BTreeMap::new(), dir.join("box-not-ready.log"), Map::new(), 0);
        let said = refused.err().expect("refused");
        assert_eq!(said, vm_apps::BOX_NOT_READY);
        assert!(said.contains("sandbox_status") && said.contains("Try again"), "it says what to do");
        assert_ne!(said, super::super::walls::wrapper::IN_THE_VM);
        assert_eq!(of("box-not-ready").len(), before, "nothing started outside the box");
    }

    #[test]
    fn native_walls_keep_their_own_path() {
        let dir = std::env::temp_dir();
        let refused = start_with(other_fix, |_| None, "native-walls", "app", argv(&["python3"]), &dir, &BTreeMap::new(), dir.join("native-walls.log"), Map::new(), 0);
        assert_eq!(refused.err().as_deref(), Some("Turn on virtualization."), "another fix is passed on as it is");
        let (prog, log) = walled_program(&argv(&["app"]));
        assert!(prog.alive() && prog.pidfile.is_some(), "native walls still start through the helper");
        cleanup(&prog, &log, None);
    }

    // ---- drive letters (S1.18m) --------------------------------------------------------

    use super::super::walls::{self, drives, fixtures, Os};

    /// One letter test at a time: they share `LETTER_WRAP`.
    static LETTER_TESTS: Mutex<()> = Mutex::new(());
    /// The walled start the fake walls hand out next.
    static LETTER_WRAP: Mutex<Option<Wrap>> = Mutex::new(None);

    /// Walls that hand out `LETTER_WRAP`, run as the sleeper in the temp folder (the fake
    /// letters map nothing a process could start in).
    fn letter_walls(_: &Path, _: &[String], _: &[String], _: &Path) -> Option<Result<Wrap, String>> {
        let mut wrap = locked(&LETTER_WRAP).take()?;
        (wrap.program, wrap.args) = sleeper();
        wrap.env.retain(|(key, _)| key != walls::wrapper::CWD_ENV);
        wrap.env.push((walls::wrapper::CWD_ENV.into(), std::env::temp_dir().display().to_string()));
        Some(Ok(wrap))
    }

    /// A sandbox's walled start on the fake letters `S:` and `T:` (its own and the tools'), both
    /// of them: no letter is left for another sandbox while it is held.
    fn letter_start(drives: &Arc<drives::Drives>) -> (Wrap, PathBuf) {
        let sandbox = fixtures::letter_sandbox(&format!("letters-{}", crate::api::uuid4()));
        let held = walls::hold_with(Os::Windows, &sandbox, |path, shared| drives.lease(path, None, shared)).expect("two letters");
        assert!(held.letters().is_some_and(|l| l.build.is_none()), "own + tools letters only");
        let wrapper = walls::wrapper_on(&sandbox, fixtures::policy(), held, PathBuf::from("ducky"), &sandbox.join("work"), &Default::default());
        (wrapper.wrap(&argv(&["npm", "run", "dev"]), &[], None, false), sandbox)
    }

    /// Whether another sandbox can get a letter now (it gives it straight back).
    fn a_letter_is_free(drives: &Arc<drives::Drives>) -> bool {
        drives.lease(&fixtures::letter_sandbox(&format!("other-{}", crate::api::uuid4())), None, false).is_ok()
    }

    fn start_lettered(drives: &Arc<drives::Drives>, chat: &str) -> (Arc<Program>, PathBuf) {
        let (wrap, _) = letter_start(drives);
        *locked(&LETTER_WRAP) = Some(wrap);
        let dir = std::env::temp_dir().join(format!("ducky-letter-app-{}", crate::api::uuid4()));
        let log = dir.join("logs").join("1.log");
        let prog = start_with(letter_walls, |_| None, chat, "dev", argv(&["npm", "run", "dev"]), &std::env::temp_dir(), &BTreeMap::new(), log.clone(), Map::new(), 0).unwrap();
        (prog, log)
    }

    #[test]
    fn a_running_program_keeps_its_letter() {
        let _one = locked(&LETTER_TESTS);
        let drives = fixtures::fake_drives(&[], &['S', 'T']);
        let (prog, log) = start_lettered(&drives, "letters-running");
        assert!(prog.alive());
        assert_eq!(prog.letters().map(|l| l.sandbox), Some('S'), "the record holds the sandbox's letter");
        assert!(!a_letter_is_free(&drives), "while it runs, no other sandbox gets S: or T:");

        let wrap = Wrap { env: vec![(walls::wrapper::CWD_ENV.into(), r"S:\work".into())], ..Wrap::default() };
        let command = command_for(&argv(&["npm"]), Path::new(r"C:\real\sandbox\work"), &BTreeMap::new(), Some(&wrap));
        assert_eq!(command.get_current_dir(), Some(Path::new(r"S:\work")), "started on the letter, never the real path");
        cleanup(&prog, &log, None);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the guard serialises the letter tests; nothing it awaits takes it
    async fn the_letter_is_free_after_the_program_exits() {
        let _one = locked(&LETTER_TESTS);
        let drives = fixtures::fake_drives(&[], &['S', 'T']);
        let (prog, log) = start_lettered(&drives, "letters-exit");
        assert!(!a_letter_is_free(&drives));
        let _ = locked(&prog.child).kill();
        let _ = locked(&prog.child).wait();
        reap().await;
        assert_eq!(prog.letters(), None, "an ended program gives its letters back");
        assert!(a_letter_is_free(&drives), "S: is idle again");
        cleanup(&prog, &log, None);

        let (prog, log) = start_lettered(&drives, "letters-stop");
        assert!(prog.letters().is_some());
        stop("letters-stop", prog.pid).await;
        assert_eq!(prog.letters(), None, "a stopped program gives them back too");
        assert!(a_letter_is_free(&drives));
        cleanup(&prog, &log, None);
    }

    #[test]
    fn no_letter_starts_no_program() {
        fn no_letter(_: &Path, _: &[String], _: &[String], _: &Path) -> Option<Result<Wrap, String>> {
            Some(Err(format!("{}: 19 sandboxes are running walled programs right now.", drives::NO_LETTER)))
        }
        let dir = std::env::temp_dir();
        let before = of("letters-none").len();
        let refused = start_with(no_letter, |_| None, "letters-none", "dev", argv(&["npm"]), &dir, &BTreeMap::new(), dir.join("letters-none.log"), Map::new(), 0);
        let said = refused.err().expect("refused");
        assert!(said.starts_with(drives::NO_LETTER), "passed on as it is: {said}");
        assert_eq!(of("letters-none").len(), before, "nothing started");
    }

    #[test]
    fn programs_uses_the_shared_vm_apps() {
        let source = include_str!("programs.rs");
        let copy = ["#[path", " = \"vm/apps.rs\"]"].concat();
        assert!(!source.contains(&copy), "a second copy of vm/apps.rs has its own empty connect_vm slot");
    }

    #[test]
    fn a_cap_is_never_above_what_was_asked() {
        assert!(memory_cap(64) <= 64);
        assert!(memory_cap(64) >= 1);
    }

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
