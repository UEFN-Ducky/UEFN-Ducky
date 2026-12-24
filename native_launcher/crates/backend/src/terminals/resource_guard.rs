//! How much of the PC agents' terminals may take, together
//! (`frontend/ui_web/terminal/resource_guard.py`): one budget, the commit limit less what
//! everything else holds, a reserve and room for UEFN to grow, split across the live agent
//! terminals by what each holds.
//!
//! Nov 2026: an agent's `cargo test` beside UEFN froze a 16 GB PC, and UEFN died with "The
//! paging file is too small". So an agent terminal's shell and everything it starts sit in one
//! Windows job ([`Guard`]): capped in memory, below normal priority, and at idle priority for a
//! test or build run while UEFN is open. The agent is told when a command ran into the cap. The
//! person's own terminals have no guard; sandbox programs keep their own cap
//! (`sandbox::programs`). Whether UEFN is open comes from Windows' process list, never from UEFN.
//!
//! ponytail: Windows only; on Linux and macOS an agent terminal runs as the person's does.

use std::sync::{Arc, LazyLock, Mutex, Weak};

use regex::Regex;

use crate::proc::Table;

pub const CAP_SHARE: f64 = 0.30;
pub const CAP_FLOOR_MB: i64 = 4096;
pub const SHARE_FLOOR_MB: i64 = 1024;
pub const RESERVE_FLOOR_MB: i64 = 4096;
pub const RESERVE_SHARE: f64 = 0.10;
pub const UEFN_HEADROOM_FLOOR_MB: i64 = 4096;
pub const UEFN_HEADROOM_SHARE: f64 = 0.25;
const NEAR_CAP: f64 = 0.95;
const UEFN_PREFIX: &str = "unrealeditorfortnite";
const MB: u64 = 1024 * 1024;

/// Commands that run many workers at once; with UEFN open they run at idle priority.
static HEAVY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(pytest|vitest|build_exes|cargo|npm\s+run\s+build|pnpm\s+(run\s+)?build|yarn\s+build)\b").expect("heavy"));

pub fn is_heavy(command: &str) -> bool {
    HEAVY.is_match(command)
}

pub fn uefn_headroom_mb(uefn_mb: i64) -> i64 {
    if uefn_mb > 0 { UEFN_HEADROOM_FLOOR_MB.max((uefn_mb as f64 * UEFN_HEADROOM_SHARE) as i64) } else { 0 }
}

/// What every agent terminal and sandbox program may commit together; never below 0.
pub fn budget_mb(commit_limit_mb: i64, commit_used_mb: i64, agent_used_mb: i64, ram_mb: i64, uefn_mb: i64) -> i64 {
    let outside = (commit_used_mb - agent_used_mb).max(0);
    let reserve = RESERVE_FLOOR_MB.max((ram_mb as f64 * RESERVE_SHARE) as i64);
    (commit_limit_mb - outside - reserve - uefn_headroom_mb(uefn_mb)).max(0)
}

/// One job's share: an equal split, at least SHARE_FLOOR_MB.
pub fn split_mb(budget: i64, jobs: i64) -> i64 {
    SHARE_FLOOR_MB.max(budget.div_euclid(jobs.max(1)))
}

/// Each job's cap: what it holds plus SHARE_FLOOR_MB (smallest first, while the budget
/// lasts), then what is left split equally; at least SHARE_FLOOR_MB.
pub fn fill_mb(budget: i64, used: &[i64]) -> Vec<i64> {
    let n = used.len() as i64;
    let mut caps = vec![0i64; used.len()];
    let mut left = budget.max(0);
    let mut order: Vec<usize> = (0..used.len()).collect();
    order.sort_by_key(|&i| used[i]); // stable, as Python's sorted
    for (k, &i) in order.iter().enumerate() {
        caps[i] = (used[i].max(0) + SHARE_FLOOR_MB).min(left.div_euclid(n - k as i64));
        left -= caps[i];
    }
    caps.into_iter().map(|cap| SHARE_FLOOR_MB.max(cap + left.div_euclid(n.max(1)))).collect()
}

/// One job's cap when the budget can't be measured.
pub fn memory_cap_mb(total_mb: i64) -> i64 {
    total_mb.min(CAP_FLOOR_MB.max((total_mb as f64 * CAP_SHARE) as i64))
}

/// The terminal's peak memory rose to its cap during this command.
pub fn hit_cap(peak_before_mb: i64, peak_after_mb: i64, cap_mb: i64) -> bool {
    cap_mb > 0 && peak_after_mb > peak_before_mb && peak_after_mb as f64 >= cap_mb as f64 * NEAR_CAP
}

/// `budget_mb, jobs, uefn_mb` of the last split (0 = not measured).
#[derive(Clone, Copy, Default)]
pub struct Split {
    pub budget_mb: i64,
    pub jobs: i64,
    pub uefn_mb: i64,
}

/// UEFN's committed memory in MB, from the process list; 0 when UEFN is not open.
pub fn uefn_mb(procs: &Table) -> i64 {
    let held: Vec<u64> = procs.values().filter(|proc| proc.name.to_lowercase().starts_with(UEFN_PREFIX)).map(|proc| proc.private).collect();
    if held.is_empty() {
        return 0;
    }
    ((held.iter().sum::<u64>() / MB) as i64).max(1)
}

/// [`uefn_mb`] as the terminals read it (a test can say UEFN is open).
pub fn uefn_mb_now(procs: &Table) -> i64 {
    #[cfg(test)]
    {
        let forced = UEFN_FOR_TESTS.load(std::sync::atomic::Ordering::SeqCst);
        if forced >= 0 {
            return forced;
        }
    }
    uefn_mb(procs)
}

/// What `root` and everything it started commit together, in MB.
pub fn tree_mb(procs: &Table, root: i64) -> i64 {
    (crate::proc::tree(procs, root).iter().filter_map(|pid| procs.get(pid)).map(|proc| proc.private).sum::<u64>() / MB) as i64
}

/// A guarded terminal's test or build run with UEFN open goes to idle priority, so UEFN keeps
/// the CPU (Nov 5 2026: pytest on 16 cores and an EXE build ran while UEFN crashed).
pub fn idle_beside_uefn(guarded: bool, command: &str, uefn_mb: i64) -> bool {
    guarded && uefn_mb > 0 && is_heavy(command)
}

pub fn cap_hint(peak_mb: i64, cap_mb: i64, total_mb: i64, split: Split) -> String {
    let gb = |mb: i64| mb as f64 / 1024.0;
    let mut shared = String::new();
    if split.budget_mb != 0 {
        shared = format!(" Agent runs share {:.1} GB across {} terminal(s) and sandbox program(s)", gb(split.budget_mb), split.jobs.max(1));
        shared += &if split.uefn_mb != 0 { format!(", leaving room for UEFN ({:.1} GB).", gb(split.uefn_mb)) } else { ".".to_string() };
    }
    format!(
        "This command reached Ducky's memory cap for an agent terminal ({:.1} GB of {:.1} GB; the PC has {:.0} GB), so Windows refused it more memory.{shared} \
         Do not retry it as is: run less at once (cargo -j 2, pytest -n 2 or without -n, vitest --maxWorkers=2), or test a smaller part (one crate, one test file).",
        gb(peak_mb),
        gb(cap_mb),
        gb(total_mb)
    )
}

/// An agent terminal's job: its shell and everything the shell starts.
pub struct Guard {
    job: sys::Job,
    /// The shell the job was made for: its tree is what the guard holds.
    shell_pid: i64,
}

impl Guard {
    /// The job's memory cap now, in MB (0: none).
    pub fn cap_mb(&self) -> i64 {
        self.job.memory_mb()
    }

    /// The most the job has held at once, in MB.
    pub fn peak_mb(&self) -> i64 {
        self.job.peak_mb()
    }

    /// A new cap while it runs: past it, Windows refuses the job more memory.
    pub fn set_cap(&self, cap_mb: i64) -> bool {
        self.job.set_memory(cap_mb)
    }

    /// Idle priority (a test or build run beside UEFN), or back to below normal.
    pub fn set_idle(&self, idle: bool) -> bool {
        self.job.set_priority(if idle { sys::IDLE } else { sys::BELOW_NORMAL })
    }

    pub fn is_idle(&self) -> bool {
        self.job.priority() == sys::IDLE
    }
}

/// What one terminal's console host may commit. An idle one holds 2 MB, one swallowing a large
/// paste some 100 MB.
pub const CONSOLE_CAP_MB: i64 = 1024;
/// Past this it ran away, and an agent's terminal is closed (`manager`'s `close_runaways`).
pub const CONSOLE_RUNAWAY_MB: i64 = 512;

/// The console host (`conhost.exe`) behind one terminal. It is this process's child, so it sits
/// outside its shell's job and nothing held it (Dec 22 and 24 2026: one grew to 42 GB, one to
/// 29 GB, and the PC ran out of memory). It gets a job of its own, the person's terminals too.
pub struct ConsoleHost {
    pub pid: i64,
    name: String,
    /// Keeps the cap; `None` when Windows refused the job: then only the watch holds it.
    _job: Option<sys::Job>,
}

impl ConsoleHost {
    /// Its cap in MB (0: none).
    #[cfg(test)]
    pub fn cap_mb(&self) -> i64 {
        self._job.as_ref().map_or(0, sys::Job::memory_mb)
    }

    /// What it holds in MB once that is too much, from one look at the processes.
    pub fn runaway_mb(&self, procs: &Table) -> Option<i64> {
        let held = procs.get(&self.pid).filter(|proc| proc.name == self.name).map(|proc| (proc.private / MB) as i64)?;
        (held >= CONSOLE_RUNAWAY_MB).then_some(held)
    }

    /// End it at once: its memory is back whatever the shell still does.
    pub fn end(&self) -> bool {
        crate::proc::terminate(self.pid, &self.name)
    }
}

/// Open a pty with `open` and hold the console host it started. One at a time: every pty of
/// this process opens here, so the host not seen before is this one's. `None` off Windows.
pub fn with_console_host<T>(open: impl FnOnce() -> Result<T, String>) -> Result<(T, Option<ConsoleHost>), String> {
    if !cfg!(windows) {
        return open().map(|opened| (opened, None));
    }
    /// Hosts seen so far: pid and start time (a pid is used again).
    static SEEN: Mutex<Vec<(i64, u64)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let opened = open()?;
    let me = i64::from(std::process::id());
    let hosts: Vec<(i64, u64, String)> = crate::proc::table()
        .into_values()
        .filter(|proc| proc.ppid == me && super::session::is_console_host(&proc.name))
        .map(|proc| (proc.pid, proc.started.to_bits(), proc.name))
        .collect();
    let new = hosts.iter().find(|(pid, started, _)| !seen.contains(&(*pid, *started))).cloned();
    *seen = hosts.into_iter().map(|(pid, started, _)| (pid, started)).collect();
    drop(seen);
    let host = new.map(|(pid, _, name)| {
        let _job = sys::Job::new().filter(|job| job.set_memory(CONSOLE_CAP_MB) && u32::try_from(pid).is_ok_and(|pid| job.adopt_pid(pid)));
        ConsoleHost { pid, name, _job }
    });
    Ok((opened, host))
}

/// The last words of a terminal closed for its console host ([`ConsoleHost::runaway_mb`]).
pub fn runaway_note(held_mb: i64) -> String {
    format!(
        "Ducky closed this terminal: Windows' console program behind it had grown to {held_mb} MB and would have filled the PC's memory. \
         The known cause is a bug in Git Bash: a Windows program printed another terminal's raw codes (a saved terminal log, a test's raw output), then a key was typed. \
         Print such text with `cat -v`, or send it to a file, then open a new terminal."
    )
}

/// Every live agent terminal's guard, for the budget's split.
static LIVE: Mutex<Vec<Weak<Guard>>> = Mutex::new(Vec::new());
/// The last split, for [`cap_hint`].
static LAST: Mutex<Split> = Mutex::new(Split { budget_mb: 0, jobs: 0, uefn_mb: 0 });

fn live() -> Vec<Arc<Guard>> {
    let mut all = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    all.retain(|guard| guard.strong_count() > 0);
    all.iter().filter_map(Weak::upgrade).collect()
}

fn total_mb() -> i64 {
    (crate::proc::memory().0 / MB) as i64
}

/// The budget now: (budget_mb, uefn_mb, what each guard holds); `None` when Windows can't say.
fn measure(live: &[Arc<Guard>], procs: &Table) -> Option<(i64, i64, Vec<i64>)> {
    let (limit, used) = sys::commit_mb();
    if limit == 0 {
        return None;
    }
    let held: Vec<i64> = live.iter().map(|guard| tree_mb(procs, guard.shell_pid)).collect();
    let uefn = uefn_mb_now(procs);
    Some((budget_mb(limit, used, held.iter().sum(), total_mb(), uefn), uefn, held))
}

/// The cap a terminal starting now gets: its share with one more terminal in the split.
fn new_job_cap_mb(procs: &Table) -> i64 {
    #[cfg(test)]
    {
        let forced = CAP_FOR_TESTS.with(std::cell::Cell::get);
        if forced > 0 {
            return forced;
        }
    }
    let live = live();
    match measure(&live, procs) {
        Some((budget, _, _)) => split_mb(budget, live.len() as i64 + 1),
        None => memory_cap_mb(total_mb()),
    }
}

/// An agent terminal's guard: the shell `pid` and what it already started in one job, capped at
/// its share of the budget, below normal priority. `None` off Windows or when Windows refuses:
/// the terminal then runs unguarded, never refused.
pub fn for_agent_shell(pid: u32) -> Option<Arc<Guard>> {
    if pid == 0 {
        return None;
    }
    let procs = crate::proc::table();
    let job = sys::Job::new()?;
    if !job.set_memory(new_job_cap_mb(&procs)) || !job.set_priority(sys::BELOW_NORMAL) || !job.adopt_pid(pid) {
        return None;
    }
    // Git's bash.exe launcher may have started the real bash before the job held it.
    for kid in crate::proc::tree(&procs, i64::from(pid)).into_iter().skip(1) {
        if let Ok(kid) = u32::try_from(kid) {
            job.adopt_pid(kid);
        }
    }
    let guard = Arc::new(Guard { job, shell_pid: i64::from(pid) });
    LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(Arc::downgrade(&guard));
    Some(guard)
}

/// Split the budget across the live agent terminals by what each holds ([`fill_mb`]) and set
/// each one's cap while it runs; nothing waits for memory. The split; `None` when there is no
/// agent terminal or nothing could be measured.
pub fn rebalance() -> Option<Split> {
    let live = live();
    if live.is_empty() {
        return None;
    }
    let procs = crate::proc::recent();
    let (budget, uefn, held) = measure(&live, &procs)?;
    for (guard, cap) in live.iter().zip(fill_mb(budget, &held)) {
        if guard.cap_mb() != cap {
            guard.set_cap(cap);
        }
    }
    let split = Split { budget_mb: budget, jobs: live.len() as i64, uefn_mb: uefn };
    *LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = split;
    Some(split)
}

pub fn last_split() -> Split {
    *LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The words an agent reads when its command ran into the cap: the job's peak rose to the cap
/// since `peak_before_mb`. `None` otherwise.
pub fn watched_hint(guard: &Guard, peak_before_mb: i64) -> Option<String> {
    let (peak, cap) = (guard.peak_mb(), guard.cap_mb());
    hit_cap(peak_before_mb, peak, cap).then(|| cap_hint(peak, cap, total_mb(), last_split()))
}

#[cfg(test)]
pub(crate) static UEFN_FOR_TESTS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

#[cfg(test)]
thread_local! {
    /// A test's cap for the agent terminals it starts on its own thread.
    pub(crate) static CAP_FOR_TESTS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    use std::sync::Mutex;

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

    /// `MEMORYSTATUSEX`.
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: u32, info: *mut c_void, length: u32) -> i32;
        fn QueryInformationJobObject(job: Handle, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
        #[cfg(test)]
        fn IsProcessInJob(process: Handle, job: Handle, result: *mut i32) -> i32;
    }

    #[cfg(test)]
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: Handle) -> i32;
    }

    const LIMIT_PRIORITY_CLASS: u32 = 0x0020;
    /// A program started with `CREATE_BREAKAWAY_FROM_JOB` (detached helpers, installers, release
    /// scripts) may leave the job; without it Windows refuses that start ("Access is denied").
    /// Never the silent form (0x1000): a program that doesn't ask stays under the cap.
    const LIMIT_BREAKAWAY_OK: u32 = 0x0800;
    const LIMIT_JOB_MEMORY: u32 = 0x0200;
    const EXTENDED_LIMIT_INFORMATION: u32 = 9;
    pub const BELOW_NORMAL: u32 = 0x4000;
    pub const IDLE: u32 = 0x0040;
    // PROCESS_TERMINATE | PROCESS_SET_QUOTA: what AssignProcessToJobObject needs.
    const ADOPT_ACCESS: u32 = 0x0001 | 0x0100;
    const MB: usize = 1024 * 1024;

    /// One job. No kill on close: the terminal's own watch ends its shell's tree.
    pub struct Job {
        handle: isize,
        /// A change reads the limits and writes them back: the ticker's cap and a run's
        /// priority must not undo each other.
        change: Mutex<()>,
    }

    impl Job {
        pub fn new() -> Option<Job> {
            // SAFETY: a nameless job with default security; the handle is owned by the `Job`.
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Job { handle: handle as isize, change: Mutex::new(()) };
            job.change(|_| ()).then_some(job)
        }

        fn limits(&self) -> Extended {
            let mut info = Extended::default();
            let size = std::mem::size_of::<Extended>() as u32;
            // SAFETY: `info` is the extended limit struct, `size` its size. A failed query leaves the defaults.
            unsafe { QueryInformationJobObject(self.handle as Handle, EXTENDED_LIMIT_INFORMATION, (&mut info as *mut Extended).cast(), size, std::ptr::null_mut()) };
            info
        }

        fn change(&self, edit: impl FnOnce(&mut Extended)) -> bool {
            let _one = self.change.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut info = self.limits();
            edit(&mut info);
            info.basic.limit_flags |= LIMIT_BREAKAWAY_OK;
            // SAFETY: `info` is the struct the class names, its size passed with it.
            unsafe { SetInformationJobObject(self.handle as Handle, EXTENDED_LIMIT_INFORMATION, (&mut info as *mut Extended).cast(), std::mem::size_of::<Extended>() as u32) != 0 }
        }

        pub fn memory_mb(&self) -> i64 {
            let info = self.limits();
            if info.basic.limit_flags & LIMIT_JOB_MEMORY == 0 { 0 } else { (info.job_memory_limit / MB) as i64 }
        }

        pub fn peak_mb(&self) -> i64 {
            (self.limits().peak_job_memory / MB) as i64
        }

        /// Cap everything in the job together at `memory_mb` (0: no cap), live.
        pub fn set_memory(&self, memory_mb: i64) -> bool {
            self.change(|info| {
                if memory_mb > 0 {
                    info.basic.limit_flags |= LIMIT_JOB_MEMORY;
                    info.job_memory_limit = usize::try_from(memory_mb).unwrap_or(0).saturating_mul(MB);
                } else {
                    info.basic.limit_flags &= !LIMIT_JOB_MEMORY;
                    info.job_memory_limit = 0;
                }
            })
        }

        /// The priority class of everything in the job; 0 when none is set.
        pub fn priority(&self) -> u32 {
            let info = self.limits();
            if info.basic.limit_flags & LIMIT_PRIORITY_CLASS == 0 { 0 } else { info.basic.priority_class }
        }

        pub fn set_priority(&self, class: u32) -> bool {
            self.change(|info| {
                info.basic.limit_flags |= LIMIT_PRIORITY_CLASS;
                info.basic.priority_class = class;
            })
        }

        pub fn adopt_pid(&self, pid: u32) -> bool {
            // SAFETY: a handle opened here and closed here.
            unsafe {
                let process = OpenProcess(ADOPT_ACCESS, 0, pid);
                if process.is_null() {
                    return false;
                }
                let joined = AssignProcessToJobObject(self.handle as Handle, process) != 0;
                CloseHandle(process);
                joined
            }
        }

        #[cfg(test)]
        pub fn breakaway_ok(&self) -> bool {
            self.limits().basic.limit_flags & LIMIT_BREAKAWAY_OK != 0
        }

        /// Whether `pid` is in this job; `None` when it can't be asked.
        #[cfg(test)]
        pub fn holds(&self, pid: u32) -> Option<bool> {
            // SAFETY: a handle opened here and closed here; `result` outlives the call.
            unsafe {
                let process = OpenProcess(0x1000, 0, pid); // PROCESS_QUERY_LIMITED_INFORMATION
                if process.is_null() {
                    return None;
                }
                let mut result = 0;
                let asked = IsProcessInJob(process, self.handle as Handle, &mut result) != 0;
                CloseHandle(process);
                asked.then_some(result != 0)
            }
        }
    }

    /// Let a process started suspended run.
    #[cfg(test)]
    pub fn resume(pid: u32) -> bool {
        // SAFETY: a handle opened here and closed here.
        unsafe {
            let process = OpenProcess(0x0800, 0, pid); // PROCESS_SUSPEND_RESUME
            if process.is_null() {
                return false;
            }
            let resumed = NtResumeProcess(process) >= 0;
            CloseHandle(process);
            resumed
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closed once, here.
            unsafe { CloseHandle(self.handle as Handle) };
        }
    }

    /// (Windows' commit limit = RAM + page file, commit in use), in MB; (0, 0) when it can't say.
    pub fn commit_mb() -> (i64, i64) {
        let mut status = MemoryStatus { length: std::mem::size_of::<MemoryStatus>() as u32, ..MemoryStatus::default() };
        // SAFETY: `status` says its own length.
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
            return (0, 0);
        }
        let limit = (status.total_page_file / MB as u64) as i64;
        (limit, limit - (status.avail_page_file / MB as u64) as i64)
    }

    #[cfg(test)]
    #[test]
    fn the_limit_structs_have_windows_size() {
        assert_eq!(std::mem::size_of::<Extended>(), 144);
        assert_eq!(std::mem::size_of::<MemoryStatus>(), 64);
    }
}

/// Off Windows no job: [`for_agent_shell`] answers `None`.
#[cfg(not(windows))]
mod sys {
    pub const BELOW_NORMAL: u32 = 1;
    pub const IDLE: u32 = 2;

    pub struct Job;

    impl Job {
        pub fn new() -> Option<Job> {
            None
        }
        pub fn memory_mb(&self) -> i64 {
            0
        }
        pub fn peak_mb(&self) -> i64 {
            0
        }
        pub fn set_memory(&self, _memory_mb: i64) -> bool {
            false
        }
        pub fn priority(&self) -> u32 {
            0
        }
        pub fn set_priority(&self, _class: u32) -> bool {
            false
        }
        pub fn adopt_pid(&self, _pid: u32) -> bool {
            false
        }
    }

    pub fn commit_mb() -> (i64, i64) {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_leaves_a_reserve_and_room_for_uefn() {
        assert_eq!(budget_mb(40_000, 20_000, 5_000, 32_768, 0), 40_000 - 15_000 - 4096);
        assert_eq!(budget_mb(40_000, 20_000, 5_000, 65_536, 12_000), 40_000 - 15_000 - 6553 - 4096);
        assert_eq!(budget_mb(40_000, 20_000, 0, 32_768, 20_000), 40_000 - 20_000 - 4096 - 5000);
        assert_eq!(budget_mb(1_000, 20_000, 0, 16_384, 0), 0);
        assert_eq!(uefn_headroom_mb(0), 0);
    }

    #[test]
    fn idle_jobs_keep_little_and_a_busy_one_gets_the_rest() {
        assert_eq!(split_mb(8000, 4), 2000);
        assert_eq!(split_mb(1000, 4), SHARE_FLOOR_MB);
        assert_eq!(split_mb(8000, 0), 8000);
        // Eight idle shells and one big test run (Nov 6 2026).
        let used = [10, 10, 10, 10, 10, 10, 10, 6000];
        let caps = fill_mb(20_000, &used);
        assert!(caps[..7].iter().all(|cap| *cap < 2000), "{caps:?}");
        assert!(caps[7] > 7000 && caps.iter().sum::<i64>() <= 20_000 + 8, "{caps:?}");
        assert_eq!(fill_mb(0, &[5, 5]), [SHARE_FLOOR_MB, SHARE_FLOOR_MB]);
        assert!(fill_mb(100, &[]).is_empty());
    }

    #[test]
    fn heavy_runs_and_the_cap_are_told() {
        assert!(is_heavy("py -3 -m pytest -q") && is_heavy("CARGO build") && is_heavy("pnpm build") && !is_heavy("git status"));
        assert_eq!(memory_cap_mb(16_384), 4915);
        assert_eq!(memory_cap_mb(8_192), 4096);
        assert_eq!(memory_cap_mb(2_048), 2048);
        assert!(hit_cap(100, 3900, 4096) && !hit_cap(3900, 3900, 4096) && !hit_cap(100, 3000, 4096) && !hit_cap(0, 5000, 0));
        let hint = cap_hint(4000, 4096, 16_384, Split { budget_mb: 10_240, jobs: 3, uefn_mb: 8192 });
        assert!(hint.starts_with("This command reached Ducky's memory cap for an agent terminal (3.9 GB of 4.0 GB; the PC has 16 GB)"), "{hint}");
        assert!(hint.contains(" Agent runs share 10.0 GB across 3 terminal(s) and sandbox program(s), leaving room for UEFN (8.0 GB). Do not retry"));
        assert!(!cap_hint(1, 2, 3, Split::default()).contains("Agent runs share"));
    }

    fn named(rows: &[(i64, i64, &str, u64)]) -> Table {
        rows.iter().map(|&(pid, ppid, name, mb)| (pid, crate::proc::Proc { pid, ppid, name: name.into(), private: mb * MB, ..Default::default() })).collect()
    }

    #[test]
    fn uefn_is_open_only_when_the_process_list_shows_it() {
        let open = named(&[(1, 0, "explorer.exe", 100), (2, 1, "UnrealEditorFortnite-Win64-Shipping.exe", 8000), (3, 2, "UnrealEditorFortnite-Win64-Shipping.exe", 192)]);
        assert_eq!(uefn_mb(&open), 8192);
        assert_eq!(uefn_mb(&named(&[(1, 0, "explorer.exe", 100)])), 0);
        // Just started, nothing committed yet: still open.
        assert_eq!(uefn_mb(&named(&[(2, 1, "unrealeditorfortnite.exe", 0)])), 1);
        // A shell's tree: itself and what it started, not its parent.
        let tree = named(&[(1, 0, "ducky.exe", 500), (10, 1, "bash.exe", 10), (11, 10, "cargo.exe", 90), (12, 11, "rustc.exe", 900)]);
        assert_eq!(tree_mb(&tree, 10), 1000);
    }

    #[test]
    fn a_test_or_build_run_goes_idle_only_beside_uefn_in_an_agent_terminal() {
        assert!(idle_beside_uefn(true, "cargo test -p ducky-backend", 8000));
        assert!(!idle_beside_uefn(true, "cargo test -p ducky-backend", 0), "UEFN closed");
        assert!(!idle_beside_uefn(false, "cargo test -p ducky-backend", 8000), "the person's terminal");
        assert!(!idle_beside_uefn(true, "git status", 8000), "not a test or build run");
    }

    #[cfg(windows)]
    #[test]
    fn an_agent_shells_job_holds_its_cap_and_switches_priority() {
        let mut child = std::process::Command::new("cmd").args(["/c", "ping -n 30 127.0.0.1 >NUL"]).spawn().expect("cmd");
        CAP_FOR_TESTS.with(|cap| cap.set(512));
        let guard = for_agent_shell(child.id()).expect("a guard");
        CAP_FOR_TESTS.with(|cap| cap.set(0));
        assert_eq!(guard.cap_mb(), 512);
        assert_eq!(guard.job.priority(), sys::BELOW_NORMAL);
        assert!(guard.set_idle(true) && guard.is_idle());
        assert_eq!(guard.cap_mb(), 512, "a priority change keeps the cap");
        assert!(guard.set_idle(false) && !guard.is_idle());
        assert!(guard.set_cap(1024) && guard.cap_mb() == 1024);
        assert!(live().iter().any(|live| Arc::ptr_eq(live, &guard)), "the budget's split sees it");
        let _ = child.kill();
        let _ = child.wait();
        drop(guard);
        // A test running beside this one may be sharing out the budget and hold it a moment longer.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live().iter().any(|live| live.shell_pid == i64::from(child.id())) {
            assert!(std::time::Instant::now() < until, "gone with its terminal");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Run inside the job: starts `ping` twice, with and without `CREATE_BREAKAWAY_FROM_JOB`,
    /// and prints each child's pid (or `error <code>` when Windows refused the start).
    #[cfg(windows)]
    const SPAWN_TWO: &str = r#"Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Spawn {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct SI { public int cb; public IntPtr reserved, desktop, title; public int x, y, xs, ys, xc, yc, fill, flags; public short show, reserved2; public IntPtr reserved3, input, output, error; }
    [StructLayout(LayoutKind.Sequential)]
    public struct PI { public IntPtr process, thread; public int pid, tid; }
    [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcessW(string app, string line, IntPtr pa, IntPtr ta, bool inherit, int flags, IntPtr env, string dir, ref SI si, out PI pi);
    public static string Run(int flags) {
        var si = new SI(); si.cb = Marshal.SizeOf(si); PI pi;
        if (!CreateProcessW(null, "ping -n 30 127.0.0.1", IntPtr.Zero, IntPtr.Zero, false, flags | 0x08000000, IntPtr.Zero, null, ref si, out pi)) { return "error " + Marshal.GetLastWin32Error(); }
        return pi.pid.ToString();
    }
}
'@
[Spawn]::Run(0x01000000)
[Spawn]::Run(0)
"#;

    #[cfg(windows)]
    #[test]
    fn a_program_that_asks_to_leave_an_agents_job_may_and_one_that_does_not_stays() {
        use std::io::{BufRead, BufReader};
        use std::os::windows::process::CommandExt;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let job = sys::Job::new().expect("a job");
        assert!(job.breakaway_ok(), "set when the job is made");
        assert!(job.set_memory(512) && job.set_priority(sys::BELOW_NORMAL));
        assert!(job.breakaway_ok(), "kept through a cap and a priority change");
        // In the job before it runs a line, as an agent's shell is.
        let mut shell = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", SPAWN_TWO])
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("powershell");
        assert!(job.adopt_pid(shell.id()) && sys::resume(shell.id()));
        let lines: Vec<String> = BufReader::new(shell.stdout.take().unwrap()).lines().map_while(Result::ok).filter(|line| !line.trim().is_empty()).take(2).collect();
        let pid = |line: &String| line.trim().parse::<u32>().unwrap_or_else(|_| panic!("{lines:?}"));
        let (left, stayed) = (pid(&lines[0]), pid(&lines[1]));
        assert_eq!(job.holds(left), Some(false), "it asked to leave the job, and did");
        assert_eq!(job.holds(stayed), Some(true), "it did not ask: it stays under the cap");
        for kid in [left, stayed] {
            crate::proc::terminate(i64::from(kid), "PING.EXE");
        }
        let _ = shell.kill();
        let _ = shell.wait();
    }
}
