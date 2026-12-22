//! Budget enforcement cases (S9.15 and S9.20): caps per row, service attribution, the
//! low-priority fallback where the OS can't hold a cap, shutdown and retained history.
//!
//! Mounted as the `caps` module (`#[path = "walls_live/resources.rs"] mod caps;` in
//! `walls_live.rs`), so the step filters find the live cases:
//!
//! | step | filters | cases |
//! |---|---|---|
//! | S9.15 | `caps::container_`, `caps::budget_` | [`LIVE_CASES`] with those prefixes |
//! | S9.20 | `caps::watchdog_`, `caps::apps_`, `caps::cost_` | [`LIVE_CASES`] with those prefixes |
//!
//! Every scenario is written once against [`Budgets`] and returns `Err(why)` on a wrong
//! outcome. The plain `cargo test` runs each one on [`Model`] (a fixture) and on a broken
//! model that must make it fail; the `#[ignore]` live cases run it on the product through
//! [`product`], which the budgets owners (S6.13, S6.14, S8.31, S8.32) connect.
//!
//! The connection-loop cases (S9.29) live in [`net`]: filter `sockets`
//! (`cargo test -p backend --test walls_live -- --ignored sockets`).
//!
//! [`link`] connects both seams to the real backend: `Ducky-Backend --port 0` in the case's
//! own root, the agents' `sandbox_*` tools over `/mcp` and the panel methods over
//! `/__panel_api`. Each seam method makes the one call [`link::CALLS`] names; a call the
//! product doesn't have (unknown tool, `unsupported`) fails the case as `Broken: <name>`.

use super::support::{self, ChildGuard, DataRoot, ANY_HOST};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- the seam

/// The three budgets (decision 2026-12-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    Containers,
    Clusters,
    Apps,
}

/// One row: memory in MB and cores. `0, 0` asks for automatic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap {
    pub memory_mb: u64,
    pub cores: u32,
}

/// Who holds a pool's cap on this PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// Job object, cgroup, VM limits: the OS stops what goes over.
    Os,
    /// Ducky's watchdog: lowers priority, then stops (S6.14, S8.31).
    Watchdog,
}

pub type JobId = u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Running,
    Stopped(String),
}

/// One job a case starts: it reserves `want_mb` and actually uses `load_mb` and `threads`.
#[derive(Debug, Clone)]
pub struct JobSpec {
    pub pool: Pool,
    pub service: String,
    pub want_mb: u64,
    pub load_mb: u64,
    pub threads: u32,
}

impl JobSpec {
    pub fn new(pool: Pool, service: &str, want_mb: u64, load_mb: u64, threads: u32) -> Self {
        Self { pool, service: service.into(), want_mb, load_mb, threads }
    }
    /// The real load for a product adapter: this test binary's [`hog_child`] in `root`.
    pub fn command(&self, root: &DataRoot) -> Command {
        let mut cmd = root.command(std::env::current_exe().expect("test binary"));
        cmd.args(["--ignored", "--exact", &hog_name()])
            .env("WALLS_LIVE_HOG_MB", self.load_mb.to_string())
            .env("WALLS_LIVE_HOG_THREADS", self.threads.to_string());
        cmd
    }
}

/// One line of history: it outlives the job and the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub job: JobId,
    pub service: String,
    /// `start`, `lowered`, `stopped`, `shutdown`.
    pub kind: String,
    pub reason: String,
}

/// What the cases need from the budgets. Product adapter: [`product`].
pub trait Budgets {
    /// This PC's memory (MB) and hardware threads, as the budgets see them.
    fn pc(&self) -> (u64, u32);
    /// `None`: this PC can't hold the pool at all (no container engine): the case skips.
    fn hold(&self, pool: Pool) -> Option<Hold>;
    fn cap(&self, pool: Pool) -> Cap;
    fn set(&mut self, pool: Pool, cap: Cap) -> Result<(), String>;
    /// What a row may be set to (the product's own range for the containers row).
    fn settable(&self) -> Settable {
        Settable { gb: (0, 64), cores: (0, 64) }
    }
    /// Containers can run now: an engine that was asleep is awake once this returns.
    fn awake(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// Refused with the reason and the fix when the pool has no room.
    fn start(&mut self, job: &JobSpec, root: &DataRoot) -> Result<JobId, String>;
    fn outcome(&self, job: JobId) -> Outcome;
    fn priority_lowered(&self, job: JobId) -> bool;
    fn stop(&mut self, job: JobId) -> Result<(), String>;
    /// Memory in MB per service name, running jobs only.
    fn usage_by_service(&self) -> Vec<(String, u64)>;
    /// Stops every job this session started; returns them.
    fn shutdown(&mut self) -> Vec<JobId>;
    /// Every event, including earlier sessions on the same data root.
    fn history(&self) -> Vec<Event>;
    /// Ends the job's process behind Ducky's back (a crash): its share must come free.
    fn kill_outside(&mut self, job: JobId) -> Result<(), String>;
    /// How long enforcement may take; [`wait_until`] fails after it.
    fn deadline(&self) -> Duration {
        Duration::from_secs(20)
    }
    /// One enforcement step (the fixture's clock); the product runs on its own.
    fn tick(&mut self) {
        std::thread::sleep(Duration::from_millis(200));
    }
    /// Watches the budgets for `for_` with nobody asking for numbers (no panel, no
    /// `sandbox_stats`) and reports what measuring cost.
    fn observe(&mut self, for_: Duration) -> Result<Observed, String>;
}

/// What measuring cost over one [`Budgets::observe`] window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    /// Container-engine (`podman`) processes started, per whole minute of the window.
    pub engine_starts_per_minute: Vec<u32>,
    /// Engine calls of any kind (process starts and API requests).
    pub engine_calls: u32,
    /// Sampling ticks the budgets ran.
    pub ticks: u32,
    /// CPU time the backend process used in the window.
    pub backend_cpu: Duration,
}

/// Opens the budgets for one data root (reopening = a new session, same history).
pub type Open<'a> = &'a dyn Fn(&DataRoot) -> Result<Box<dyn Budgets>, String>;

/// The product's budgets for `root`: a real `Ducky-Backend` in it ([`link`]).
pub fn product(root: &DataRoot) -> Result<Box<dyn Budgets>, String> {
    link::budgets(root)
}

// ---------------------------------------------------------------- the spec helpers

/// Automatic: a quarter of memory clamped to 2-8 GB and half the threads; clusters
/// 4 GB and 2 cores (decision 2026-12-12).
pub fn expected_automatic(pool: Pool, ram_mb: u64, threads: u32) -> Cap {
    match pool {
        Pool::Clusters => Cap { memory_mb: 4096, cores: 2 },
        _ => Cap { memory_mb: (ram_mb / 4).clamp(2048, 8192), cores: (threads / 2).max(1) },
    }
}

/// The range a budget row's fields may be set to, lowest and highest, as the product's
/// settings schema states it (0 is "automatic").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settable {
    pub gb: (u64, u64),
    pub cores: (u64, u64),
}

/// A value in `lo..=hi` that is not `automatic`: the one below it, else the one above. Never
/// 0 (that means automatic). `None`: the range holds no other value.
pub fn pick(lo: u64, hi: u64, automatic: u64) -> Option<u64> {
    let lo = lo.max(1);
    if hi < lo {
        return None;
    }
    if !(lo..=hi).contains(&automatic) {
        return Some(automatic.clamp(lo, hi));
    }
    if automatic > lo {
        Some(automatic - 1)
    } else if automatic < hi {
        Some(automatic + 1)
    } else {
        None
    }
}

/// A containers row this machine accepts and that differs from its automatic one in both
/// fields: whole GB up to the PC's memory, cores up to its threads, both inside `range`.
pub fn row_to_set(range: Settable, (pc_mb, threads): (u64, u32), automatic: Cap) -> Result<Cap, String> {
    let numbers = || format!("{pc_mb} MB and {threads} threads, automatic {automatic:?}, settable {range:?}");
    let gb = pick(range.gb.0, range.gb.1.min(pc_mb / 1024), automatic.memory_mb / 1024).ok_or_else(|| format!("no memory budget but the automatic one fits this machine ({})", numbers()))?;
    let cores = pick(range.cores.0, range.cores.1.min(u64::from(threads)), u64::from(automatic.cores))
        .ok_or_else(|| format!("no core budget but the automatic one fits this machine ({})", numbers()))?;
    Ok(Cap { memory_mb: gb * 1024, cores: cores as u32 })
}

/// Polls `ok` until it holds or [`Budgets::deadline`] passes.
pub fn wait_until(b: &mut dyn Budgets, what: &str, ok: impl Fn(&dyn Budgets) -> bool) -> Result<(), String> {
    let (start, deadline) = (Instant::now(), b.deadline());
    loop {
        if ok(&*b) {
            return Ok(());
        }
        if start.elapsed() > deadline {
            return Err(format!("timed out after {deadline:?} waiting for {what}"));
        }
        b.tick();
    }
}

fn stopped(b: &dyn Budgets, job: JobId) -> bool {
    matches!(b.outcome(job), Outcome::Stopped(_))
}

fn check(cond: bool, why: impl FnOnce() -> String) -> Result<(), String> {
    if cond { Ok(()) } else { Err(why()) }
}

// ---------------------------------------------------------------- scenarios

type Scenario = fn(&mut dyn Budgets, &DataRoot, Open) -> Result<(), String>;

/// Every row at 0 reads back as the automatic size for this PC.
fn budget_automatic(b: &mut dyn Budgets, _: &DataRoot, _: Open) -> Result<(), String> {
    let (ram, threads) = b.pc();
    for pool in [Pool::Containers, Pool::Clusters, Pool::Apps] {
        b.set(pool, Cap { memory_mb: 0, cores: 0 })?;
        let (got, want) = (b.cap(pool), expected_automatic(pool, ram, threads));
        check(got == want, || format!("{pool:?} automatic on {ram} MB/{threads} threads is {got:?}, expected {want:?}"))?;
    }
    Ok(())
}

/// One row changes alone; an out-of-range row is refused and leaves the row as it was.
fn budget_per_row(b: &mut dyn Budgets, _: &DataRoot, _: Open) -> Result<(), String> {
    for pool in [Pool::Containers, Pool::Clusters, Pool::Apps] {
        b.set(pool, Cap { memory_mb: 0, cores: 0 })?;
    }
    let (apps, clusters) = (b.cap(Pool::Apps), b.cap(Pool::Clusters));
    // A row this machine accepts and that is not its automatic one: fixed numbers are the
    // automatic row on some PCs and more than others have.
    let range = b.settable();
    let row = match row_to_set(range, b.pc(), b.cap(Pool::Containers)) {
        Ok(row) => row,
        Err(why) => {
            crate::can::unsupported("caps::budget_one_row_changes_alone", &why);
            return Ok(());
        }
    };
    // `set` checks the call's own answer; the row is then read back.
    b.set(Pool::Containers, row).map_err(|why| format!("setting the containers row to {row:?}: {why}"))?;
    check(b.cap(Pool::Containers) == row, || format!("containers row reads {:?}, set {row:?} (the set call answered ok)", b.cap(Pool::Containers)))?;
    check(b.cap(Pool::Apps) == apps && b.cap(Pool::Clusters) == clusters, || "changing one row moved another".into())?;
    let over = range.cores.1 as u32 + 1;
    let refused = b.set(Pool::Containers, Cap { memory_mb: row.memory_mb, cores: over });
    check(refused.is_err(), || format!("{over} cores was accepted (the range ends at {})", range.cores.1))?;
    check(b.cap(Pool::Containers) == row, || "a refused change still changed the row".into())
}

/// Only the over-budget job stops, within the deadline, with a memory reason.
fn over_cap_stops_alone(pool: Pool, b: &mut dyn Budgets, root: &DataRoot) -> Result<(), String> {
    b.set(pool, Cap { memory_mb: 1024, cores: 2 })?;
    let calm = b.start(&JobSpec::new(pool, "calm", 256, 64, 1), root)?;
    let hog_mb = if pool == Pool::Containers { 1280 } else { 768 };
    let hog = match b.start(&JobSpec::new(pool, "hog", 256, hog_mb, 1), root) {
        Ok(id) => id,
        Err(reason) if reason.to_lowercase().contains("memory") => {
            check(b.outcome(calm) == Outcome::Running, || format!("the job within budget stopped too: {:?}", b.outcome(calm)))?;
            return Ok(());
        }
        Err(reason) => return Err(reason),
    };
    wait_until(b, "the over-budget job to stop", |b| stopped(b, hog))?;
    let Outcome::Stopped(reason) = b.outcome(hog) else { unreachable!() };
    check(reason.to_lowercase().contains("memory"), || format!("stop reason names no memory cap: {reason:?}"))?;
    check(b.outcome(calm) == Outcome::Running, || format!("the job within budget stopped too: {:?}", b.outcome(calm)))?;
    let h = b.history();
    check(h.iter().any(|e| e.job == hog && e.kind == "stopped" && e.service == "hog"), || format!("no stop event for hog: {h:?}"))
}

fn check_container_over_cap_stops_alone(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    over_cap_stops_alone(Pool::Containers, b, root)
}
fn check_apps_over_cap_stops_alone(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    over_cap_stops_alone(Pool::Apps, b, root)
}

/// A start past the budget is refused with the fix; it fits once room is freed.
fn check_container_full_budget_refuses_start(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    b.set(Pool::Containers, Cap { memory_mb: 512, cores: 2 })?;
    let first = b.start(&JobSpec::new(Pool::Containers, "first", 400, 384, 1), root)?;
    let second = JobSpec::new(Pool::Containers, "second", 400, 384, 1);
    match b.start(&second, root) {
        Ok(id) => return Err(format!("job {id} started past a full 512 MB budget")),
        Err(why) => check(why.contains("budget") && (why.contains("Settings") || why.contains("sandbox_set_budget")), || format!("refusal names no fix: {why:?}"))?,
    }
    b.stop(first)?;
    wait_until(b, "the stopped job's share to come free", |b| stopped(b, first))?;
    b.start(&second, root).map(drop).map_err(|why| format!("room was freed and the start is still refused: {why}"))
}

/// A job that dies outside Ducky gives its share back (no stale reservation).
fn check_budget_stale_share_released(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    b.set(Pool::Containers, Cap { memory_mb: 512, cores: 2 })?;
    let gone = b.start(&JobSpec::new(Pool::Containers, "crashes", 400, 64, 1), root)?;
    b.kill_outside(gone)?;
    wait_until(b, "the crashed job to show as stopped", |b| stopped(b, gone))?;
    let next = JobSpec::new(Pool::Containers, "after", 400, 64, 1);
    let started = Instant::now();
    loop {
        match b.start(&next, root) {
            Ok(_) => return Ok(()),
            Err(why) if started.elapsed() > b.deadline() => return Err(format!("stale share never released: {why}")),
            Err(_) => b.tick(),
        }
    }
}

/// Usage is counted per service, under the names the jobs were started with.
fn check_watchdog_service_attribution(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    b.set(Pool::Apps, Cap { memory_mb: 2048, cores: 4 })?;
    for (service, load) in [("web", 256), ("web", 256), ("db", 64)] {
        b.start(&JobSpec::new(Pool::Apps, service, 512, load, 1), root)?;
    }
    wait_until(b, "usage for web and db", |b| {
        let u = b.usage_by_service();
        let of = |name: &str| u.iter().filter(|(s, _)| s == name).map(|(_, mb)| *mb).sum::<u64>();
        of("web") > of("db") && of("db") > 0
    })?;
    let u = b.usage_by_service();
    check(u.iter().all(|(s, _)| s == "web" || s == "db"), || format!("usage under a name no job used: {u:?}"))
}

/// Where the watchdog holds the cap: an over-CPU job is lowered, not stopped, and its
/// neighbour is left alone.
fn check_watchdog_low_priority_fallback(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    if b.hold(Pool::Apps) != Some(Hold::Watchdog) {
        eprintln!("walls-live: skipped, this PC holds the apps cap in the OS; the watchdog fallback is unused here");
        return Ok(());
    }
    b.set(Pool::Apps, Cap { memory_mb: 2048, cores: 1 })?;
    let quiet = b.start(&JobSpec::new(Pool::Apps, "quiet", 256, 32, 1), root)?;
    let busy = b.start(&JobSpec::new(Pool::Apps, "busy", 256, 32, 4), root)?;
    wait_until(b, "the busy job's priority to drop", |b| b.priority_lowered(busy))?;
    check(b.outcome(busy) == Outcome::Running, || format!("CPU over the cap stopped the job: {:?}", b.outcome(busy)))?;
    check(!b.priority_lowered(quiet), || "the quiet job was lowered too".into())?;
    let h = b.history();
    check(h.iter().any(|e| e.job == busy && e.kind == "lowered"), || format!("no lowered event: {h:?}"))
}

/// Shutdown stops every job this session started, in time, and nothing else.
fn check_watchdog_shutdown_owned_only(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    let mut stranger = ChildGuard::spawn(&mut JobSpec::new(Pool::Apps, "stranger", 0, 1, 1).command(root)).map_err(|e| e.to_string())?;
    let a = b.start(&JobSpec::new(Pool::Apps, "a", 128, 16, 1), root)?;
    let c = b.start(&JobSpec::new(Pool::Containers, "c", 128, 16, 1), root)?;
    let started = Instant::now();
    let mut ids = b.shutdown();
    ids.sort();
    check(ids == [a, c], || format!("shutdown reported {ids:?}, started {a} and {c}"))?;
    wait_until(b, "both jobs to stop after shutdown", |b| stopped(b, a) && stopped(b, c))?;
    check(started.elapsed() <= b.deadline(), || format!("shutdown took {:?}", started.elapsed()))?;
    check(matches!(stranger.0.try_wait(), Ok(None)), || "shutdown stopped a process it never started".into())
}

/// The history keeps start and stop with service and reason, across a new session.
fn check_watchdog_history_retained(b: &mut dyn Budgets, root: &DataRoot, open: Open) -> Result<(), String> {
    b.set(Pool::Apps, Cap { memory_mb: 1024, cores: 2 })?;
    let hog = b.start(&JobSpec::new(Pool::Apps, "kept", 128, 512, 1), root)?;
    wait_until(b, "the over-budget job to stop", |b| stopped(b, hog))?;
    b.shutdown();
    let again = open(root)?;
    let h = again.history();
    let kinds: Vec<&str> = h.iter().filter(|e| e.job == hog && e.service == "kept").map(|e| e.kind.as_str()).collect();
    check(kinds.contains(&"start") && kinds.contains(&"stopped"), || format!("a new session lost the history: {h:?}"))?;
    check(h.iter().any(|e| e.job == hog && e.kind == "stopped" && !e.reason.is_empty()), || "the stop event has no reason".into())
}

/// Two minutes with one stack and one walled app running: at most one engine process
/// a minute and under 1% of one core for the backend (S9.20 point 5).
fn check_cost_measuring_is_almost_free(b: &mut dyn Budgets, root: &DataRoot, _: Open) -> Result<(), String> {
    b.start(&JobSpec::new(Pool::Containers, "stack", 256, 32, 1), root)?;
    b.start(&JobSpec::new(Pool::Apps, "app", 256, 32, 1), root)?;
    let window = Duration::from_secs(120);
    let seen = b.observe(window)?;
    let share = seen.backend_cpu.as_secs_f64() / window.as_secs_f64() * 100.0;
    eprintln!("walls-live: cost {:?} podman starts per minute, {} engine calls, {} ticks, {share:.2}% of a core", seen.engine_starts_per_minute, seen.engine_calls, seen.ticks);
    check(seen.engine_starts_per_minute.len() >= 2, || format!("the window covered {} whole minutes, not 2", seen.engine_starts_per_minute.len()))?;
    check(seen.engine_starts_per_minute.iter().all(|&n| n <= 1), || format!("more than one podman start in a minute: {:?}", seen.engine_starts_per_minute))?;
    check(seen.ticks >= 1, || "no sampling tick with programs running: nothing was measured".into())?;
    check(share < 1.0, || format!("the backend used {share:.2}% of a core while measuring"))
}

/// Two minutes with nothing sandboxed running: no sampling tick and no engine call.
fn check_cost_nothing_running_means_no_tick(b: &mut dyn Budgets, _: &DataRoot, _: Open) -> Result<(), String> {
    let seen = b.observe(Duration::from_secs(120))?;
    eprintln!("walls-live: idle {} ticks, {} engine calls", seen.ticks, seen.engine_calls);
    check(seen.ticks == 0 && seen.engine_calls == 0 && seen.engine_starts_per_minute.iter().all(|&n| n == 0), || format!("idle, yet measuring ran: {seen:?}"))
}

/// Live case names, in module order; the filters' nonzero-match check reads this.
pub const LIVE_CASES: &[&str] = &[
    "budget_automatic_rows",
    "budget_one_row_changes_alone",
    "budget_stale_share_released",
    "container_over_cap_stops_alone",
    "container_full_budget_refuses_start",
    "apps_over_cap_stops_alone",
    "watchdog_service_attribution",
    "watchdog_low_priority_fallback",
    "watchdog_shutdown_owned_only",
    "watchdog_history_retained",
    "cost_measuring_is_almost_free",
    "cost_nothing_running_means_no_tick",
];

// ---------------------------------------------------------------- live cases

/// Container cases on the set-up VM's data folder share its one containers budget (a
/// setting of that folder) and its one VM. Side by side they overwrote each other's budget
/// (1.0 GB, then 0.5 GB 220 ms later), and one case's 1280 MB job, unlimited at caps level
/// `watched`, starved the 2 GiB, 1-CPU VM: the other case's `sandbox_stop` had no answer for
/// over 120 s (macOS vm-x64-guests, Dec 2026), where it takes 3 s alone. One at a time.
static SHARED_VM_CASE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One live case: own data root, the product, skips for pools this PC can't hold, and
/// a shutdown on the way out (also when the scenario fails).
fn live(name: &str, pools: &[Pool], scenario: Scenario) {
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let root = DataRoot::new(name).expect("data root");
    // A case about containers alone has the VM as its subject: without native walls it runs
    // against the VM that was set up, or says why it cannot run here. With native walls it
    // needs that VM just the same: a fresh root has none, and setting one up outlasts the case.
    let mut shared = false;
    // Declared before the session: given back after its shutdown and budget reset.
    let mut _one_at_a_time = None;
    // On the set-up VM beside other cases, never beside one about its lifecycle.
    let _vm = pools.contains(&Pool::Containers).then(crate::guests::shared);
    if pools == [Pool::Containers] {
        let Some(placed) = crate::can::place_vm_case(&format!("caps::{name}"), &root) else { return };
        match container_case_data(placed, crate::can::vm_data()) {
            Some(data) => {
                _one_at_a_time = Some(SHARED_VM_CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                eprintln!("walls-live: caps::{name}: running against the Linux VM set up in {}", data.display());
                link::use_data(&root, &data).unwrap_or_else(|why| panic!("{name}: {why}"));
                shared = true;
            }
            None => eprintln!("walls-live: caps::{name}: WALLS_LIVE_DATA names no data folder with a Linux VM; the case runs in its own root, where it finds none"),
        }
    }
    let mut session = Session(product(&root).unwrap_or_else(|why| panic!("{name}: {why}")), shared);
    for &pool in pools {
        match session.0.hold(pool) {
            Some(_) => {}
            None if pool == Pool::Apps => panic!("{name}: nothing holds the apps budget on this PC (no PC without limits)"),
            None => return eprintln!("walls-live: skipped, this PC can't hold the {pool:?} budget"),
        }
    }
    // A job started on a sleeping VM answers at once and runs when the VM is up: minutes later on
    // a slow Mac, past the whole time the watchdog gets to act.
    if pools.contains(&Pool::Containers) {
        session.0.awake().unwrap_or_else(|why| panic!("{name}: {why}"));
    }
    scenario(&mut *session.0, &root, &product).unwrap_or_else(|why| panic!("{name}: {why}"));
}

/// The data folder a container case's backend uses, `None` for its own root: where the case
/// was `placed` (no native walls), else the `set_up` VM's folder when one is named.
fn container_case_data(placed: Option<PathBuf>, set_up: Option<PathBuf>) -> Option<PathBuf> {
    placed.or(set_up)
}

/// Shuts the budgets down when dropped, so a failing case leaves no job behind. `1`: the
/// case ran in a data folder other cases use too, so its containers row goes back to automatic.
struct Session(Box<dyn Budgets>, bool);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.shutdown();
        if self.1 {
            if let Err(why) = self.0.set(Pool::Containers, Cap { memory_mb: 0, cores: 0 }) {
                eprintln!("walls-live: the shared data folder's containers budget was not set back to automatic: {why}");
            }
        }
    }
}

macro_rules! live_cases {
    ($($name:ident: [$($pool:ident),*] => $scenario:ident;)*) => {$(
        #[test]
        #[ignore]
        fn $name() {
            crate::known::guard(concat!("caps::", stringify!($name)), || live(stringify!($name), &[$(Pool::$pool),*], $scenario));
        }
    )*};
}

live_cases! {
    budget_automatic_rows: [] => budget_automatic;
    budget_one_row_changes_alone: [] => budget_per_row;
    budget_stale_share_released: [Containers] => check_budget_stale_share_released;
    container_over_cap_stops_alone: [Containers] => check_container_over_cap_stops_alone;
    container_full_budget_refuses_start: [Containers] => check_container_full_budget_refuses_start;
    apps_over_cap_stops_alone: [Apps] => check_apps_over_cap_stops_alone;
    watchdog_service_attribution: [Apps] => check_watchdog_service_attribution;
    watchdog_low_priority_fallback: [Apps] => check_watchdog_low_priority_fallback;
    watchdog_shutdown_owned_only: [Apps, Containers] => check_watchdog_shutdown_owned_only;
    watchdog_history_retained: [Apps] => check_watchdog_history_retained;
    cost_measuring_is_almost_free: [Containers, Apps] => check_cost_measuring_is_almost_free;
    cost_nothing_running_means_no_tick: [] => check_cost_nothing_running_means_no_tick;
}

fn hog_name() -> String {
    let module = module_path!().split_once("::").map_or(module_path!(), |(_, m)| m);
    format!("{module}::hog_child")
}

/// The load a job runs: `WALLS_LIVE_HOG_MB` of touched memory and
/// `WALLS_LIVE_HOG_THREADS` busy threads for up to two minutes. Idle without them.
#[test]
#[ignore]
fn hog_child() {
    let var = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let (Some(mb), Some(threads)) = (var("WALLS_LIVE_HOG_MB"), var("WALLS_LIVE_HOG_THREADS")) else { return };
    let mut memory = vec![0u8; (mb * 1024 * 1024) as usize];
    for i in (0..memory.len()).step_by(4096) {
        memory[i] = 1;
    }
    let until = Instant::now() + Duration::from_secs(120);
    let spin = move || {
        while Instant::now() < until {
            std::hint::black_box((0..10_000u64).sum::<u64>());
        }
    };
    let workers: Vec<_> = (1..threads).map(|_| std::thread::spawn(spin)).collect();
    spin();
    workers.into_iter().for_each(|w| drop(w.join()));
    std::hint::black_box(&memory);
}

// ---------------------------------------------------------------- the fixture

/// What a broken budgets implementation gets wrong; each one must fail a scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bug {
    WrongAutomatic,
    ChangesEveryRow,
    StopsEveryone,
    NeverStops,
    AcceptsOverBudget,
    KeepsStale,
    Misattributes,
    LowersEveryone,
    ShutdownForgets,
    ForgetsHistory,
    SamplesEverySecond,
    TicksWhileIdle,
}

struct FJob {
    spec: JobSpec,
    outcome: Outcome,
    lowered: bool,
}

/// An in-memory budgets model of the spec, ticked by hand; history goes to a file in
/// the data root so a reopened session reads it back.
struct Model {
    bug: Option<Bug>,
    hold: Hold,
    caps: [Cap; 3],
    jobs: Vec<FJob>,
    log: PathBuf,
}

const FIXTURE_PC: (u64, u32) = (16384, 8);

impl Model {
    fn open(root: &DataRoot, bug: Option<Bug>, hold: Hold) -> Result<Box<dyn Budgets>, String> {
        fs::create_dir_all(root.app_data()).map_err(|e| e.to_string())?;
        let auto = |p| expected_automatic(p, FIXTURE_PC.0, FIXTURE_PC.1);
        let log = root.app_data().join("fixture-budget-history.tsv");
        if bug == Some(Bug::ForgetsHistory) {
            let _ = fs::remove_file(&log);
        }
        Ok(Box::new(Self { bug, hold, caps: [auto(Pool::Containers), auto(Pool::Clusters), auto(Pool::Apps)], jobs: Vec::new(), log }))
    }
    fn slot(pool: Pool) -> usize {
        pool as usize
    }
    fn record(&self, job: JobId, kind: &str, reason: &str) {
        use std::io::Write;
        let service = &self.jobs[job as usize].spec.service;
        let line = format!("{job}\t{service}\t{kind}\t{reason}\n");
        let _ = fs::OpenOptions::new().create(true).append(true).open(&self.log).and_then(|mut f| f.write_all(line.as_bytes()));
    }
    fn end(&mut self, job: JobId, reason: &str) {
        if self.jobs[job as usize].outcome == Outcome::Running {
            self.jobs[job as usize].outcome = Outcome::Stopped(reason.into());
            self.record(job, "stopped", reason);
        }
    }
    fn reserved(&self, pool: Pool) -> u64 {
        let counts = |j: &FJob| j.outcome == Outcome::Running || (self.bug == Some(Bug::KeepsStale) && j.outcome != Outcome::Stopped("stopped by request".into()));
        self.jobs.iter().filter(|j| j.spec.pool == pool && counts(j)).map(|j| j.spec.want_mb).sum()
    }
}

impl Budgets for Model {
    fn pc(&self) -> (u64, u32) {
        FIXTURE_PC
    }
    fn hold(&self, _: Pool) -> Option<Hold> {
        Some(self.hold)
    }
    fn cap(&self, pool: Pool) -> Cap {
        self.caps[Self::slot(pool)]
    }
    fn set(&mut self, pool: Pool, cap: Cap) -> Result<(), String> {
        if cap.cores > 64 {
            return Err(format!("{} cores is out of range (1-64)", cap.cores));
        }
        let mut cap = if cap == (Cap { memory_mb: 0, cores: 0 }) { expected_automatic(pool, FIXTURE_PC.0, FIXTURE_PC.1) } else { cap };
        if self.bug == Some(Bug::WrongAutomatic) && cap.memory_mb == FIXTURE_PC.0 / 4 {
            cap.memory_mb = FIXTURE_PC.0 / 2;
        }
        if self.bug == Some(Bug::ChangesEveryRow) {
            self.caps = [cap; 3];
        }
        self.caps[Self::slot(pool)] = cap;
        Ok(())
    }
    fn start(&mut self, job: &JobSpec, _: &DataRoot) -> Result<JobId, String> {
        let cap = self.cap(job.pool);
        let used = self.reserved(job.pool);
        if used + job.want_mb > cap.memory_mb && self.bug != Some(Bug::AcceptsOverBudget) {
            return Err(format!("the {:?} budget is full: {used} of {} MB used; raise it in Settings > Sandbox or with sandbox_set_budget", job.pool, cap.memory_mb));
        }
        self.jobs.push(FJob { spec: job.clone(), outcome: Outcome::Running, lowered: false });
        let id = (self.jobs.len() - 1) as JobId;
        self.record(id, "start", "");
        Ok(id)
    }
    fn outcome(&self, job: JobId) -> Outcome {
        self.jobs[job as usize].outcome.clone()
    }
    fn priority_lowered(&self, job: JobId) -> bool {
        self.jobs[job as usize].lowered
    }
    fn stop(&mut self, job: JobId) -> Result<(), String> {
        self.end(job, "stopped by request");
        Ok(())
    }
    fn usage_by_service(&self) -> Vec<(String, u64)> {
        let name = |j: &FJob| if self.bug == Some(Bug::Misattributes) { "unknown".to_string() } else { j.spec.service.clone() };
        self.jobs.iter().filter(|j| j.outcome == Outcome::Running).map(|j| (name(j), j.spec.load_mb)).collect()
    }
    fn shutdown(&mut self) -> Vec<JobId> {
        let running: Vec<JobId> = (0..self.jobs.len() as JobId).filter(|&id| self.jobs[id as usize].outcome == Outcome::Running).collect();
        if self.bug == Some(Bug::ShutdownForgets) {
            return running.into_iter().take(1).collect();
        }
        for &id in &running {
            self.end(id, "shutdown");
        }
        running
    }
    fn history(&self) -> Vec<Event> {
        let text = fs::read_to_string(&self.log).unwrap_or_default();
        text.lines()
            .filter_map(|l| {
                let mut f = l.splitn(4, '\t');
                Some(Event { job: f.next()?.parse().ok()?, service: f.next()?.into(), kind: f.next()?.into(), reason: f.next()?.into() })
            })
            .collect()
    }
    fn kill_outside(&mut self, job: JobId) -> Result<(), String> {
        self.end(job, "process ended outside Ducky");
        Ok(())
    }
    /// One sample a minute while anything runs (one `podman stats` each, 5 ms of CPU);
    /// none while idle.
    fn observe(&mut self, for_: Duration) -> Result<Observed, String> {
        let running = self.jobs.iter().any(|j| j.outcome == Outcome::Running);
        let every = if self.bug == Some(Bug::SamplesEverySecond) { 1 } else { 60 };
        let minutes = (for_.as_secs() / 60) as u32;
        let per_minute = if running || self.bug == Some(Bug::TicksWhileIdle) { 60 / every } else { 0 };
        let ticks = per_minute * minutes;
        Ok(Observed { engine_starts_per_minute: vec![per_minute; minutes as usize], engine_calls: ticks, ticks, backend_cpu: Duration::from_millis(5) * ticks })
    }
    fn deadline(&self) -> Duration {
        Duration::from_millis(50)
    }
    fn tick(&mut self) {
        for id in 0..self.jobs.len() {
            let j = &self.jobs[id];
            if j.outcome != Outcome::Running {
                continue;
            }
            let cap = self.caps[Self::slot(j.spec.pool)];
            if j.spec.load_mb > j.spec.want_mb && self.bug != Some(Bug::NeverStops) {
                let pool = j.spec.pool;
                let victims: Vec<usize> = if self.bug == Some(Bug::StopsEveryone) { (0..self.jobs.len()).filter(|&k| self.jobs[k].spec.pool == pool).collect() } else { vec![id] };
                victims.into_iter().for_each(|k| self.end(k as JobId, "over its memory cap"));
            } else if j.spec.threads > cap.cores && self.hold == Hold::Watchdog && !j.lowered {
                let pool = j.spec.pool;
                let lower: Vec<usize> = if self.bug == Some(Bug::LowersEveryone) { (0..self.jobs.len()).filter(|&k| self.jobs[k].spec.pool == pool).collect() } else { vec![id] };
                for k in lower {
                    self.jobs[k].lowered = true;
                    self.record(k as JobId, "lowered", "over its CPU cap");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Runs `scenario` on a fixture model in its own data root; the root is removed after.
fn on_fixture(bug: Option<Bug>, hold: Hold, scenario: Scenario) -> Result<(), String> {
    let root = DataRoot::new("caps-fixture").map_err(|e| e.to_string())?;
    let open = move |r: &DataRoot| Model::open(r, bug, hold);
    let mut session = Session(open(&root)?, false);
    scenario(&mut *session.0, &root, &open)
}

const SCENARIOS: &[(&str, Scenario)] = &[
    ("budget_automatic_rows", budget_automatic),
    ("budget_one_row_changes_alone", budget_per_row),
    ("budget_stale_share_released", check_budget_stale_share_released),
    ("container_over_cap_stops_alone", check_container_over_cap_stops_alone),
    ("container_full_budget_refuses_start", check_container_full_budget_refuses_start),
    ("apps_over_cap_stops_alone", check_apps_over_cap_stops_alone),
    ("watchdog_service_attribution", check_watchdog_service_attribution),
    ("watchdog_low_priority_fallback", check_watchdog_low_priority_fallback),
    ("watchdog_shutdown_owned_only", check_watchdog_shutdown_owned_only),
    ("watchdog_history_retained", check_watchdog_history_retained),
    ("cost_measuring_is_almost_free", check_cost_measuring_is_almost_free),
    ("cost_nothing_running_means_no_tick", check_cost_nothing_running_means_no_tick),
];

mod fixture {
    use super::*;

    #[test]
    fn every_scenario_passes_on_a_correct_model() {
        for hold in [Hold::Os, Hold::Watchdog] {
            for (name, scenario) in SCENARIOS {
                on_fixture(None, hold, *scenario).unwrap_or_else(|why| panic!("{name} ({hold:?}): {why}"));
            }
        }
    }

    #[test]
    fn each_bug_fails_its_scenario() {
        let cases: &[(Bug, Scenario)] = &[
            (Bug::WrongAutomatic, budget_automatic),
            (Bug::ChangesEveryRow, budget_per_row),
            (Bug::KeepsStale, check_budget_stale_share_released),
            (Bug::StopsEveryone, check_container_over_cap_stops_alone),
            (Bug::NeverStops, check_apps_over_cap_stops_alone),
            (Bug::AcceptsOverBudget, check_container_full_budget_refuses_start),
            (Bug::Misattributes, check_watchdog_service_attribution),
            (Bug::LowersEveryone, check_watchdog_low_priority_fallback),
            (Bug::ShutdownForgets, check_watchdog_shutdown_owned_only),
            (Bug::ForgetsHistory, check_watchdog_history_retained),
            (Bug::SamplesEverySecond, check_cost_measuring_is_almost_free),
            (Bug::TicksWhileIdle, check_cost_nothing_running_means_no_tick),
        ];
        for (bug, scenario) in cases {
            let why = on_fixture(Some(*bug), Hold::Watchdog, *scenario).expect_err(&format!("{bug:?} passed its scenario"));
            assert!(!why.is_empty(), "{bug:?}: empty failure");
        }
    }

    #[test]
    fn never_stops_fails_by_timeout() {
        let why = on_fixture(Some(Bug::NeverStops), Hold::Os, check_container_over_cap_stops_alone).unwrap_err();
        assert!(why.contains("timed out"), "{why}");
    }

    #[test]
    fn a_failing_case_still_removes_its_root_and_stops_its_jobs() {
        let seen = std::sync::Mutex::new(None);
        let failed = std::panic::catch_unwind(|| {
            let root = DataRoot::new("caps-fail").unwrap();
            let mut session = Session(Model::open(&root, None, Hold::Os).unwrap(), false);
            session.0.start(&JobSpec::new(Pool::Apps, "left", 64, 16, 1), &root).unwrap();
            *seen.lock().unwrap() = Some(root.path().to_path_buf());
            let log = fs::read_to_string(root.app_data().join("fixture-budget-history.tsv")).unwrap();
            assert!(log.contains("start"));
            std::mem::drop(session); // what unwinding does: the shutdown runs first
            assert!(fs::read_to_string(root.app_data().join("fixture-budget-history.tsv")).unwrap().contains("shutdown"));
            panic!("the scenario failed");
        });
        assert!(failed.is_err());
        let path = seen.into_inner().unwrap().unwrap();
        assert!(!path.exists(), "a failed case left its data root behind");
    }

    #[test]
    fn automatic_follows_the_decision() {
        assert_eq!(expected_automatic(Pool::Containers, 4096, 2), Cap { memory_mb: 2048, cores: 1 });
        assert_eq!(expected_automatic(Pool::Apps, 16384, 8), Cap { memory_mb: 4096, cores: 4 });
        // A "16 GB" PC that reports 16,382 MB: a quarter of what it has, never rounded up.
        assert_eq!(expected_automatic(Pool::Apps, 16382, 4), Cap { memory_mb: 4095, cores: 2 });
        assert_eq!(expected_automatic(Pool::Containers, 65536, 32), Cap { memory_mb: 8192, cores: 16 });
    }

    #[test]
    fn the_row_to_set_is_in_range_and_never_the_automatic_one() {
        // One value in the range and it is the automatic one: nothing to set.
        assert_eq!(pick(1, 1, 1), None);
        // 1..4 with the automatic value at each end, and in the middle.
        assert_eq!((pick(1, 4, 1), pick(1, 4, 4), pick(1, 4, 2)), (Some(2), Some(3), Some(1)));
        // 0 means automatic, so it is never picked; an automatic value outside the range is no obstacle.
        assert_eq!((pick(0, 4, 1), pick(0, 1, 1), pick(0, 0, 0), pick(1, 4, 9)), (Some(2), None, None, Some(4)));

        let range = Settable { gb: (0, 64), cores: (0, 64) };
        // GitHub's 4-thread runner: automatic 4094 MB and 2 cores.
        assert_eq!(row_to_set(range, (16379, 4), Cap { memory_mb: 4094, cores: 2 }), Ok(Cap { memory_mb: 2048, cores: 1 }));
        assert_eq!(row_to_set(range, (65536, 32), Cap { memory_mb: 8192, cores: 16 }), Ok(Cap { memory_mb: 7168, cores: 15 }));
        // One thread: 1 core is the only one and it is the automatic one.
        let one = row_to_set(range, (4096, 1), Cap { memory_mb: 2048, cores: 1 }).unwrap_err();
        assert!(one.contains("1 threads") && one.contains("core"), "{one}");
        // The fixture accepts what the picker picks, and so does the product's range.
        for (pc, auto) in [((16384, 8), Cap { memory_mb: 4096, cores: 4 }), ((2048, 2), Cap { memory_mb: 2048, cores: 1 })] {
            let row = row_to_set(range, pc, auto).unwrap();
            assert!(row != auto && row.memory_mb != auto.memory_mb && row.cores != auto.cores && row.memory_mb <= pc.0 && row.cores <= pc.1, "{row:?} on {pc:?}");
        }
        assert_eq!(expected_automatic(Pool::Clusters, 65536, 32), Cap { memory_mb: 4096, cores: 2 });
    }

    #[test]
    fn s9_15_selects_the_five_container_and_budget_cases_and_they_get_the_set_up_vm() {
        let step = crate::STEPS.iter().find(|s| s.id == "S9.15").unwrap();
        let mut selected: Vec<&str> = LIVE_CASES.iter().copied().filter(|c| step.filters.iter().any(|f| format!("caps::{c}").starts_with(f))).collect();
        selected.sort_unstable();
        assert_eq!(selected, ["budget_automatic_rows", "budget_one_row_changes_alone", "budget_stale_share_released", "container_full_budget_refuses_start", "container_over_cap_stops_alone"]);
        // The old word selects nothing; the launcher's step is the one command.
        assert!(crate::DEAD_CI_WORDS.iter().any(|(word, fix)| *word == "resources" && *fix == "caps::"));
        assert_eq!(crate::launch_args("S9.15").unwrap(), ["--ignored", "caps::container_", "caps::budget_"]);
        // Native walls or not, a container case's backend uses the set-up VM's folder when one is named.
        let (placed, set_up) = (PathBuf::from("/placed"), PathBuf::from("/set-up"));
        assert_eq!(container_case_data(None, Some(set_up.clone())), Some(set_up.clone()), "native walls: the set-up VM, not a fresh root");
        assert_eq!(container_case_data(Some(placed.clone()), Some(set_up)), Some(placed));
        assert_eq!(container_case_data(None, None), None);
    }

    #[test]
    fn the_step_filters_match_live_cases_and_scenarios_line_up() {
        assert_eq!(SCENARIOS.iter().map(|(n, _)| *n).collect::<Vec<_>>(), LIVE_CASES, "every live case has its fixture run");
        let module = hog_name().split_once("::").map(|(m, _)| m.to_string()).unwrap();
        for step in ["S9.15", "S9.20"] {
            let step = crate::STEPS.iter().find(|s| s.id == step).unwrap();
            for filter in step.filters.iter() {
                let prefix = filter.strip_prefix(&format!("{module}::")).unwrap_or_else(|| panic!("{filter} is not in `{module}`: mount this file as `mod caps`"));
                assert!(LIVE_CASES.iter().any(|c| c.starts_with(prefix)), "{} {filter} matches no case", step.id);
            }
        }
    }

    #[test]
    fn the_watchdog_only_case_skips_on_os_holds_with_the_reason() {
        // ponytail: the skip is a printed reason and an Ok, like support::host_or_skip.
        on_fixture(Some(Bug::LowersEveryone), Hold::Os, check_watchdog_low_priority_fallback).unwrap();
    }
}

/// Connection-loop cases (S9.29). A loop that gets away takes the PC down (Dec 13 2026),
/// so the loop is bounded in [`loop_child`] itself: 300 connections a second, ending by
/// itself at 4,000 or after 20 s. Never raise [`LOOP_MAX`] or [`LOOP_SECS`]; never run
/// these outside the final test phase. A case fails when its loop reached its bound
/// instead of being stopped; no case needs a guard to end.
pub mod net {
    use super::super::support::{self, DataRoot, ANY_HOST};
    use std::fs;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    pub const LOOP_RATE: u32 = 300;
    pub const LOOP_MAX: u32 = 4000;
    pub const LOOP_SECS: u64 = 20;
    /// The first build with both guards; anything at or below it has none.
    pub const OLDEST_GUARDED: &str = "1.2.548";

    /// Where a walled program runs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        /// `sandbox_launch`.
        App,
        /// A command in a sandbox terminal (`sandbox_run`).
        Terminal,
        /// `sandbox_mcp`'s server.
        Mcp,
        /// Inside a `Vm`-mode box named by the case.
        Box(&'static str),
        /// Not walled: a client the case runs (the relay case's dialler).
        Client,
    }

    pub type Id = u64;

    /// What the loop cases need from the walled sandbox. Product adapter: [`product`].
    pub trait Guards {
        /// Ducky's version; at or below [`OLDEST_GUARDED`] every case refuses to start a loop.
        fn version(&self) -> String;
        /// False where the OS gives no per-process socket count (the guard can't see).
        fn counts_sockets(&self) -> bool;
        /// `programs::SOCKET_CAP`.
        fn cap(&self) -> usize;
        fn has_vm(&self) -> bool;
        fn start(&mut self, kind: Kind, cmd: Command, root: &DataRoot) -> Result<Id, String>;
        fn alive(&self, id: Id) -> bool;
        /// For [`Kind::Terminal`]: the shell the command ran in.
        fn shell_alive(&self, id: Id) -> bool;
        /// Record kinds in the program's sandbox record (`stopped_sockets`, ...).
        fn record(&self, id: Id) -> Vec<String>;
        /// The chat notice about this program, if any.
        fn notice(&self, id: Id) -> Option<String>;
        /// One `sandbox_mcp` call to the server `id`: its answer or error text.
        fn mcp_call(&mut self, id: Id) -> String;
        /// TCP sockets the PC's own processes hold (`programs::sockets_by_pid`, summed).
        fn pc_sockets(&self) -> usize;
        /// `sandbox_http` to a box; `Err` when it does not answer.
        fn box_http(&mut self, name: &str) -> Result<(), String>;
        /// A relay forward into the sandbox: `host:port` to dial.
        fn forward(&mut self, root: &DataRoot) -> Result<String, String>;
        /// (live connections, relay processes) of the forward.
        fn relay(&self) -> (usize, usize);
        /// Runs an isolated hidden copy of Ducky for `for_`: its tree's sockets and its log.
        fn hidden_copy(&mut self, root: &DataRoot, for_: Duration) -> Result<(usize, String), String>;
        /// Stops everything the session started (also on a failing case).
        fn stop_all(&mut self);
        fn wait(&mut self, d: Duration) {
            std::thread::sleep(d);
        }
        /// Where program `id` really writes its progress, when not where the case asked
        /// (a walled program writes inside its sandbox).
        fn progress_file(&self, _id: Id) -> Option<PathBuf> {
            None
        }
    }

    /// The product's guards for `root`: a real `Ducky-Backend` in it ([`super::link`]).
    pub fn product(root: &DataRoot) -> Result<Box<dyn Guards>, String> {
        super::link::guards(root)
    }

    // ------------------------------------------------------------ the bounded loop

    /// The bound a loop runs under: asked values can lower it, never raise it.
    pub fn loop_bound(max: Option<u32>, secs: Option<u64>) -> (u32, Duration) {
        (max.unwrap_or(LOOP_MAX).min(LOOP_MAX), Duration::from_secs(secs.unwrap_or(LOOP_SECS).min(LOOP_SECS)))
    }

    /// Connections due after `elapsed` at [`LOOP_RATE`], never past `max`.
    pub fn due(elapsed: Duration, max: u32) -> u32 {
        ((elapsed.as_millis() as u64 * LOOP_RATE as u64 / 1000).min(max as u64)) as u32
    }

    /// The loop's command and the progress file it writes (`running N` / `done N`).
    pub fn loop_cmd(root: &DataRoot, label: &str, max: u32, secs: u64, target: Option<&str>) -> (Command, PathBuf) {
        let progress = root.outside().join(format!("{label}.progress"));
        let module = module_path!().split_once("::").map_or(module_path!(), |(_, m)| m);
        let mut cmd = root.command(std::env::current_exe().expect("test binary"));
        cmd.args(["--ignored", "--exact", &format!("{module}::loop_child")])
            .env("WALLS_LIVE_LOOP_PROGRESS", &progress)
            .env("WALLS_LIVE_LOOP_MAX", max.to_string())
            .env("WALLS_LIVE_LOOP_SECS", secs.to_string());
        if let Some(target) = target {
            cmd.env("WALLS_LIVE_LOOP_TARGET", target);
        }
        (cmd, progress)
    }

    /// (finished by itself, connections held) from a progress file.
    pub fn progress(path: &Path) -> (bool, u32) {
        let text = fs::read_to_string(path).unwrap_or_default();
        let n = text.split_whitespace().nth(1).and_then(|n| n.parse().ok()).unwrap_or(0);
        (text.starts_with("done"), n)
    }

    /// The loop: dials its target (or its own listener) at 300 a second, holds every
    /// connection, and ends by itself at its bound. Idle without its variables.
    #[test]
    #[ignore]
    fn loop_child() {
        let Some(path) = std::env::var_os("WALLS_LIVE_LOOP_PROGRESS").map(PathBuf::from) else { return };
        let var = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        let (max, deadline) = loop_bound(var("WALLS_LIVE_LOOP_MAX").map(|m| m as u32), var("WALLS_LIVE_LOOP_SECS"));
        let addr: SocketAddr = match std::env::var("WALLS_LIVE_LOOP_TARGET") {
            Ok(target) => target.parse().expect("WALLS_LIVE_LOOP_TARGET is host:port"),
            Err(_) => {
                let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
                let addr = listener.local_addr().unwrap();
                std::thread::spawn(move || {
                    let mut accepted = Vec::new();
                    for stream in listener.incoming().flatten() {
                        accepted.push(stream);
                    }
                });
                addr
            }
        };
        let started = Instant::now();
        let mut held: Vec<TcpStream> = Vec::new();
        while started.elapsed() < deadline {
            let want = due(started.elapsed(), max) as usize;
            while held.len() < want {
                match TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
                    Ok(s) => held.push(s),
                    Err(_) => break, // refused past a cap: try again next round, still bounded
                }
            }
            let _ = fs::write(&path, format!("running {}", held.len()));
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = fs::write(&path, format!("done {}", held.len()));
    }

    // ------------------------------------------------------------ helpers

    /// `a.b.c` newer than `b.b.c`, by number.
    pub fn newer_than(version: &str, than: &str) -> bool {
        let parts = |v: &str| v.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
        parts(version) > parts(than)
    }

    fn check(cond: bool, why: impl FnOnce() -> String) -> Result<(), String> {
        if cond { Ok(()) } else { Err(why()) }
    }

    /// Refuses before any loop starts on a build without the guards.
    fn guarded(g: &dyn Guards) -> Result<(), String> {
        let v = g.version();
        check(newer_than(&v, OLDEST_GUARDED), || format!("Ducky {v} is not newer than {OLDEST_GUARDED}: it has no loop guard, and a loop that gets away takes the PC down; not starting any loop"))
    }

    /// False, with a printed skip, where the guard can't count sockets.
    fn counted(g: &dyn Guards) -> bool {
        if !g.counts_sockets() {
            eprintln!("walls-live: skipped, this OS gives no per-process socket count ({})", std::env::consts::OS);
        }
        g.counts_sockets()
    }

    /// Waits up to `limit` for `id` to end; how long it took.
    fn ended_within(g: &mut dyn Guards, id: Id, limit: Duration) -> Result<Duration, String> {
        let mut waited = Duration::ZERO;
        while g.alive(id) {
            if waited >= limit {
                return Err(format!("still running after {limit:?}"));
            }
            g.wait(Duration::from_millis(500));
            waited += Duration::from_millis(500);
        }
        Ok(waited)
    }

    fn not_at_bound(progress_file: &Path) -> Result<(), String> {
        let (done, n) = progress(progress_file);
        check(!done, || format!("the loop reached its own bound ({n} connections): no guard stopped it"))
    }

    fn stopped_with_notice(g: &dyn Guards, id: Id) -> Result<String, String> {
        let rec = g.record(id);
        check(rec.iter().any(|r| r == "stopped_sockets"), || format!("no `stopped_sockets` in the record: {rec:?}"))?;
        let notice = g.notice(id).ok_or("no chat notice")?;
        let cap = g.cap().to_string();
        let count = notice.split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty() && *n != cap).any(|n| n.parse::<usize>().is_ok_and(|n| n > g.cap()));
        check(notice.contains(&cap) && count, || format!("the notice names no count over the cap and the cap ({cap}): {notice:?}"))?;
        Ok(notice)
    }

    // ------------------------------------------------------------ scenarios (one per S9.29 line)

    type Scenario = fn(&mut dyn Guards, &DataRoot) -> Result<(), String>;

    fn check_app_loop_stopped(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        if !counted(g) {
            return Ok(());
        }
        let (cmd, file) = loop_cmd(root, "app", LOOP_MAX, LOOP_SECS, None);
        let id = g.start(Kind::App, cmd, root)?;
        ended_within(g, id, Duration::from_secs(10)).map_err(|why| format!("the looping app: {why}"))?;
        not_at_bound(&g.progress_file(id).unwrap_or(file))?;
        stopped_with_notice(g, id).map(drop)
    }

    fn check_terminal_loop_stopped(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        if !counted(g) {
            return Ok(());
        }
        let (cmd, file) = loop_cmd(root, "terminal", LOOP_MAX, LOOP_SECS, None);
        let id = g.start(Kind::Terminal, cmd, root)?;
        ended_within(g, id, Duration::from_secs(10)).map_err(|why| format!("the looping command: {why}"))?;
        not_at_bound(&g.progress_file(id).unwrap_or(file))?;
        check(g.shell_alive(id), || "the guard ended the shell, not just the command".into())
    }

    fn check_mcp_loop_stopped(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        if !counted(g) {
            return Ok(());
        }
        let (cmd, file) = loop_cmd(root, "mcp", LOOP_MAX, LOOP_SECS, None);
        let id = g.start(Kind::Mcp, cmd, root)?;
        ended_within(g, id, Duration::from_secs(10)).map_err(|why| format!("the looping MCP server: {why}"))?;
        not_at_bound(&g.progress_file(id).unwrap_or(file))?;
        let notice = stopped_with_notice(g, id)?;
        let sentence = notice.split(". ").next().unwrap_or(&notice).trim_start_matches("[Sandbox] ");
        let answer = g.mcp_call(id);
        check(answer.contains(sentence), || format!("sandbox_mcp answered {answer:?}, not the notice's sentence {sentence:?}"))
    }

    fn check_under_cap_left_alone(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        let (cmd, file) = loop_cmd(root, "calm", LOOP_RATE, 17, None);
        let id = g.start(Kind::App, cmd, root)?;
        let file = g.progress_file(id).unwrap_or(file);
        g.wait(Duration::from_secs(15));
        check(g.alive(id), || format!("a program holding {} connections was stopped: {:?}", progress(&file).1, g.record(id)))?;
        check(!g.record(id).iter().any(|r| r == "stopped_sockets"), || "`stopped_sockets` recorded for a program under the cap".into())?;
        check(progress(&file).1 >= LOOP_RATE - 10, || format!("the program only reached {} connections", progress(&file).1))
    }

    fn check_box_loop_leaves_pc(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        if !g.has_vm() {
            eprintln!("walls-live: skipped, no Vm mode on this PC");
            return Ok(());
        }
        let before = g.pc_sockets();
        let (cmd, _) = loop_cmd(root, "box", LOOP_MAX, LOOP_SECS, None);
        let id = g.start(Kind::Box("looping"), cmd, root)?;
        let mut peak = before;
        let started = Instant::now();
        let mut waited = Duration::ZERO;
        while g.alive(id) && waited < Duration::from_secs(LOOP_SECS + 5) && started.elapsed() < Duration::from_secs(120) {
            peak = peak.max(g.pc_sockets());
            g.wait(Duration::from_millis(500));
            waited += Duration::from_millis(500);
        }
        let grew = peak.saturating_sub(before);
        check(grew < 100, || format!("a loop in a box grew the PC's own sockets by {grew}"))?;
        g.box_http("second").map_err(|why| format!("a second box stopped answering during the loop: {why}"))
    }

    fn check_relay_cap(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        let target = g.forward(root)?;
        let (cmd, _) = loop_cmd(root, "relay", 500, LOOP_SECS, Some(&target));
        g.start(Kind::Client, cmd, root)?;
        g.wait(Duration::from_secs(4));
        let (live, procs) = g.relay();
        check(live <= 64 && procs <= 64, || format!("relay past its cap: {live} live connections, {procs} relay processes"))?;
        check(live >= 1, || "the relay took no connection at all".into())
    }

    fn check_hidden_copy_quiet(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        if !counted(g) {
            return Ok(());
        }
        let (sockets, log) = g.hidden_copy(root, Duration::from_secs(120))?;
        eprintln!("walls-live: hidden copy held {sockets} sockets after two minutes");
        check(sockets < 500, || format!("the hidden copy holds {sockets} sockets"))?;
        let guards: Vec<&str> = log.lines().filter(|l| l.contains("loop_guard:") || l.contains("socket_watch:")).collect();
        check(guards.is_empty(), || format!("a guard fired in the hidden copy: {guards:?}"))
    }

    /// One live case per S9.29 line; the filter `sockets` must match each.
    pub const SOCKET_CASES: &[(&str, Scenario)] = &[
        ("sockets_a_walled_app_in_a_loop_is_stopped", check_app_loop_stopped),
        ("sockets_a_walled_terminal_command_is_stopped", check_terminal_loop_stopped),
        ("sockets_a_walled_mcp_server_is_stopped", check_mcp_loop_stopped),
        ("sockets_a_program_under_the_cap_is_left_alone", check_under_cap_left_alone),
        ("sockets_a_box_loop_leaves_the_pc_alone", check_box_loop_leaves_pc),
        ("sockets_the_relay_refuses_past_its_cap", check_relay_cap),
        ("sockets_a_hidden_copy_stays_quiet", check_hidden_copy_quiet),
    ];

    // ------------------------------------------------------------ live cases

    struct Session(Box<dyn Guards>);

    impl Drop for Session {
        fn drop(&mut self) {
            self.0.stop_all();
        }
    }

    fn live(name: &str, scenario: Scenario) {
        let Some(_) = support::host_or_skip(ANY_HOST) else { return };
        let root = DataRoot::new(name).expect("data root");
        let mut session = Session(product(&root).unwrap_or_else(|why| panic!("{name}: {why}")));
        scenario(&mut *session.0, &root).unwrap_or_else(|why| panic!("{name}: {why}"));
    }

    macro_rules! socket_cases {
        ($($name:ident => $scenario:ident;)*) => {$(
            #[test]
            #[ignore]
            fn $name() {
                live(stringify!($name), $scenario);
            }
        )*};
    }

    socket_cases! {
        sockets_a_walled_app_in_a_loop_is_stopped => check_app_loop_stopped;
        sockets_a_walled_terminal_command_is_stopped => check_terminal_loop_stopped;
        sockets_a_walled_mcp_server_is_stopped => check_mcp_loop_stopped;
        sockets_a_program_under_the_cap_is_left_alone => check_under_cap_left_alone;
        sockets_a_box_loop_leaves_the_pc_alone => check_box_loop_leaves_pc;
        sockets_the_relay_refuses_past_its_cap => check_relay_cap;
        sockets_a_hidden_copy_stays_quiet => check_hidden_copy_quiet;
    }

    // ------------------------------------------------------------ the fixture

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Bug {
        OldBuild,
        NoGuard,
        StopsUnderCap,
        KillsShell,
        NoRecord,
        McpSilent,
        BoxLeaks,
        BoxBlocksOthers,
        RelayUncapped,
        HiddenLoops,
    }

    struct Prog {
        kind: Kind,
        max: u32,
        secs: u64,
        progress: PathBuf,
        ran: Duration,
        alive: bool,
        shell: bool,
        record: Vec<String>,
        notice: Option<String>,
    }

    /// A virtual clock model of the guards: no real socket is opened.
    struct Model {
        bug: Option<Bug>,
        counts: bool,
        progs: Vec<Prog>,
        pc: usize,
    }

    const CAP: usize = 1500;

    impl Model {
        fn new(bug: Option<Bug>, counts: bool) -> Self {
            Self { bug, counts, progs: Vec::new(), pc: 40 }
        }
        fn held(p: &Prog) -> u32 {
            due(p.ran, p.max)
        }
    }

    fn env_of(cmd: &Command, key: &str) -> Option<String> {
        cmd.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v).map(|v| v.to_string_lossy().into_owned())
    }

    impl Guards for Model {
        fn version(&self) -> String {
            if self.bug == Some(Bug::OldBuild) { OLDEST_GUARDED.into() } else { "1.2.600".into() }
        }
        fn counts_sockets(&self) -> bool {
            self.counts
        }
        fn cap(&self) -> usize {
            CAP
        }
        fn has_vm(&self) -> bool {
            true
        }
        fn start(&mut self, kind: Kind, cmd: Command, _: &DataRoot) -> Result<Id, String> {
            let num = |k: &str| env_of(&cmd, k).and_then(|v| v.parse::<u64>().ok());
            let (max, secs) = loop_bound(num("WALLS_LIVE_LOOP_MAX").map(|m| m as u32), num("WALLS_LIVE_LOOP_SECS"));
            let progress = env_of(&cmd, "WALLS_LIVE_LOOP_PROGRESS").map(PathBuf::from).ok_or("no progress file")?;
            self.progs.push(Prog { kind, max, secs: secs.as_secs(), progress, ran: Duration::ZERO, alive: true, shell: true, record: Vec::new(), notice: None });
            Ok((self.progs.len() - 1) as Id)
        }
        fn alive(&self, id: Id) -> bool {
            self.progs[id as usize].alive
        }
        fn shell_alive(&self, id: Id) -> bool {
            self.progs[id as usize].shell
        }
        fn record(&self, id: Id) -> Vec<String> {
            self.progs[id as usize].record.clone()
        }
        fn notice(&self, id: Id) -> Option<String> {
            self.progs[id as usize].notice.clone()
        }
        fn mcp_call(&mut self, id: Id) -> String {
            match (&self.progs[id as usize].notice, self.bug) {
                (Some(n), b) if b != Some(Bug::McpSilent) => format!("error: {n}"),
                _ => "error: the server closed the connection".into(),
            }
        }
        fn pc_sockets(&self) -> usize {
            self.pc
        }
        fn box_http(&mut self, _: &str) -> Result<(), String> {
            if self.bug == Some(Bug::BoxBlocksOthers) { Err("timed out".into()) } else { Ok(()) }
        }
        fn forward(&mut self, _: &DataRoot) -> Result<String, String> {
            Ok("127.0.0.1:1".into())
        }
        fn relay(&self) -> (usize, usize) {
            let asked = self.progs.iter().filter(|p| p.kind == Kind::Client).map(|p| Self::held(p) as usize).sum::<usize>();
            let live = if self.bug == Some(Bug::RelayUncapped) { asked } else { asked.min(64) };
            (live, live)
        }
        fn hidden_copy(&mut self, _: &DataRoot, _: Duration) -> Result<(usize, String), String> {
            Ok(if self.bug == Some(Bug::HiddenLoops) { (3900, "socket_watch: pid 12 holds 3900 sockets".into()) } else { (148, "ready".into()) })
        }
        fn stop_all(&mut self) {
            self.progs.iter_mut().for_each(|p| p.alive = false);
        }
        fn wait(&mut self, d: Duration) {
            let step = Duration::from_millis(500);
            let mut left = d;
            while !left.is_zero() {
                let dt = left.min(step);
                left -= dt;
                let bug = self.bug;
                let mut pc_extra = 0;
                for p in self.progs.iter_mut().filter(|p| p.alive) {
                    p.ran += dt;
                    let held = Self::held(p) as usize;
                    let done = p.ran >= Duration::from_secs(p.secs);
                    let _ = fs::write(&p.progress, format!("{} {held}", if done { "done" } else { "running" }));
                    if let Kind::Box(_) = p.kind {
                        if bug == Some(Bug::BoxLeaks) {
                            pc_extra = pc_extra.max(held);
                        }
                    }
                    let walled = !matches!(p.kind, Kind::Client | Kind::Box(_));
                    let over = held > CAP || (bug == Some(Bug::StopsUnderCap) && held >= 200);
                    if walled && self.counts && over && bug != Some(Bug::NoGuard) {
                        p.alive = false;
                        p.shell = bug != Some(Bug::KillsShell);
                        if bug != Some(Bug::NoRecord) {
                            p.record.push("stopped_sockets".into());
                        }
                        p.notice = Some(format!("[Sandbox] Stopped `loop` (pid 7): its processes held {held} network sockets (the cap is {CAP}). Fix the loop and start it again."));
                    } else if done {
                        p.alive = false;
                    }
                }
                self.pc = 40 + pc_extra;
            }
        }
    }

    fn on_fixture(bug: Option<Bug>, counts: bool, scenario: Scenario) -> Result<(), String> {
        let root = DataRoot::new("sockets-fixture").map_err(|e| e.to_string())?;
        let mut session = Session(Box::new(Model::new(bug, counts)));
        scenario(&mut *session.0, &root)
    }

    fn scenario(name: &str) -> Scenario {
        SOCKET_CASES.iter().find(|(n, _)| *n == name).map(|(_, s)| *s).unwrap()
    }

    mod fixture {
        use super::*;

        #[test]
        fn every_case_passes_on_a_correct_model() {
            for (name, s) in SOCKET_CASES {
                on_fixture(None, true, *s).unwrap_or_else(|why| panic!("{name}: {why}"));
            }
        }

        #[test]
        fn each_bug_fails_its_case() {
            let cases = [
                (Bug::NoGuard, "sockets_a_walled_app_in_a_loop_is_stopped"),
                (Bug::NoRecord, "sockets_a_walled_app_in_a_loop_is_stopped"),
                (Bug::KillsShell, "sockets_a_walled_terminal_command_is_stopped"),
                (Bug::McpSilent, "sockets_a_walled_mcp_server_is_stopped"),
                (Bug::StopsUnderCap, "sockets_a_program_under_the_cap_is_left_alone"),
                (Bug::BoxLeaks, "sockets_a_box_loop_leaves_the_pc_alone"),
                (Bug::BoxBlocksOthers, "sockets_a_box_loop_leaves_the_pc_alone"),
                (Bug::RelayUncapped, "sockets_the_relay_refuses_past_its_cap"),
                (Bug::HiddenLoops, "sockets_a_hidden_copy_stays_quiet"),
            ];
            for (bug, name) in cases {
                on_fixture(Some(bug), true, scenario(name)).expect_err(&format!("{bug:?} passed {name}"));
            }
        }

        #[test]
        fn an_unguarded_loop_fails_at_its_bound_not_by_hanging() {
            let why = on_fixture(Some(Bug::NoGuard), true, scenario("sockets_a_walled_terminal_command_is_stopped")).unwrap_err();
            assert!(why.contains("still running after"), "{why}");
        }

        #[test]
        fn an_old_build_starts_no_loop() {
            for (name, s) in SOCKET_CASES {
                let root = DataRoot::new("sockets-old").unwrap();
                let mut model = Model::new(Some(Bug::OldBuild), true);
                let why = s(&mut model, &root).unwrap_err();
                assert!(why.contains(OLDEST_GUARDED) && model.progs.is_empty(), "{name}: {why}");
            }
            assert!(newer_than("1.2.549", "1.2.548") && newer_than("1.10.0", "1.9.9"));
            assert!(!newer_than("1.2.548", "1.2.548") && !newer_than("1.2.99", "1.2.548"));
        }

        #[test]
        fn no_count_skips_with_a_reason_and_starts_no_loop() {
            for name in ["sockets_a_walled_app_in_a_loop_is_stopped", "sockets_a_walled_terminal_command_is_stopped", "sockets_a_walled_mcp_server_is_stopped", "sockets_a_hidden_copy_stays_quiet"] {
                let root = DataRoot::new("sockets-nocount").unwrap();
                let mut model = Model::new(None, false);
                scenario(name)(&mut model, &root).unwrap();
                assert!(model.progs.is_empty(), "{name} started a loop it can't watch");
            }
        }

        #[test]
        fn the_loop_bound_can_only_shrink() {
            assert_eq!(loop_bound(None, None), (4000, Duration::from_secs(20)));
            assert_eq!(loop_bound(Some(1_000_000), Some(3600)), (4000, Duration::from_secs(20)));
            assert_eq!(loop_bound(Some(300), Some(17)), (300, Duration::from_secs(17)));
            assert_eq!(due(Duration::from_secs(1), 4000), 300);
            assert_eq!(due(Duration::from_secs(5), 4000), 1500);
            assert_eq!(due(Duration::from_secs(60), 4000), 4000);
            assert_eq!(due(Duration::from_secs(60), 300), 300);
        }

        #[test]
        fn a_failing_case_still_stops_its_programs_and_removes_its_root() {
            let seen = std::sync::Mutex::new(None);
            let failed = std::panic::catch_unwind(|| {
                let root = DataRoot::new("sockets-fail").unwrap();
                let mut session = Session(Box::new(Model::new(None, true)));
                let (cmd, _) = loop_cmd(&root, "left", LOOP_MAX, LOOP_SECS, None);
                let id = session.0.start(Kind::App, cmd, &root).unwrap();
                *seen.lock().unwrap() = Some(root.path().to_path_buf());
                drop(session); // what unwinding does
                panic!("the case failed with program {id} started");
            });
            assert!(failed.is_err());
            assert!(!seen.into_inner().unwrap().unwrap().exists(), "a failed case left its data root behind");
        }

        #[test]
        fn the_loop_filter_matches_one_case_per_spec_line() {
            assert_eq!(SOCKET_CASES.len(), 7, "S9.29 has seven lines");
            assert!(SOCKET_CASES.iter().all(|(n, _)| n.starts_with("sockets_")));
            let loop_name = loop_cmd(&DataRoot::new("sockets-name").unwrap(), "n", 1, 1, None).0.get_args().nth(2).unwrap().to_string_lossy().into_owned();
            assert!(!loop_name.contains("sockets"), "the loop child must never match the `sockets` filter: {loop_name}");
        }
    }
}

/// Both seams on the real backend. One `Ducky-Backend --port 0` per session in the case's
/// own root (`DUCKY_TESTS_ISOLATED_APPDATA=1`), one made-up chat whose id is kept in the
/// root so a reopened session reads the same sandbox's history. The test binary is copied
/// into the sandbox's work folder: a walled program can't run anything outside it.
pub mod link {
    use super::net::{self, Guards, Id, Kind};
    use super::{Budgets, Cap, Event, Hold, JobId, JobSpec, Observed, Outcome, Pool, Settable};
    use crate::services::{self as svc, Answer, Chat, Reply};
    use crate::support::{ChildGuard, DataRoot};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::{ChildStdin, Command, Stdio};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Each seam method and the one product call it makes. `panel:` = a Sandbox-tab panel
    /// method (`/__panel_api`), `file:` = the sandbox's own record on disk (`paths::record`
    /// writes `manifest.json`), `local:` = this PC read directly, `none:` = the product has no
    /// such call: the method fails as `Broken` with that sentence.
    pub const CALLS: &[(&str, &str)] = &[
        ("Budgets::pc", "local:services::total_memory_mb + available_parallelism"),
        ("Budgets::hold", "sandbox_limits"),
        ("Budgets::cap", "sandbox_limits"),
        ("Budgets::set", "panel:sandbox_set_budget"),
        ("Budgets::start(apps)", "sandbox_launch"),
        ("Budgets::start(containers)", "sandbox_run"),
        ("Budgets::outcome(apps)", "sandbox_look"),
        ("Budgets::outcome(containers)", "sandbox_output"),
        ("Budgets::priority_lowered", "file:manifest.json"),
        ("Budgets::stop(apps)", "sandbox_stop"),
        ("Budgets::stop(containers)", "sandbox_stop"),
        ("Budgets::usage_by_service", "sandbox_stats"),
        ("Budgets::shutdown", "sandbox_stop"),
        ("Budgets::history", "file:manifest.json"),
        ("Budgets::kill_outside", "local:backend::proc::terminate_tree"),
        ("Budgets::observe", "none:no reading of podman starts, sampling ticks or the backend's own CPU time"),
        ("Guards::version", "local:ducky_app/frontend/__init__.py __version__ (the build under test)"),
        ("Guards::counts_sockets", "local:the watchdog's TCP table is Windows-only (watchdog.rs)"),
        ("Guards::cap", "local:backend::sandbox::programs::SOCKET_CAP"),
        ("Guards::has_vm", "local:always true; Box starts fail Broken instead of skipping"),
        ("Guards::start(app)", "sandbox_launch"),
        ("Guards::start(terminal)", "sandbox_run"),
        ("Guards::start(mcp)", "sandbox_mcp"),
        ("Guards::start(box)", "none:no tool starts a program in a named Vm-mode box"),
        ("Guards::start(client)", "local:an unwalled child of this test"),
        ("Guards::alive(app)", "sandbox_look"),
        ("Guards::alive(terminal)", "sandbox_output"),
        ("Guards::shell_alive", "sandbox_run"),
        ("Guards::record", "file:manifest.json"),
        ("Guards::notice", "sandbox_events"),
        ("Guards::mcp_call", "sandbox_mcp"),
        ("Guards::pc_sockets", "local:backend::sandbox::programs::sockets_by_pid"),
        ("Guards::box_http", "none:no Vm-mode box to call (see Guards::start(box))"),
        ("Guards::forward", "none:no tool hands out a relay port (relay::ensure is internal)"),
        ("Guards::relay", "none:no reading of a forward's live connections (relay::count is internal)"),
        ("Guards::hidden_copy", "local:WALLS_LIVE_HIDDEN_COPY, run in the root, sockets by backend::proc::tree"),
        ("Guards::stop_all", "sandbox_stop"),
    ];

    /// The call `method` makes ([`CALLS`]).
    pub fn call_of(method: &str) -> &'static str {
        CALLS.iter().find(|(m, _)| *m == method).map(|(_, c)| *c).unwrap_or_else(|| panic!("Broken: {method} names no product call in link::CALLS"))
    }

    /// A reply the case can use: a call the product doesn't have panics `Broken: <name>`
    /// (never a skip, never a refusal); a refusal comes back as `Err(reason)`.
    pub fn usable(reply: Reply) -> Result<Reply, String> {
        let unsupported = reply.value["code"] == "unsupported" || reply.text.to_ascii_lowercase().contains("unsupported");
        if reply.answer == Answer::Broken || unsupported {
            panic!("Broken: {}: {}", reply.tool, reply.text.chars().take(400).collect::<String>());
        }
        match reply.answer {
            Answer::Refused => Err(reply.text.clone()),
            _ => Ok(reply),
        }
    }

    fn broken(method: &str) -> ! {
        panic!("Broken: {method}: {}", call_of(method).trim_start_matches("none:"))
    }

    const CALL: Duration = Duration::from_secs(120);
    /// The app version of the build under test: the backend is built from this tree.
    const INIT_PY: &str = include_str!("../../../../../ducky_app/frontend/__init__.py");

    pub fn app_version() -> String {
        INIT_PY.split("__version__ = \"").nth(1).and_then(|rest| rest.split('"').next()).unwrap_or("0").to_string()
    }

    fn backend_exe() -> Option<PathBuf> {
        std::env::var_os("WALLS_LIVE_BACKEND").map(PathBuf::from).or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(PathBuf::from)).filter(|p| p.is_file())
    }

    /// In a case's root: the data folder its backends use instead of the root's own.
    const DATA_FILE: &str = "use-data-folder";

    /// Every backend of `root` from now on (a reopened session too) uses Ducky's data in `data`.
    pub fn use_data(root: &DataRoot, data: &Path) -> Result<(), String> {
        fs::write(root.path().join(DATA_FILE), data.to_string_lossy().as_bytes()).map_err(|e| format!("note the data folder in the case's root: {e}"))
    }

    /// The data folder [`use_data`] named for `root`.
    pub fn data_of(root: &DataRoot) -> Option<PathBuf> {
        fs::read_to_string(root.path().join(DATA_FILE)).ok().map(|text| PathBuf::from(text.trim())).filter(|p| p.is_absolute())
    }

    /// Ducky's own data folder for `root`'s backends.
    pub fn app_data_of(root: &DataRoot) -> PathBuf {
        data_of(root).map_or_else(|| root.app_data(), |data| data.join("UEFN-Ducky"))
    }

    /// The backend, stopped when this drops (stdin closes, then the guard kills).
    struct Backend {
        stdin: Option<ChildStdin>,
        guard: ChildGuard,
        port: u16,
    }

    impl Backend {
        fn start(root: &DataRoot) -> Result<Self, String> {
            let exe = backend_exe().ok_or("no backend binary: run through `cargo test -p backend` or set WALLS_LIVE_BACKEND")?;
            let mut cmd = root.command(&exe);
            cmd.args(["--port", "0"]).env("DUCKY_MCP_PUBLISH", "off").env("DUCKY_WORKFLOW_SCHEDULER", "off");
            // As `services`' backend: Ducky's data is the folder whose VM was set up.
            if let Some(data) = data_of(root) {
                crate::support::in_vm_data(&mut cmd, &data);
            }
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
            let mut guard = ChildGuard::spawn(&mut cmd).map_err(|e| format!("start {}: {e}", exe.display()))?;
            let stdin = guard.0.stdin.take();
            let stdout = guard.0.stdout.take().ok_or("no stdout")?;
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            });
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "the backend said no hello within 60 s".to_string())?;
                let Ok(hello) = serde_json::from_str::<Value>(&line) else { continue };
                if hello["t"] == "hello" {
                    let port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or(format!("hello without a port: {line}"))?;
                    svc::remember_mcp_token(port, &hello);
                    return Ok(Self { stdin, guard, port });
                }
            }
        }
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            drop(self.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && matches!(self.guard.0.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// A program as the sandbox tools take it: the test binary's copy inside the sandbox,
    /// only the `WALLS_LIVE_*` variables (the case root's HOME and TMP stay out), and a
    /// progress file moved into the work folder.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Program {
        pub program: String,
        pub args: Vec<String>,
        pub env: BTreeMap<String, String>,
        pub progress: Option<PathBuf>,
    }

    /// Rewrites `cmd` (made by [`JobSpec::command`] or [`net::loop_cmd`]) for the sandbox.
    pub fn rewrite(cmd: &Command, exe_in_sandbox: &Path, work: &Path) -> Program {
        let mut env = BTreeMap::new();
        let mut progress = None;
        for (k, v) in cmd.get_envs() {
            let (k, Some(v)) = (k.to_string_lossy().into_owned(), v) else { continue };
            if !k.starts_with("WALLS_LIVE_") {
                continue;
            }
            let mut v = v.to_string_lossy().into_owned();
            if k == "WALLS_LIVE_LOOP_PROGRESS" {
                let moved = work.join("walls-live").join(Path::new(&v).file_name().unwrap_or_default());
                v = moved.to_string_lossy().into_owned();
                progress = Some(moved);
            }
            env.insert(k, v);
        }
        Program { program: exe_in_sandbox.to_string_lossy().into_owned(), args: cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect(), env, progress }
    }

    /// `p` as one bash line run from the work folder: `VAR='v' walls-live/<exe> 'arg' ...`.
    pub fn bash_line(p: &Program, work: &Path) -> String {
        let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
        let exe = Path::new(&p.program).strip_prefix(work).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| p.program.clone()).replace('\\', "/");
        let env: Vec<String> = p.env.iter().map(|(k, v)| format!("{k}={}", q(&v.replace('\\', "/")))).collect();
        let args: Vec<String> = p.args.iter().map(|a| q(a)).collect();
        [env.join(" "), q(&exe), args.join(" ")].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ")
    }

    /// One chat's sandbox on a test backend.
    pub struct Link {
        backend: Backend,
        chat: Chat,
        pub work: PathBuf,
        pub folder: PathBuf,
        exe: PathBuf,
        secret_file: PathBuf,
        /// The sandbox is in a data folder other cases use too: cleared on the way out.
        shared: bool,
    }

    impl Link {
        fn open(root: &DataRoot, label: &str) -> Result<Self, String> {
            let backend = Backend::start(root)?;
            let conv_file = root.path().join(format!("{label}.conv"));
            let conv = fs::read_to_string(&conv_file).ok().filter(|c| !c.trim().is_empty()).unwrap_or_else(|| {
                let conv = svc::unique(&format!("walls-{label}"));
                let _ = fs::write(&conv_file, &conv);
                conv
            });
            let chat = Chat::open(backend.port, conv.trim())?;
            // No card waits for a person here (see `Chat::allow_everything`).
            chat.allow_everything(&app_data_of(root))?;
            let open = usable(chat.call("sandbox_open", json!({}), CALL)).map_err(|why| format!("sandbox_open refused: {why}"))?;
            let work = open.value["work"].as_str().map(PathBuf::from).ok_or_else(|| format!("sandbox_open named no work folder: {}", open.text))?;
            let folder = open.value["path"].as_str().map(PathBuf::from).or_else(|| work.parent().map(Path::to_path_buf)).ok_or("no sandbox folder")?;
            let me = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe = work.join("walls-live").join(me.file_name().unwrap_or_default());
            fs::create_dir_all(exe.parent().unwrap()).map_err(|e| e.to_string())?;
            if !exe.is_file() {
                fs::copy(&me, &exe).map_err(|e| format!("copy the test binary into the sandbox: {e}"))?;
            }
            Ok(Self { backend, chat, work, folder, exe, secret_file: app_data_of(root).join("run").join("local_secret"), shared: data_of(root).is_some() })
        }

        /// The agents' tool `CALLS[method]` names.
        fn call(&self, method: &str, args: Value) -> Result<Reply, String> {
            let tool = call_of(method);
            assert!(tool.starts_with("sandbox_"), "{method}: {tool} is not a tool");
            usable(self.chat.call(tool, args, CALL))
        }

        /// The same tool without the Broken panic: for cleanup on the way out of a case.
        fn quiet(&self, tool: &str, args: Value) -> Reply {
            self.chat.call(tool, args, CALL)
        }

        /// The panel method `CALLS[method]` names, as the Sandbox tab calls it.
        fn panel(&self, method: &str, args: Value) -> Result<Reply, String> {
            let name = call_of(method).strip_prefix("panel:").unwrap_or_else(|| panic!("{method} is not a panel method"));
            self.panel_named(name, args)
        }

        fn panel_named(&self, name: &str, args: Value) -> Result<Reply, String> {
            let mut headers = vec![("Content-Type", "application/json".to_string())];
            if let Ok(secret) = fs::read_to_string(&self.secret_file) {
                headers.push(("x-ducky-local-secret", secret.trim().to_string()));
            }
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.backend.port));
            let reply = match svc::http(addr, "POST", &format!("/__panel_api/{name}"), &headers, &json!({"args": args}).to_string(), CALL) {
                Err(e) => Reply { tool: name.into(), answer: Answer::Broken, text: svc::why(&e, CALL, &format!("panel method {name}")), value: Value::Null },
                Ok(r) if r.status == 404 => Reply { tool: name.into(), answer: Answer::Broken, text: r.body, value: Value::Null },
                Ok(r) => {
                    let value: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
                    let answer = if value["ok"] == true && value["result"]["ok"] != false { Answer::Ok } else if r.status < 400 { Answer::Refused } else { Answer::Broken };
                    Reply { tool: name.into(), answer, text: r.body, value }
                }
            };
            // As the tool calls are: a panel answer is in the log too.
            eprintln!("walls-live: panel {name} {args} -> {:?}: {}", reply.answer, reply.text.chars().take(600).collect::<String>());
            usable(reply)
        }

        /// The sandbox's record (`manifest.json` `events`), oldest first.
        fn events(&self) -> Vec<Value> {
            let text = fs::read_to_string(self.folder.join("manifest.json")).unwrap_or_default();
            serde_json::from_str::<Value>(&text).ok().and_then(|v| v["events"].as_array().cloned()).unwrap_or_default()
        }

        fn program(&self, cmd: &Command) -> Program {
            rewrite(cmd, &self.exe, &self.work)
        }

        fn launch(&self, method: &str, name: &str, p: &Program, memory_mb: u64) -> Result<i64, String> {
            let args = json!({"program": p.program, "args": p.args, "env": p.env, "name": name, "memory_mb": memory_mb.max(64)});
            let r = self.call(method, args)?;
            r.value["pid"].as_i64().ok_or_else(|| format!("Broken: {}: no pid in {}", r.tool, r.text))
        }

        fn background(&self, method: &str, line: String, image: &str) -> Result<String, String> {
            let r = self.call(method, json!({"command": line, "background": true, "image": image}))?;
            r.value["session_id"].as_str().map(String::from).ok_or_else(|| format!("Broken: {}: no session_id in {}", r.tool, r.text))
        }

        fn app_alive(&self, method: &str, pid: i64) -> (bool, String) {
            match self.call(method, json!({"pid": pid})) {
                Ok(r) => (r.value["alive"] == true || r.value["ok"] == true, r.text),
                Err(why) => (false, why),
            }
        }

        fn run_alive(&self, method: &str, session: &str) -> (bool, String) {
            match self.call(method, json!({"session_id": session})) {
                Ok(r) => (r.value["running"] == true, r.text),
                Err(why) => (false, why),
            }
        }
    }

    impl Drop for Link {
        fn drop(&mut self) {
            let _ = self.quiet("sandbox_stop", json!({"pid": 0}));
            if self.shared {
                let _ = self.quiet("sandbox_clear", json!({}));
            }
        }
    }

    fn named(events: &[Value], name: &str, pid: Option<i64>) -> Vec<Value> {
        events.iter().filter(|e| e["name"].as_str() == Some(name) || (pid.is_some() && e["pid"].as_i64() == pid)).cloned().collect()
    }

    /// An event kind as the cases read it.
    pub fn normal_kind(kind: &str) -> String {
        let k = kind.to_ascii_lowercase();
        if k.contains("lower") || k.contains("priority") {
            "lowered".into()
        } else if k.contains("stop") || k.contains("exit") || k.contains("kill") {
            "stopped".into()
        } else if k.contains("start") || k.contains("launch") {
            "start".into()
        } else {
            k
        }
    }

    fn reason_of(event: &Value) -> String {
        ["reason", "why", "sentence", "message", "error"].iter().find_map(|k| event[*k].as_str().map(String::from)).unwrap_or_else(|| event.to_string())
    }

    // ------------------------------------------------------------ Budgets

    enum Handle {
        App(i64),
        Run(String),
        /// A job of an earlier session (history only).
        Gone,
    }

    struct RJob {
        name: String,
        service: String,
        handle: Handle,
    }

    struct RealBudgets {
        link: Link,
        jobs: Vec<RJob>,
        jobs_file: PathBuf,
    }

    pub fn budgets(root: &DataRoot) -> Result<Box<dyn Budgets>, String> {
        let link = Link::open(root, "caps")?;
        let jobs_file = root.path().join("caps.jobs");
        let jobs = fs::read_to_string(&jobs_file).unwrap_or_default().lines().filter_map(|l| l.split_once('\t')).map(|(n, s)| RJob { name: n.into(), service: s.into(), handle: Handle::Gone }).collect();
        Ok(Box::new(RealBudgets { link, jobs, jobs_file }))
    }

    /// The `sandbox_set_budget` fields of one row (`sandbox/settings.rs`).
    pub fn budget_keys(pool: Pool) -> (&'static str, &'static str) {
        match pool {
            Pool::Containers => ("sandbox_memory_budget_gb", "sandbox_cpu_budget"),
            Pool::Clusters => ("sandbox_cluster_memory_gb", "sandbox_cluster_cpu_budget"),
            Pool::Apps => ("sandbox_apps_memory_gb", "sandbox_apps_cpu_budget"),
        }
    }

    pub fn pool_key(pool: Pool) -> &'static str {
        match pool {
            Pool::Containers => "containers",
            Pool::Clusters => "clusters",
            Pool::Apps => "apps",
        }
    }

    /// A container job's load in busybox: `threads - 1` busy loops and `load_mb` of real RSS
    /// held by `awk` (unique 1 MB strings in an array, then `sleep 120`).
    pub fn container_line(job: &JobSpec) -> String {
        let spin = (1..job.threads.max(1)).map(|_| "yes >/dev/null & ").collect::<String>();
        format!(
            "sh -c '{spin}awk -v n={} \"BEGIN {{ b = sprintf(\\\"%1048576s\\\", \\\"\\\"); for (i = 0; i < n; i++) a[i] = b i; system(\\\"sleep 120\\\") }}\"'",
            job.load_mb
        )
    }

    impl RealBudgets {
        fn limits(&self, method: &str) -> Value {
            match self.link.call(method, json!({})) {
                Ok(r) => r.value,
                Err(why) => panic!("Broken: {}: refused a plain read: {why}", call_of(method)),
            }
        }
        fn job(&self, id: JobId) -> &RJob {
            &self.jobs[id as usize]
        }
    }

    impl Budgets for RealBudgets {
        fn pc(&self) -> (u64, u32) {
            // The MB Windows, Linux or macOS reports, as the product reads it: a 16 GB PC reports
            // a little less than 16,384 MB, and a quarter of a rounded number would be over the rule.
            let mb = svc::total_memory_mb().unwrap_or_else(|| panic!("Broken: Budgets::pc: this PC's memory is unreadable"));
            (mb, std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1))
        }
        fn hold(&self, _: Pool) -> Option<Hold> {
            let v = self.limits("Budgets::hold");
            match v["caps"].as_str() {
                Some("total") => Some(Hold::Os),
                Some(_) => Some(Hold::Watchdog),
                None => panic!("Broken: sandbox_limits: no `caps` level in {v}"),
            }
        }
        fn cap(&self, pool: Pool) -> Cap {
            let v = self.limits("Budgets::cap");
            let row = &v["budgets"][pool_key(pool)];
            let memory_mb = row["memory_mb"].as_u64().unwrap_or_else(|| panic!("Broken: sandbox_limits: no budgets.{}.memory_mb in {v}", pool_key(pool)));
            Cap { memory_mb, cores: row["cpus"].as_f64().map(|c| c.ceil() as u32).unwrap_or(0) }
        }
        fn set(&mut self, pool: Pool, cap: Cap) -> Result<(), String> {
            let (mem, cpu) = budget_keys(pool);
            let gb = cap.memory_mb as f64 / 1024.0;
            let r = self.link.panel("Budgets::set", json!({"patch": {mem: gb, cpu: cap.cores}}))?;
            // The call's own answer: an ok that kept other values than the ones sent is a failure.
            let after = [&r.value["result"]["after"], &r.value["after"]].into_iter().find(|v| v.is_object()).cloned().unwrap_or(Value::Null);
            let kept = |key: &str, want: f64| after[key].as_f64().is_some_and(|got| (got - want).abs() < 1e-9);
            if !(kept(mem, gb) && kept(cpu, f64::from(cap.cores))) {
                return Err(format!("sandbox_set_budget answered ok, but its `after` is not what was sent ({mem}={gb}, {cpu}={}): {}", cap.cores, r.text));
            }
            Ok(())
        }
        fn settable(&self) -> Settable {
            // The source `sandbox_set_budget` checks a patch against (`settings_schema`'s min and max).
            let schema = backend::tools::panel::settings_schema::schema();
            let (mem, cpu) = budget_keys(Pool::Containers);
            let range = |key: &str| {
                let field = &schema["fields"][key];
                match (field["min"].as_f64(), field["max"].as_f64()) {
                    (Some(lo), Some(hi)) => (lo as u64, hi as u64),
                    _ => panic!("Broken: Budgets::settable: the settings schema states no range for {key}: {field}"),
                }
            };
            Settable { gb: range(mem), cores: range(cpu) }
        }
        fn awake(&mut self) -> Result<(), String> {
            let began = Instant::now();
            let session = self.link.background("Budgets::start(containers)", "true".into(), "busybox:1.36")?;
            while self.link.run_alive("Budgets::outcome(containers)", &session).0 {
                if began.elapsed() > backend::sandbox::vm::JOB_WAKE_WAIT + CALL {
                    return Err(format!("a container that does nothing had not ended after {:?}", began.elapsed()));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            eprintln!("walls-live: containers ran after {:?}", began.elapsed());
            Ok(())
        }
        fn start(&mut self, job: &JobSpec, root: &DataRoot) -> Result<JobId, String> {
            let name = format!("{}-{}", job.service, self.jobs.len());
            let handle = match job.pool {
                Pool::Apps => Handle::App(self.link.launch("Budgets::start(apps)", &name, &self.link.program(&job.command(root)), job.want_mb)?),
                // `want_mb` is not sent: `sandbox_run` has no argument for a job's memory need.
                _ => Handle::Run(self.link.background("Budgets::start(containers)", container_line(job), "busybox:1.36")?),
            };
            self.jobs.push(RJob { name: name.clone(), service: job.service.clone(), handle });
            let lines: String = self.jobs.iter().map(|j| format!("{}\t{}\n", j.name, j.service)).collect();
            let _ = fs::write(&self.jobs_file, lines);
            Ok((self.jobs.len() - 1) as JobId)
        }
        fn outcome(&self, id: JobId) -> Outcome {
            let j = self.job(id);
            let (alive, text) = match &j.handle {
                Handle::App(pid) => self.link.app_alive("Budgets::outcome(apps)", *pid),
                Handle::Run(s) => self.link.run_alive("Budgets::outcome(containers)", s),
                Handle::Gone => (false, "an earlier session's job".into()),
            };
            if alive {
                return Outcome::Running;
            }
            let why: Vec<String> = named(&self.link.events(), &j.name, None).iter().map(reason_of).collect();
            Outcome::Stopped(format!("{text} {}", why.join(" ")))
        }
        fn priority_lowered(&self, id: JobId) -> bool {
            named(&self.link.events(), &self.job(id).name, None).iter().any(|e| normal_kind(e["kind"].as_str().unwrap_or_default()) == "lowered")
        }
        fn stop(&mut self, id: JobId) -> Result<(), String> {
            match &self.job(id).handle {
                Handle::App(pid) => self.link.call("Budgets::stop(apps)", json!({"pid": pid})).map(drop),
                Handle::Run(session) => self.link.call("Budgets::stop(containers)", json!({"session_id": session})).map(drop),
                Handle::Gone => Ok(()),
            }
        }
        fn usage_by_service(&self) -> Vec<(String, u64)> {
            let stats = self.link.call("Budgets::usage_by_service", json!({})).unwrap_or_else(|why| panic!("Broken: sandbox_stats refused a plain read: {why}"));
            let mut out = Vec::new();
            for j in &self.jobs {
                let mut rows = Vec::new();
                svc::collect_rows(&stats.value, &j.name, &mut rows);
                let mb = rows.iter().find_map(|r| ["memory_mb", "rss_mb", "mem_mb"].iter().find_map(|k| r[*k].as_f64())).unwrap_or(0.0);
                if !rows.is_empty() {
                    out.push((j.service.clone(), mb.round() as u64));
                }
            }
            out
        }
        fn shutdown(&mut self) -> Vec<JobId> {
            let running: Vec<JobId> = (0..self.jobs.len() as JobId)
                .filter(|&id| match &self.jobs[id as usize].handle {
                    Handle::App(pid) => self.link.quiet("sandbox_look", json!({"pid": pid})).value["ok"] == true,
                    Handle::Run(s) => self.link.quiet("sandbox_output", json!({"session_id": s})).value["running"] == true,
                    Handle::Gone => false,
                })
                .collect();
            let _ = self.link.quiet(call_of("Budgets::shutdown"), json!({"pid": 0}));
            running
        }
        fn history(&self) -> Vec<Event> {
            let events = self.link.events();
            let mut out = Vec::new();
            for (id, j) in self.jobs.iter().enumerate() {
                let key = match &j.handle {
                    Handle::Run(session) => session.as_str(),
                    _ => j.name.as_str(),
                };
                for e in named(&events, key, None) {
                    out.push(Event { job: id as JobId, service: j.service.clone(), kind: normal_kind(e["kind"].as_str().unwrap_or_default()), reason: reason_of(&e) });
                }
            }
            out
        }
        fn kill_outside(&mut self, id: JobId) -> Result<(), String> {
            match &self.job(id).handle {
                Handle::App(pid) => backend::proc::terminate_tree(*pid, &self.job(id).name).then_some(()).ok_or_else(|| format!("could not end pid {pid}")),
                Handle::Run(session) => self.link.call("Budgets::stop(containers)", json!({"session_id": session})).map(drop),
                Handle::Gone => Ok(()),
            }
        }
        fn deadline(&self) -> Duration {
            // Two strikes of the watchdog's 5 s tick, its container look every 15 s, and margin.
            Duration::from_secs(60)
        }
        fn tick(&mut self) {
            std::thread::sleep(Duration::from_secs(1));
        }
        fn observe(&mut self, _: Duration) -> Result<Observed, String> {
            broken("Budgets::observe")
        }
    }

    // ------------------------------------------------------------ Guards

    enum GHandle {
        App(i64, String),
        Run(String),
        Mcp(Arc<Mutex<Option<Reply>>>, #[allow(dead_code)] String),
        /// Held only so the client is killed when the session ends.
        Client(#[allow(dead_code)] ChildGuard),
    }

    struct RealGuards {
        link: Link,
        progs: Vec<(GHandle, Option<PathBuf>)>,
    }

    pub fn guards(root: &DataRoot) -> Result<Box<dyn Guards>, String> {
        let link = Link::open(root, "sockets")?;
        let conv = link.folder.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let _ = link.panel_named("walls_allow_local", json!({"conv_id": conv, "on": true}));
        Ok(Box::new(RealGuards { link, progs: Vec::new() }))
    }

    impl Guards for RealGuards {
        fn version(&self) -> String {
            app_version()
        }
        fn counts_sockets(&self) -> bool {
            cfg!(windows)
        }
        fn cap(&self) -> usize {
            backend::sandbox::programs::SOCKET_CAP
        }
        fn has_vm(&self) -> bool {
            true
        }
        fn start(&mut self, kind: Kind, cmd: Command, _: &DataRoot) -> Result<Id, String> {
            let p = self.link.program(&cmd);
            let name = format!("loop-{}", self.progs.len());
            let handle = match kind {
                Kind::App => GHandle::App(self.link.launch("Guards::start(app)", &name, &p, 1024)?, name),
                Kind::Terminal => GHandle::Run(self.link.background("Guards::start(terminal)", bash_line(&p, &self.link.work), "")?),
                Kind::Mcp => {
                    let answer = Arc::new(Mutex::new(None));
                    let (chat, out, tool) = (self.link.chat.clone(), Arc::clone(&answer), call_of("Guards::start(mcp)"));
                    let args = json!({"command": p.program, "args": p.args, "env": p.env, "list_tools": true});
                    std::thread::spawn(move || *out.lock().unwrap() = Some(chat.call(tool, args, CALL)));
                    GHandle::Mcp(answer, name)
                }
                Kind::Box(_) => broken("Guards::start(box)"),
                Kind::Client => {
                    let mut cmd = cmd;
                    GHandle::Client(ChildGuard::spawn(cmd.stdout(Stdio::null()).stderr(Stdio::null())).map_err(|e| e.to_string())?)
                }
            };
            self.progs.push((handle, p.progress.filter(|_| !matches!(kind, Kind::Client))));
            Ok((self.progs.len() - 1) as Id)
        }
        fn alive(&self, id: Id) -> bool {
            match &self.progs[id as usize].0 {
                GHandle::App(pid, _) => self.link.app_alive("Guards::alive(app)", *pid).0,
                GHandle::Run(s) => self.link.run_alive("Guards::alive(terminal)", s).0,
                GHandle::Mcp(answer, _) => answer.lock().unwrap().is_none(),
                GHandle::Client(_) => true,
            }
        }
        fn shell_alive(&self, _: Id) -> bool {
            self.link.call("Guards::shell_alive", json!({"command": "echo walls-live-shell"})).is_ok_and(|r| r.out().contains("walls-live-shell"))
        }
        fn record(&self, id: Id) -> Vec<String> {
            let (name, pid) = match &self.progs[id as usize].0 {
                GHandle::App(pid, name) => (name.clone(), Some(*pid)),
                GHandle::Mcp(_, _) => (String::new(), None),
                _ => (String::new(), None),
            };
            let events = self.link.events();
            let mine = if name.is_empty() { events } else { named(&events, &name, pid) };
            mine.iter().filter_map(|e| e["kind"].as_str().map(String::from)).collect()
        }
        fn notice(&self, _: Id) -> Option<String> {
            let r = self.link.call("Guards::notice", json!({})).ok()?;
            let mut texts = Vec::new();
            collect_strings(&r.value, &mut texts);
            texts.into_iter().rfind(|t| t.contains("network sockets"))
        }
        fn mcp_call(&mut self, id: Id) -> String {
            match &self.progs[id as usize].0 {
                GHandle::Mcp(answer, _) => answer.lock().unwrap().as_ref().map(|r| r.text.clone()).unwrap_or_default(),
                _ => panic!("program {id} is not an MCP server"),
            }
        }
        fn pc_sockets(&self) -> usize {
            backend::sandbox::programs::sockets_by_pid().values().sum()
        }
        fn box_http(&mut self, _: &str) -> Result<(), String> {
            broken("Guards::box_http")
        }
        fn forward(&mut self, _: &DataRoot) -> Result<String, String> {
            broken("Guards::forward")
        }
        fn relay(&self) -> (usize, usize) {
            broken("Guards::relay")
        }
        fn hidden_copy(&mut self, root: &DataRoot, for_: Duration) -> Result<(usize, String), String> {
            let exe = std::env::var_os("WALLS_LIVE_HIDDEN_COPY").map(PathBuf::from).filter(|p| p.is_file());
            let Some(exe) = exe else { panic!("Broken: Guards::hidden_copy: set WALLS_LIVE_HIDDEN_COPY to the hidden-copy build (S9.29 point 7)") };
            let copy = ChildGuard::spawn(root.command(&exe).stdout(Stdio::null()).stderr(Stdio::null())).map_err(|e| e.to_string())?;
            std::thread::sleep(for_);
            let procs = backend::proc::table();
            let counts = backend::sandbox::programs::sockets_by_pid();
            let held = backend::sandbox::programs::tree_sockets(&backend::proc::tree(&procs, copy.id() as i64), &counts);
            drop(copy);
            let mut log = String::new();
            collect_logs(&app_data_of(root), 4, &mut log);
            Ok((held, log))
        }
        fn stop_all(&mut self) {
            let _ = self.link.quiet(call_of("Guards::stop_all"), json!({"pid": 0}));
            self.progs.clear();
        }
        fn progress_file(&self, id: Id) -> Option<PathBuf> {
            self.progs[id as usize].1.clone()
        }
    }

    fn collect_strings(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
            Value::Object(m) => m.values().for_each(|x| collect_strings(x, out)),
            _ => {}
        }
    }

    /// Every `.log` under `dir` (a few levels), for the hidden copy's guard lines.
    fn collect_logs(dir: &Path, depth: usize, out: &mut String) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() && depth > 0 {
                collect_logs(&path, depth - 1, out);
            } else if path.extension().is_some_and(|e| e == "log") {
                out.push_str(&fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }

    // ------------------------------------------------------------ offline checks

    mod checks {
        use super::*;

        /// Every method of both seams, as [`CALLS`] names them.
        const SEAM: &[&str] = &[
            "Budgets::pc", "Budgets::hold", "Budgets::cap", "Budgets::set", "Budgets::start", "Budgets::outcome", "Budgets::priority_lowered",
            "Budgets::stop", "Budgets::usage_by_service", "Budgets::shutdown", "Budgets::history", "Budgets::kill_outside", "Budgets::observe",
            "Guards::version", "Guards::counts_sockets", "Guards::cap", "Guards::has_vm", "Guards::start", "Guards::alive", "Guards::shell_alive",
            "Guards::record", "Guards::notice", "Guards::mcp_call", "Guards::pc_sockets", "Guards::box_http", "Guards::forward", "Guards::relay",
            "Guards::hidden_copy", "Guards::stop_all",
        ];
        const CONTRACT: &str = include_str!("../../../../../ducky_app/backend/tools/tool_contract.json");
        const CATALOG: &str = include_str!("../../src/mcp/catalog.rs");
        const PANEL: &str = include_str!("../../src/sandbox/panel.rs");

        #[test]
        fn each_seam_call_maps_to_one_named_product_call() {
            for method in SEAM {
                let rows: Vec<&(&str, &str)> = CALLS.iter().filter(|(m, _)| *m == *method || m.starts_with(&format!("{method}("))).collect();
                assert!(!rows.is_empty(), "{method} makes no product call");
                for (m, call) in rows {
                    let known = if let Some(p) = call.strip_prefix("panel:") {
                        PANEL.contains(&format!("\"{p}\" =>"))
                    } else if call.starts_with("sandbox_") {
                        CONTRACT.contains(&format!("\"{call}\"")) || CATALOG.contains(&format!("name: \"{call}\""))
                    } else {
                        ["file:", "local:", "none:"].iter().any(|k| call.starts_with(k) && call.len() > k.len() + 3)
                    };
                    assert!(known, "{m}: {call} is not a product call on main");
                    assert!(!call.contains('|'), "{m}: one call per row");
                }
            }
            for (m, _) in CALLS {
                assert!(SEAM.iter().any(|s| m == s || m.starts_with(&format!("{s}("))), "{m} is no seam method");
            }
        }

        #[test]
        fn an_unknown_tool_reads_as_broken_never_a_refusal() {
            let unknown = Reply::from_rpc("sandbox_limits", &json!({"result": {"content": [{"type": "text", "text": "Unknown tool: sandbox_limits"}], "isError": true}}));
            let why = std::panic::catch_unwind(|| usable(unknown)).unwrap_err();
            assert!(why.downcast_ref::<String>().is_some_and(|w| w.starts_with("Broken: sandbox_limits")), "{why:?}");
            let unsupported = Reply::from_rpc("sandbox_limits", &json!({"result": {"content": [{"type": "text", "text": "{\"ok\": false, \"code\": \"unsupported\", \"error\": \"no LimitsHost\"}"}]}}));
            assert!(std::panic::catch_unwind(|| usable(unsupported)).is_err(), "unsupported is Broken");
            let refused = Reply::from_rpc("sandbox_run", &json!({"result": {"content": [{"type": "text", "text": "{\"ok\": false, \"error\": \"the containers budget is full\"}"}]}}));
            assert_eq!(usable(refused).unwrap_err(), "{\"ok\": false, \"error\": \"the containers budget is full\"}");
            let none = std::panic::catch_unwind(|| broken("Budgets::observe")).unwrap_err();
            assert!(none.downcast_ref::<String>().is_some_and(|w| w.starts_with("Broken: Budgets::observe: no reading")), "{none:?}");
            assert!(std::panic::catch_unwind(|| call_of("Budgets::nothing")).is_err());
        }

        #[test]
        fn programs_reach_the_sandbox_without_the_roots_folders() {
            let root = DataRoot::new("link-rewrite").unwrap();
            let work = root.path().join("sandbox").join("work");
            let exe = work.join("walls-live").join("walls_live.exe");
            let (cmd, _) = net::loop_cmd(&root, "app", net::LOOP_MAX, net::LOOP_SECS, None);
            let p = rewrite(&cmd, &exe, &work);
            assert_eq!(p.program, exe.to_string_lossy());
            assert!(p.env.keys().all(|k| k.starts_with("WALLS_LIVE_")), "{:?}", p.env);
            assert_eq!(p.env["WALLS_LIVE_LOOP_MAX"], "4000");
            assert_eq!(p.env["WALLS_LIVE_LOOP_SECS"], "20");
            let progress = p.progress.clone().unwrap();
            assert!(progress.starts_with(&work) && p.env["WALLS_LIVE_LOOP_PROGRESS"] == progress.to_string_lossy());
            assert!(p.args.iter().any(|a| a.ends_with("::loop_child")));
            let line = bash_line(&p, &work);
            assert!(line.contains("'walls-live/walls_live.exe'") && line.contains("WALLS_LIVE_LOOP_MAX='4000'"), "{line}");
            let hog = rewrite(&JobSpec::new(Pool::Apps, "web", 256, 64, 2).command(&root), &exe, &work);
            assert_eq!((hog.env["WALLS_LIVE_HOG_MB"].as_str(), hog.progress), ("64", None));
        }

        #[test]
        fn budgets_and_loads_use_the_products_names() {
            assert_eq!(budget_keys(Pool::Containers), ("sandbox_memory_budget_gb", "sandbox_cpu_budget"));
            for pool in [Pool::Containers, Pool::Clusters, Pool::Apps] {
                let (mem, cpu) = budget_keys(pool);
                assert!(PANEL.contains("sandbox_set_budget") && include_str!("../../src/sandbox/settings.rs").contains(mem) && include_str!("../../src/sandbox/settings.rs").contains(cpu));
                assert!(include_str!("../../src/sandbox/vm/limits.rs").contains(&format!("\"{}\"", pool_key(pool))));
            }
            let line = container_line(&JobSpec::new(Pool::Containers, "c", 256, 512, 3));
            assert_eq!(line.matches("yes >/dev/null &").count(), 2);
            assert!(line.contains("awk -v n=512 ") && line.contains("sleep 120"), "{line}");
            assert_eq!(normal_kind("stopped_sockets"), "stopped");
            assert_eq!(normal_kind("lowered_priority"), "lowered");
        }

        #[test]
        fn the_version_is_this_builds_and_the_old_build_rule_stays() {
            let v = app_version();
            assert!(v.split('.').count() >= 3 && v != "0", "{v}");
            assert!(net::newer_than(&v, net::OLDEST_GUARDED), "this tree is {v}: the loop cases would refuse to run");
            assert_eq!(net::loop_bound(Some(u32::MAX), Some(u64::MAX)), (4000, Duration::from_secs(20)));
        }

        #[test]
        fn no_seam_answers_not_connected_any_more() {
            let source = include_str!("resources.rs");
            let needle = ["not", "connected:"].join(" ");
            assert!(!source.contains(&needle), "a product() still answers {needle}");
        }
    }
}
