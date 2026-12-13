//! Budget enforcement cases (S9.15 and S9.20): caps per row, service attribution, the
//! low-priority fallback where the OS can't hold a cap, shutdown and retained history.
//!
//! Mounted as the `caps` module (`#[path = "walls_live/resources.rs"] mod caps;` in
//! `walls_live.rs`), so the step filters find the live cases:
//!
//! | step | filters | cases |
//! |---|---|---|
//! | S9.15 | `caps::container_`, `caps::budget_` | [`LIVE_CASES`] with those prefixes |
//! | S9.20 | `caps::watchdog_`, `caps::apps_`, `caps::cost_` | [`LIVE_CASES`] with those prefixes (`cost_` belongs to the cost owner) |
//!
//! Every scenario is written once against [`Budgets`] and returns `Err(why)` on a wrong
//! outcome. The plain `cargo test` runs each one on [`Model`] (a fixture) and on a broken
//! model that must make it fail; the `#[ignore]` live cases run it on the product through
//! [`product`], which the budgets owners (S6.13, S6.14, S8.31, S8.32) connect.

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
            for filter in step.filters.iter().filter(|f| !f.ends_with("cost_")) {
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
