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

/// The product's budgets for `root`. ponytail: not connected until the budgets owners
/// land their API; every live case fails here with the reason, never passes empty.
pub fn product(_root: &DataRoot) -> Result<Box<dyn Budgets>, String> {
    Err("budgets API not connected: the S6.13/S6.14/S8.31/S8.32 owners wire `caps::product` to it".into())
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
    let row = Cap { memory_mb: 3072, cores: 3 };
    b.set(Pool::Containers, row)?;
    check(b.cap(Pool::Containers) == row, || format!("containers row reads {:?}, set {row:?}", b.cap(Pool::Containers)))?;
    check(b.cap(Pool::Apps) == apps && b.cap(Pool::Clusters) == clusters, || "changing one row moved another".into())?;
    let refused = b.set(Pool::Containers, Cap { memory_mb: 3072, cores: 65 });
    check(refused.is_err(), || "65 cores was accepted (range is 1-64)".into())?;
    check(b.cap(Pool::Containers) == row, || "a refused change still changed the row".into())
}

/// Only the over-budget job stops, within the deadline, with a memory reason.
fn over_cap_stops_alone(pool: Pool, b: &mut dyn Budgets, root: &DataRoot) -> Result<(), String> {
    b.set(pool, Cap { memory_mb: 1024, cores: 2 })?;
    let calm = b.start(&JobSpec::new(pool, "calm", 256, 64, 1), root)?;
    let hog = b.start(&JobSpec::new(pool, "hog", 256, 768, 1), root)?;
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
    let first = b.start(&JobSpec::new(Pool::Containers, "first", 400, 64, 1), root)?;
    let second = JobSpec::new(Pool::Containers, "second", 400, 64, 1);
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

/// One live case: own data root, the product, skips for pools this PC can't hold, and
/// a shutdown on the way out (also when the scenario fails).
fn live(name: &str, pools: &[Pool], scenario: Scenario) {
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let root = DataRoot::new(name).expect("data root");
    let mut session = Session(product(&root).unwrap_or_else(|why| panic!("{name}: {why}")));
    for &pool in pools {
        match session.0.hold(pool) {
            Some(_) => {}
            None if pool == Pool::Apps => panic!("{name}: nothing holds the apps budget on this PC (no PC without limits)"),
            None => return eprintln!("walls-live: skipped, this PC can't hold the {pool:?} budget"),
        }
    }
    scenario(&mut *session.0, &root, &product).unwrap_or_else(|why| panic!("{name}: {why}"));
}

/// Shuts the budgets down when dropped, so a failing case leaves no job behind.
struct Session(Box<dyn Budgets>);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

macro_rules! live_cases {
    ($($name:ident: [$($pool:ident),*] => $scenario:ident;)*) => {$(
        #[test]
        #[ignore]
        fn $name() {
            live(stringify!($name), &[$(Pool::$pool),*], $scenario);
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
        Ok(Observed { engine_starts_per_minute: vec![per_minute as u32; minutes as usize], engine_calls: ticks as u32, ticks: ticks as u32, backend_cpu: Duration::from_millis(5) * ticks as u32 })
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
    let mut session = Session(open(&root)?);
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
            let mut session = Session(Model::open(&root, None, Hold::Os).unwrap());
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
        assert_eq!(expected_automatic(Pool::Containers, 65536, 32), Cap { memory_mb: 8192, cores: 16 });
        assert_eq!(expected_automatic(Pool::Clusters, 65536, 32), Cap { memory_mb: 4096, cores: 2 });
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
    }

    /// The product's guards. ponytail: not connected until the sandbox owners (S8.53,
    /// S3.12) wire it; every live case fails here, never passes empty.
    pub fn product(_root: &DataRoot) -> Result<Box<dyn Guards>, String> {
        Err("loop guards not connected: the S8.53/S3.12 owners wire `caps::net::product` to the walled sandbox".into())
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
        not_at_bound(&file)?;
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
        not_at_bound(&file)?;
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
        not_at_bound(&file)?;
        let notice = stopped_with_notice(g, id)?;
        let sentence = notice.split(". ").next().unwrap_or(&notice).trim_start_matches("[Sandbox] ");
        let answer = g.mcp_call(id);
        check(answer.contains(sentence), || format!("sandbox_mcp answered {answer:?}, not the notice's sentence {sentence:?}"))
    }

    fn check_under_cap_left_alone(g: &mut dyn Guards, root: &DataRoot) -> Result<(), String> {
        guarded(g)?;
        let (cmd, file) = loop_cmd(root, "calm", LOOP_RATE, 17, None);
        let id = g.start(Kind::App, cmd, root)?;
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
