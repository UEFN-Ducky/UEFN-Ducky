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

use std::collections::{BTreeMap, HashMap};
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
    pub memory_mb: i64,
    child: Mutex<Child>,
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
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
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
    for ports in out.values_mut() {
        ports.sort_unstable();
    }
    out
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

fn forget(pid: u32) {
    locked(&PROGRAMS).retain(|prog| prog.pid != pid);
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

/// Start `argv` in `cwd` with `env` (the whole environment), its output going to `log`, its
/// memory capped at `memory_mb` (0: none).
#[allow(clippy::too_many_arguments)]
pub fn start(conv_id: &str, name: &str, argv: Vec<String>, cwd: &Path, env: &BTreeMap<String, String>, log: PathBuf, ports: Map<String, Value>, memory_mb: i64) -> Result<Arc<Program>, String> {
    let (program, args) = argv.split_first().ok_or("nothing to start")?;
    if let Some(folder) = log.parent() {
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    let mut command = std::process::Command::new(program);
    command.args(args).current_dir(cwd).env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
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
        #[cfg(windows)]
        job,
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

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: u32, info: *mut c_void, length: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: Handle) -> i32;
    }

    const KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const LIMIT_JOB_MEMORY: u32 = 0x0200;
    const EXTENDED_LIMIT_INFORMATION: u32 = 9;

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
            let mut info = Extended::default();
            info.basic.limit_flags = KILL_ON_JOB_CLOSE;
            if memory_mb > 0 {
                info.basic.limit_flags |= LIMIT_JOB_MEMORY;
                info.job_memory_limit = usize::try_from(memory_mb).unwrap_or(0).saturating_mul(1024 * 1024);
            }
            let size = std::mem::size_of::<Extended>() as u32;
            // SAFETY: `info` is the extended limit struct the class names, `size` its size.
            let set = unsafe { SetInformationJobObject(handle, EXTENDED_LIMIT_INFORMATION, (&mut info as *mut Extended).cast(), size) };
            (set != 0).then_some(job)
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
        #[test]
        fn the_limit_struct_has_windows_size() {
            assert_eq!(std::mem::size_of::<super::Extended>(), 144);
        }
    }
}

#[cfg(unix)]
mod posix {
    use std::os::unix::process::CommandExt;

    unsafe extern "C" {
        fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
        #[cfg(target_os = "linux")]
        fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
    }

    #[cfg(target_os = "linux")]
    const RLIMIT_AS: i32 = 9;
    #[cfg(not(target_os = "linux"))]
    const RLIMIT_AS: i32 = 5;

    /// Its own process group, its address space capped; on Linux it dies with Ducky.
    pub fn limit(command: &mut std::process::Command, memory_mb: i64) {
        command.process_group(0);
        let cap = u64::try_from(memory_mb.max(0)).unwrap_or(0) * 1024 * 1024;
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // The outer `unsafe` covers this closure: an inner block is an unused_unsafe error.
                #[cfg(target_os = "linux")]
                prctl(1, 9, 0, 0, 0); // PR_SET_PDEATHSIG, SIGKILL
                if cap > 0 {
                    setrlimit(RLIMIT_AS, &[cap, cap]);
                }
                Ok(())
            });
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

    /// `/proc/net/tcp(6)` LISTEN rows by socket inode, owners found in `/proc/<pid>/fd`.
    #[cfg(target_os = "linux")]
    #[allow(clippy::disallowed_methods)] // called in spawn_blocking
    pub fn listening(pids: &[i64]) -> Vec<(i64, u16)> {
        let mut by_inode = std::collections::HashMap::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            by_inode.extend(parse_proc_net(&std::fs::read_to_string(table).unwrap_or_default()));
        }
        let mut out = Vec::new();
        for pid in pids {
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
