//! Restart and idle cost (S9.26): repeated create, update, stop and remove cycles, idle exit,
//! leak attribution, bounded history, budgets and cleanup. Fixture and driver cases need no
//! engine; the `soak_live_*` cases (ignored, final test phase only) drive Ducky itself: its
//! backend, image runs, idle stop and inventory (see the live section).
//!
//! Filters: see `FILTERS` (`cargo test -p backend --test desktop_cases soak_`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::support::*;

/// Every filter the harness runs; `soak_filters_each_match_cases` rejects a zero-test match.
pub const FILTERS: &[&str] = &["soak_", "soak_judge_", "soak_idle_", "soak_store_", "soak_budget_", "soak_driver_", "soak_live_"];
pub const CYCLES: usize = 50;
/// The VM's kept job answers cap: mirrors the private `KEPT_ANSWERS` at `src/sandbox/vm/client.rs`.
pub const KEPT_ANSWERS: usize = 256;
/// Kept answers one restart cycle surely makes: per image run its `run-image-<name>` job and
/// its stop's `rm` job, two runs a cycle (`ducky_cycles`). The inventory's `ps` jobs and an
/// occasional `inspect` only fill the cap sooner.
pub const ANSWERS_PER_CYCLE: usize = 4;
/// Unjudged cycles first, so Ducky's bounded histories are full before judging starts:
/// 256 / 4 = 64, plus 5. `DUCKY_SOAK_WARMUP` overrides it; fewer is partial, never a pass.
pub const WARMUP: usize = KEPT_ANSWERS.div_ceil(ANSWERS_PER_CYCLE) + 5;
/// First and last ten settled samples are compared.
pub const WARM: usize = 10;
/// Unexplained settled backend growth allowed after warmup.
pub const LEAK_BYTES: u64 = 32 << 20;
/// Disk growth left after measured cache and retained data are taken out.
pub const DISK_SLACK: u64 = 1 << 20;
/// The VM must be gone by the idle grace plus this.
pub const IDLE_EXTRA: Duration = Duration::from_secs(60);
pub const HISTORY_WINDOW: Duration = Duration::from_secs(24 * 3600);
pub const GIB: u64 = 1 << 30;

/// One settled sample. VM memory is tracked apart from the backend's.
#[derive(Clone, Debug, Default)]
pub struct Sample {
    pub at: Duration,
    pub backend_bytes: u64,
    pub vm_bytes: u64,
    pub cores: f64,
    pub processes: u64,
    pub handles: u64,
    pub threads: u64,
    /// The threads by name, on Linux what is open too (evidence only, not judged): says which
    /// one a count more is.
    pub thread_names: String,
    pub disk_bytes: u64,
    /// Measured cache: excluded from disk growth.
    pub cache_bytes: u64,
    /// Explicitly saved data: excluded from disk growth.
    pub retained_bytes: u64,
    /// Owned job, container and volume IDs alive at this sample.
    pub owned: Vec<String>,
    pub vm_running: bool,
    /// Seconds each `sandbox_stop` of this cycle took (Ducky driver; evidence only, not judged).
    pub stops_s: Vec<f64>,
}

impl Sample {
    fn unexplained_disk(&self) -> u64 {
        self.disk_bytes.saturating_sub(self.cache_bytes + self.retained_bytes)
    }

    fn to_json(&self) -> Value {
        json!({"at_s": self.at.as_secs_f64(), "backend": self.backend_bytes, "vm": self.vm_bytes, "cores": self.cores,
            "processes": self.processes, "handles": self.handles, "threads": self.threads, "thread_names": self.thread_names, "disk": self.disk_bytes,
            "cache": self.cache_bytes, "retained": self.retained_bytes, "owned": self.owned, "vm_running": self.vm_running,
            "stops_s": self.stops_s})
    }
}

#[derive(Debug, PartialEq)]
pub enum Finding {
    /// A shortened run is partial, never a pass.
    TooShort { have: usize, need: usize },
    Growth { what: &'static str, first: u64, last: u64 },
    /// Rises every sample even below the threshold: investigate.
    Monotonic(&'static str),
    VmGrowth { first: u64, last: u64 },
    Orphan(String),
    Duplicate(String),
    VmLeft,
}

fn med(v: impl Iterator<Item = u64>) -> u64 {
    let mut v: Vec<u64> = v.collect();
    v.sort_unstable();
    v[v.len() / 2]
}

/// Judges a run's settled samples; `saved` are IDs the run kept on purpose. Empty = clean.
pub fn judge(s: &[Sample], saved: &[&str]) -> Vec<Finding> {
    let need = 2 * WARM;
    if s.len() < need {
        return vec![Finding::TooShort { have: s.len(), need }];
    }
    let (first, last) = (&s[..WARM], &s[s.len() - WARM..]);
    let pair = |f: fn(&Sample) -> u64| (med(first.iter().map(f)), med(last.iter().map(f)));
    let mut out = Vec::new();
    type Measure = fn(&Sample) -> u64;
    let sized: [(&'static str, Measure, u64); 2] =
        [("backend memory", |x| x.backend_bytes, LEAK_BYTES), ("disk", Sample::unexplained_disk, DISK_SLACK)];
    for (what, f, slack) in sized {
        let (a, b) = pair(f);
        if b.saturating_sub(a) > slack {
            out.push(Finding::Growth { what, first: a, last: b });
        } else if b > a && s.windows(2).all(|w| f(&w[0]) <= f(&w[1])) {
            out.push(Finding::Monotonic(what));
        }
    }
    let counts: [(&'static str, Measure); 3] =
        [("processes", |x| x.processes), ("handles", |x| x.handles), ("threads", |x| x.threads)];
    for (what, f) in counts {
        let peak = first.iter().map(f).max().unwrap_or_default();
        let (_, b) = pair(f);
        if b > peak {
            out.push(Finding::Growth { what, first: peak, last: b });
        }
    }
    let (a, b) = pair(|x| x.vm_bytes);
    if b.saturating_sub(a) > LEAK_BYTES {
        out.push(Finding::VmGrowth { first: a, last: b });
    }
    let mut dups = BTreeSet::new();
    for x in s {
        let mut ids = x.owned.clone();
        ids.sort();
        dups.extend(ids.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0].clone()));
    }
    out.extend(dups.into_iter().map(Finding::Duplicate));
    let end = s.last().unwrap();
    let left: BTreeSet<_> = end.owned.iter().filter(|id| !saved.contains(&id.as_str())).cloned().collect();
    out.extend(left.into_iter().map(Finding::Orphan));
    if end.vm_running {
        out.push(Finding::VmLeft);
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    Start(String),
    Stop(String),
    SamplerTick,
    EngineCall,
    InventoryOpen,
    /// The job request comes first (`Start`), then the VM: a VM start with nothing to run is an idle restart.
    VmStart,
    VmExit,
    WatchdogOff,
}

/// Checks the idle timeline: the VM exits within `grace` + 60 s of the last stop, nothing samples
/// or calls the engine after that (reopening the inventory included), no idle restarts, and the
/// watchdog stays on while anything runs. Returns how long the VM took to exit.
pub fn idle_check(evs: &[(Duration, Ev)], grace: Duration) -> Result<Duration, String> {
    if evs.windows(2).any(|w| w[1].0 < w[0].0) {
        return Err("events out of order: stale or merged history".into());
    }
    let mut running = BTreeSet::new();
    let (mut idle_from, mut vm_exit) = (None, None);
    for (t, e) in evs {
        match e {
            Ev::Start(id) => {
                if !running.insert(id.clone()) {
                    return Err(format!("{id} started twice: duplicate job"));
                }
                (idle_from, vm_exit) = (None, None);
            }
            Ev::Stop(id) => {
                if !running.remove(id) {
                    return Err(format!("{id} stopped but was not running"));
                }
                if running.is_empty() {
                    idle_from = Some(*t);
                }
            }
            Ev::WatchdogOff if !running.is_empty() => {
                return Err(format!("safety enforcement stopped at {t:?} with {} running", running.len()))
            }
            Ev::VmStart if running.is_empty() && idle_from.is_some() => return Err(format!("idle restart at {t:?}")),
            Ev::VmExit => vm_exit = vm_exit.or(Some(*t)),
            Ev::SamplerTick | Ev::EngineCall if vm_exit.is_some() => {
                return Err(format!("{e:?} at {t:?} while everything is stopped"))
            }
            _ => {}
        }
    }
    let Some(from) = idle_from.filter(|_| running.is_empty()) else {
        return Err(format!("{} still running at the end", running.len()));
    };
    let deadline = grace + IDLE_EXTRA;
    match vm_exit {
        Some(t) if t - from <= deadline => Ok(t - from),
        Some(t) => Err(format!("VM exited {:?} after the last stop, deadline {deadline:?}", t - from)),
        None => Err(format!("VM still up after the last stop, deadline {deadline:?}")),
    }
}

/// Engine calls per refresh must not grow with rows: `(rows, calls)` pairs, same calls for all.
pub fn constant_calls(per_rows: &[(usize, u32)]) -> Result<u32, String> {
    let first = per_rows.first().ok_or("no refreshes measured")?.1;
    match per_rows.iter().find(|(_, c)| *c != first) {
        Some((rows, c)) => Err(format!("{c} engine calls for {rows} rows, {first} for {}", per_rows[0].0)),
        None => Ok(first),
    }
}

/// Rows a history may hold for `window` sampled every `every`.
pub fn history_cap(window: Duration, every: Duration) -> usize {
    (window.as_secs() / every.as_secs().max(1)) as usize
}

pub fn dir_bytes(p: &Path) -> u64 {
    std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| match e.metadata() {
        Ok(m) if m.is_dir() => dir_bytes(&e.path()),
        Ok(m) => m.len(),
        Err(_) => 0,
    }).sum()
}

#[derive(Debug, PartialEq)]
pub struct Budget {
    pub mem: u64,
    pub cores: u32,
}

/// Containers' automatic budget: a quarter of memory (2 to 8 GiB) and half the threads.
pub fn auto_budget(total_mem: u64, threads: u32) -> Budget {
    Budget { mem: (total_mem / 4).clamp(2 * GIB, 8 * GIB), cores: (threads / 2).max(1) }
}

pub fn cluster_budget() -> Budget {
    Budget { mem: 4 * GIB, cores: 2 }
}

/// The high-water mark of VM memory and cores against `b`.
pub fn within(s: &[Sample], b: &Budget) -> Result<(u64, f64), String> {
    let mem = s.iter().map(|x| x.vm_bytes).max().unwrap_or_default();
    let cores = s.iter().map(|x| x.cores).fold(0.0, f64::max);
    if mem > b.mem || cores > f64::from(b.cores) {
        return Err(format!("high-water {mem} B / {cores:.2} cores over {} B / {} cores", b.mem, b.cores));
    }
    Ok((mem, cores))
}

/// A disposable job store inside a `Run` folder: one file per job, `<id>.job` or `<id>.starting`.
/// Only files named for the run's namespace are its own; stale files of other runs are left alone.
pub struct Store<'a> {
    run: &'a Run,
    dir: PathBuf,
    next: u32,
}

impl<'a> Store<'a> {
    pub fn new(run: &'a Run) -> Store<'a> {
        let dir = run.root.join("store");
        for d in ["store", "cache", "saved"] {
            std::fs::create_dir_all(run.root.join(d)).unwrap();
        }
        Store { run, dir, next: 0 }
    }

    fn id(&mut self) -> String {
        self.next += 1;
        format!("{}-j{}", self.run.ns, self.next)
    }

    fn put(&self, file: String, state: &str) {
        std::fs::write(self.dir.join(file), state).unwrap();
    }

    pub fn create(&mut self) -> String {
        let id = self.id();
        self.put(format!("{id}.job"), "running v1");
        id
    }

    pub fn update(&self, id: &str) {
        self.put(format!("{id}.job"), "running v2");
    }

    pub fn stop(&self, id: &str) {
        self.put(format!("{id}.job"), "stopped");
    }

    pub fn remove(&self, id: &str) {
        std::fs::remove_file(self.dir.join(format!("{id}.job"))).unwrap();
    }

    /// A start cut off half way: it leaves a `.starting` file until cancelled.
    pub fn start_interrupted(&mut self) -> String {
        let id = self.id();
        self.put(format!("{id}.starting"), "starting");
        id
    }

    pub fn cancel(&self, id: &str) {
        std::fs::remove_file(self.dir.join(format!("{id}.starting"))).unwrap();
    }

    pub fn sample(&self, at: Duration, backend_bytes: u64) -> Sample {
        let mut s = Sample { at, backend_bytes, threads: 8, handles: 120, ..Sample::default() };
        for e in std::fs::read_dir(&self.dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&self.run.ns) {
                continue;
            }
            let id = name.rsplit_once('.').map_or(name.as_str(), |(id, _)| id).to_string();
            if std::fs::read_to_string(e.path()).unwrap_or_default() != "stopped" {
                s.processes += 1;
            }
            s.owned.push(id);
        }
        s.disk_bytes = dir_bytes(&self.run.root);
        s.cache_bytes = dir_bytes(&self.run.root.join("cache"));
        s.retained_bytes = dir_bytes(&self.run.root.join("saved"));
        s
    }
}

/// Runs `cmd`, killing it at `limit`. ponytail: output is read after exit; fine for engine
/// commands' small output, a reader thread if one ever floods the pipe.
pub fn run_for(cmd: &mut Command, limit: Duration) -> Result<Output, String> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let end = Instant::now() + limit;
    loop {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return child.wait_with_output().map_err(|e| e.to_string());
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timed out after {limit:?}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- fixture cases: no engine ----

fn flat(n: usize, f: impl Fn(usize) -> Sample) -> Vec<Sample> {
    (0..n).map(f).collect()
}

fn base(i: usize) -> Sample {
    // Settled noise of a few hundred KiB around 200 MiB, no trend.
    let jitter = [0u64, 300, 120, 450, 60][i % 5] << 10;
    Sample { at: Duration::from_secs(i as u64 * 60), backend_bytes: (200 << 20) + jitter, vm_bytes: GIB, cores: 0.5,
        processes: 3, handles: 400, threads: 30, disk_bytes: 10 << 20, ..Sample::default() }
}

#[test]
fn soak_judge_clean_series_passes() {
    assert_eq!(judge(&flat(CYCLES, base), &[]), vec![]);
}

#[test]
fn soak_judge_short_run_is_partial() {
    assert_eq!(judge(&flat(2 * WARM - 1, base), &[]), vec![Finding::TooShort { have: 19, need: 20 }]);
    assert_eq!(judge(&[], &[]), vec![Finding::TooShort { have: 0, need: 20 }]);
}

#[test]
fn soak_judge_flags_backend_growth_over_32_mib() {
    let s = flat(CYCLES, |i| Sample { backend_bytes: base(i).backend_bytes + if i >= 40 { 40 << 20 } else { 0 }, ..base(i) });
    assert!(matches!(judge(&s, &[])[..], [Finding::Growth { what: "backend memory", .. }]), "{:?}", judge(&s, &[]));
    // 30 MiB in one step is under the threshold and not a steady climb.
    let s = flat(CYCLES, |i| Sample { backend_bytes: base(i).backend_bytes + if i >= 40 { 30 << 20 } else { 0 }, ..base(i) });
    assert_eq!(judge(&s, &[]), vec![]);
}

#[test]
fn soak_judge_monotonic_growth_below_threshold_is_flagged() {
    let s = flat(CYCLES, |i| Sample { backend_bytes: (200 << 20) + (i as u64) * (64 << 10), ..base(i) });
    assert_eq!(judge(&s, &[]), vec![Finding::Monotonic("backend memory")]);
}

#[test]
fn soak_judge_vm_memory_is_tracked_apart_from_the_backend() {
    let s = flat(CYCLES, |i| Sample { vm_bytes: GIB + (i as u64) * (40 << 20), ..base(i) });
    let f = judge(&s, &[]);
    assert!(matches!(f[..], [Finding::VmGrowth { .. }]), "{f:?}");
}

#[test]
fn soak_judge_excludes_only_measured_cache_and_retained_data() {
    let grown = |i: usize| (i as u64) * (2 << 20);
    let explained = flat(CYCLES, |i| {
        let g = grown(i);
        Sample { disk_bytes: base(i).disk_bytes + g, cache_bytes: g / 2, retained_bytes: g - g / 2, ..base(i) }
    });
    assert_eq!(judge(&explained, &[]), vec![]);
    let unexplained = flat(CYCLES, |i| Sample { disk_bytes: base(i).disk_bytes + grown(i), cache_bytes: grown(i) / 2, ..base(i) });
    assert!(matches!(judge(&unexplained, &[])[..], [Finding::Growth { what: "disk", .. }]));
}

#[test]
fn soak_judge_settled_counts_must_return_to_warmup() {
    let s = flat(CYCLES, |i| Sample { processes: base(i).processes + u64::from(i >= 40), threads: 30 + u64::from(i >= 40) * 4, ..base(i) });
    let f = judge(&s, &[]);
    assert!(f.contains(&Finding::Growth { what: "processes", first: 3, last: 4 }), "{f:?}");
    assert!(f.contains(&Finding::Growth { what: "threads", first: 30, last: 34 }), "{f:?}");
    assert!(!f.iter().any(|x| matches!(x, Finding::Growth { what: "handles", .. })));
}

#[test]
fn soak_judge_attributes_orphans_duplicates_and_a_left_vm() {
    let mut s = flat(CYCLES, base);
    s[30].owned = vec!["fx-j7".into(), "fx-j7".into()];
    let end = s.last_mut().unwrap();
    end.owned = vec!["fx-saved".into(), "fx-j49".into()];
    end.vm_running = true;
    assert_eq!(judge(&s, &["fx-saved"]), vec![Finding::Duplicate("fx-j7".into()), Finding::Orphan("fx-j49".into()), Finding::VmLeft]);
}

fn t(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn day(extra: Vec<(Duration, Ev)>) -> Vec<(Duration, Ev)> {
    let mut v = vec![(t(0), Ev::Start("a".into())), (t(1), Ev::VmStart), (t(5), Ev::SamplerTick), (t(10), Ev::Stop("a".into())),
        (t(20), Ev::SamplerTick)];
    v.extend(extra);
    v
}

#[test]
fn soak_idle_vm_exits_within_grace_plus_60s() {
    let grace = t(300);
    assert_eq!(idle_check(&day(vec![(t(370), Ev::VmExit), (t(400), Ev::InventoryOpen), (t(3600), Ev::WatchdogOff)]), grace), Ok(t(360)));
}

#[test]
fn soak_idle_exit_is_read_every_few_seconds_near_the_idle_time() {
    let (grace, every) = (t(600), t(60));
    assert_eq!(exit_watch_pause(t(100), true, grace, every), every, "far from the idle time: a sample a minute");
    // The once-a-minute samples saw it up at about 623 s and gone at 684.8 s: reads from 570 s
    // on see the exit within EXIT_LOOK of when it happened.
    assert_eq!(exit_watch_pause(t(511), true, grace, every), EXIT_LOOK, "the next minute reaches the fine window");
    assert_eq!(exit_watch_pause(t(623), true, grace, every), EXIT_LOOK);
    assert_eq!(exit_watch_pause(t(640), false, grace, every), every, "gone: no more fine reads");
    let mut at = t(0);
    let exit = t(631);
    while at < exit {
        at += exit_watch_pause(at, true, grace, every);
    }
    assert!(at - exit <= EXIT_LOOK, "an exit at 631 s is seen by {at:?}");
    // The judge and its 660 s stay as they are (`day`'s last stop is at 10 s).
    assert!(idle_check(&day(vec![(t(642), Ev::VmExit)]), grace).is_ok());
    assert!(idle_check(&day(vec![(t(680), Ev::VmExit)]), grace).unwrap_err().contains("deadline"));
}

/// When the reads of an idle window first see the VM gone: reads from `first` on, `every`
/// apart, each pausing as `pause(since_stop, vm_up)` says; the VM goes at `exit`.
fn exit_seen(first: Duration, every: Duration, exit: Duration, pause: impl Fn(Duration, bool) -> Duration) -> Duration {
    let mut at = first;
    loop {
        if at >= exit {
            return at;
        }
        // The sample, then its pauses until the next one, as `ducky_idle` reads them.
        let next = at + every;
        while at < next {
            at += pause(at, at < exit).min(next - at);
            if at >= exit {
                return at;
            }
        }
    }
}

/// walls vm-soak-idle-22.04, job 156240046153: last stop 14:03:30.59, `ducky_health` read every
/// 61.12 s (14:22:03.24, 14:23:04.36, …), so the reads after it land at 623.7 s and 684.8 s.
/// An exit anywhere between was timed at 684.8 s: over the 660 s limit however early it was.
#[test]
fn soak_idle_the_github_timeline_times_an_exit_at_684_8_s_once_a_minute_and_within_seconds_now() {
    let every = Duration::from_millis(61_120);
    let last_read = Duration::from_millis(1_173_770); // 14:23:04.36 after 14:03:30.59
    let first = last_read - every * 19;
    assert!((first + every * 11).as_secs_f64() - 684.8 < 0.05, "the log's read at 684.8 s");
    let grace = t(600);
    // The case before 9b42c72b6: a read a minute, whatever the VM does.
    let once_a_minute = |_: Duration, _: bool| every;
    // The case now: every few seconds near the idle time while the VM still runs.
    let near_exit = |since: Duration, up: bool| exit_watch_pause(since, up, grace, every);
    let judged = |seen: Duration| idle_check(&[(t(0), Ev::Start("a".into())), (t(0), Ev::Stop("a".into())), (seen, Ev::VmExit)], grace);
    for exit in [t(625), t(640), t(655)] {
        let before = exit_seen(first, every, exit, once_a_minute);
        assert!((before.as_secs_f64() - 684.8).abs() < 0.05, "{exit:?} was timed at {before:?}");
        assert!(judged(before).unwrap_err().contains("deadline 660s"), "red: an exit at {exit:?} judged late");
        let now = exit_seen(first, every, exit, near_exit);
        assert!(now - exit <= EXIT_LOOK, "{exit:?} is now timed at {now:?}");
        assert!(judged(now).is_ok(), "green: an exit at {exit:?} judged at {now:?}");
    }
    // A VM really later than the limit is still refused.
    assert!(judged(exit_seen(first, every, t(670), near_exit)).is_err());
}

#[test]
fn soak_idle_late_or_missing_exit_is_refused() {
    let grace = t(300);
    assert!(idle_check(&day(vec![(t(371), Ev::VmExit)]), grace).unwrap_err().contains("deadline"));
    assert!(idle_check(&day(vec![]), grace).unwrap_err().contains("VM still up"));
}

#[test]
fn soak_idle_stopped_means_no_sampling_and_no_engine_wakeups() {
    let grace = t(300);
    let sampled = day(vec![(t(100), Ev::VmExit), (t(160), Ev::SamplerTick)]);
    assert!(idle_check(&sampled, grace).unwrap_err().contains("SamplerTick"));
    let woke = day(vec![(t(100), Ev::VmExit), (t(200), Ev::InventoryOpen), (t(201), Ev::EngineCall)]);
    assert!(idle_check(&woke, grace).unwrap_err().contains("EngineCall"));
    let restarted = day(vec![(t(100), Ev::VmExit), (t(900), Ev::VmStart)]);
    assert!(idle_check(&restarted, grace).unwrap_err().contains("idle restart"));
}

#[test]
fn soak_idle_watchdog_stays_on_while_required() {
    let v = vec![(t(0), Ev::Start("a".into())), (t(5), Ev::WatchdogOff), (t(10), Ev::Stop("a".into())), (t(20), Ev::VmExit)];
    assert!(idle_check(&v, t(300)).unwrap_err().contains("safety enforcement"));
}

#[test]
fn soak_idle_stale_duplicate_or_unfinished_state_is_refused() {
    let grace = t(300);
    let stale = vec![(t(10), Ev::Start("a".into())), (t(5), Ev::Stop("a".into()))];
    assert!(idle_check(&stale, grace).unwrap_err().contains("out of order"));
    let dup = vec![(t(0), Ev::Start("a".into())), (t(1), Ev::Start("a".into()))];
    assert!(idle_check(&dup, grace).unwrap_err().contains("duplicate"));
    let ghost = vec![(t(0), Ev::Stop("b".into()))];
    assert!(idle_check(&ghost, grace).unwrap_err().contains("not running"));
    let running = day(vec![(t(30), Ev::Start("b".into())), (t(31), Ev::VmStart)]);
    assert!(idle_check(&running, grace).unwrap_err().contains("still running"));
}

#[test]
fn soak_judge_engine_calls_per_refresh_are_constant() {
    assert_eq!(constant_calls(&[(1, 2), (100, 2)]), Ok(2));
    assert!(constant_calls(&[(1, 2), (100, 101)]).unwrap_err().contains("100 rows"));
    assert!(constant_calls(&[]).is_err());
}

#[test]
fn soak_judge_history_and_logs_stay_bounded() {
    let cap = history_cap(HISTORY_WINDOW, t(60));
    assert_eq!(cap, 1440);
    assert_eq!(history_cap(HISTORY_WINDOW, t(0)), 86_400, "a zero interval is read as one second");
    let run = Run::new();
    let logs = run.root.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("a.log"), vec![b'x'; 4096]).unwrap();
    std::fs::write(logs.join("b.log"), vec![b'x'; 1024]).unwrap();
    assert_eq!(dir_bytes(&logs), 5120);
    assert_eq!(dir_bytes(&run.root.join("missing")), 0);
}

#[test]
fn soak_budget_automatic_and_cluster_rows() {
    assert_eq!(auto_budget(4 * GIB, 4), Budget { mem: 2 * GIB, cores: 2 }, "floor 2 GiB");
    assert_eq!(auto_budget(16 * GIB, 12), Budget { mem: 4 * GIB, cores: 6 });
    assert_eq!(auto_budget(64 * GIB, 32), Budget { mem: 8 * GIB, cores: 16 }, "ceiling 8 GiB");
    assert_eq!(auto_budget(GIB, 1).cores, 1);
    assert_eq!(cluster_budget(), Budget { mem: 4 * GIB, cores: 2 });
}

#[test]
fn soak_budget_high_water_is_checked() {
    let s = flat(CYCLES, base);
    assert_eq!(within(&s, &cluster_budget()), Ok((GIB, 0.5)));
    let mut hot = s.clone();
    hot[25].vm_bytes = 5 * GIB;
    assert!(within(&hot, &cluster_budget()).unwrap_err().contains("over"));
    hot[25].vm_bytes = GIB;
    hot[26].cores = 2.5;
    assert!(within(&hot, &cluster_budget()).is_err());
}

fn cycles(store: &mut Store, leak_every: usize, cancel: bool) -> Vec<Sample> {
    let mut out = Vec::new();
    for i in 0..CYCLES {
        let id = store.create();
        store.update(&id);
        store.stop(&id);
        if leak_every == 0 || i % leak_every != 0 {
            store.remove(&id);
        }
        if i % 10 == 5 {
            let half = store.start_interrupted();
            if cancel {
                store.cancel(&half);
            }
        }
        std::fs::write(store.run.root.join("cache").join(format!("c{i}")), [0u8; 512]).unwrap();
        out.push(store.sample(t(i as u64 * 60), base(i).backend_bytes));
    }
    out
}

#[test]
fn soak_store_fifty_cycles_leave_only_saved_items() {
    let run = Run::new();
    let mut store = Store::new(&run);
    let keep = store.create();
    store.stop(&keep);
    std::fs::write(run.root.join("saved").join("orders.json"), "[]").unwrap();
    // A stale file from an earlier run is not ours: not counted, not removed.
    std::fs::write(run.root.join("store").join("ducky-fx-old-j1.job"), "running v1").unwrap();
    let s = cycles(&mut store, 0, true);
    assert_eq!(s.len(), CYCLES);
    assert_eq!(judge(&s, &[keep.as_str()]), vec![]);
    assert_eq!(s.last().unwrap().owned, vec![keep]);
    assert!(run.root.join("store/ducky-fx-old-j1.job").exists());
}

#[test]
fn soak_store_leaks_and_uncancelled_starts_are_attributed() {
    let run = Run::new();
    let mut store = Store::new(&run);
    let f = judge(&cycles(&mut store, 7, false), &[]);
    let orphans: Vec<_> = f.iter().filter_map(|x| if let Finding::Orphan(id) = x { Some(id.clone()) } else { None }).collect();
    // Cycles 0, 7, ..., 49 skip remove (8 jobs); cycles 5, 15, ..., 45 leave a half start (5).
    assert_eq!(orphans.len(), 13, "{f:?}");
    assert!(orphans.iter().all(|id| id.starts_with(&run.ns)));
}

#[test]
fn soak_store_failure_cleans_only_owned_data() {
    let mut foreign = PathBuf::new();
    let root = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let run = Run::new();
        foreign = run.root.with_file_name(format!("{}-other", run.ns));
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(OWNER_FILE), "someone-else").unwrap();
        let mut store = Store::new(&run);
        let _ = cycles(&mut store, 0, true);
        panic!("{}", run.root.display());
    }))
    .unwrap_err();
    let root = PathBuf::from(root.downcast_ref::<String>().unwrap());
    assert!(!root.exists(), "the failed run's folder is gone");
    assert!(foreign.join(OWNER_FILE).exists(), "another run's folder stays");
    std::fs::remove_dir_all(&foreign).unwrap();
}

#[test]
fn soak_store_command_timeout_kills_and_reports() {
    let (mut slow, mut quick) = if cfg!(windows) {
        let mut s = Command::new("ping");
        s.args(["-n", "6", "127.0.0.1"]);
        let mut q = Command::new("cmd");
        q.args(["/C", "exit 0"]);
        (s, q)
    } else {
        let mut s = Command::new("sleep");
        s.arg("5");
        (s, Command::new("true"))
    };
    let at = Instant::now();
    assert!(run_for(&mut slow, Duration::from_millis(300)).unwrap_err().contains("timed out"));
    assert!(at.elapsed() < Duration::from_secs(4), "killed, not waited out");
    assert!(run_for(&mut quick, Duration::from_secs(10)).unwrap().status.success());
}

#[test]
fn soak_filters_each_match_cases() {
    let src = include_str!("soak.rs");
    for f in FILTERS {
        let n = src.matches(&format!("fn {f}")).count();
        assert!(n > 0, "filter {f} matches no case");
    }
}

// ---- live cases: the final test phase only ----
//
// The default driver is Ducky itself: the case starts this build's `Ducky-Backend --port 0`
// with the run's own home and app data, opens one made-up chat over `/mcp` and calls what an
// agent calls: `sandbox_run` with the pinned image (waited, and in the background),
// `sandbox_output`, `sandbox_stop`, `sandbox_inventory`, and `ducky_health` for the VM's state.
// Compose stacks are not in this version, so no case starts one. With no VM in its data folder
// the case sets it up through `sandbox_vm_start` and waits for it (`support::VM_UP`). It never
// starts an engine of its own; dropping the driver clears only its chat's sandbox. A missing backend or an unknown tool fails the case.
//
// The raw-engine path is the S9.25 reference only: `DUCKY_SOAK_REFERENCE=1` with
// `DUCKY_FIXTURE_ENGINE=docker|podman` (`DUCKY_FIXTURE_ENGINE` alone does not switch).
//
// Environment: `DUCKY_SOAK_BACKEND` (backend binary, default this build's), `DUCKY_SOAK_MINUTES`
// (idle window, default 120; less is partial), `DUCKY_SOAK_CYCLES` (restart cycles, default
// 50; fewer is partial), `DUCKY_SOAK_WARMUP` (unjudged cycles before them, default `WARMUP`;
// fewer is partial), `DUCKY_SOAK_EVERY_S` (default 60),
// `DUCKY_SOAK_IDLE_MINUTES` (Ducky's idle stop, default 10), `DUCKY_SOAK_OUT` (evidence).

const STEP: Duration = Duration::from_secs(300);
/// One tool call that answers at once.
const CALL: Duration = Duration::from_secs(120);
/// An image's first run (it may download) or a run's stop.
const UP: Duration = Duration::from_secs(15 * 60);

fn env_var(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

fn env_u64(k: &str, d: u64) -> u64 {
    env_var(k).and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

#[derive(Debug, PartialEq)]
pub enum Driver {
    Ducky,
    /// The raw-engine reference (S9.25): the program named by `DUCKY_FIXTURE_ENGINE`.
    Engine(String),
}

/// Ducky unless the reference is asked for; the reference needs the engine variable.
pub fn driver_from(reference: Option<&str>, engine: Option<&str>) -> Result<Driver, String> {
    if !reference.is_some_and(|r| !matches!(r.trim(), "" | "0")) {
        return Ok(Driver::Ducky);
    }
    match engine.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => Ok(Driver::Engine(e.into())),
        None => Err("the reference path (DUCKY_SOAK_REFERENCE) needs DUCKY_FIXTURE_ENGINE=docker|podman".into()),
    }
}

fn driver() -> Driver {
    driver_from(env_var("DUCKY_SOAK_REFERENCE").as_deref(), env_var("DUCKY_FIXTURE_ENGINE").as_deref()).unwrap_or_else(|e| panic!("{e}"))
}

// -- the Ducky driver: HTTP and MCP

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    Ok,
    /// The tool said no, with a reason.
    Refused,
    /// No tool answer: transport error, unknown tool, protocol error. Never a refusal or a skip.
    Broken,
}

#[derive(Debug)]
pub struct Reply {
    pub tool: String,
    pub answer: Answer,
    pub text: String,
    pub value: Value,
}

impl Reply {
    fn broken(tool: &str, why: String) -> Reply {
        Reply { tool: tool.into(), answer: Answer::Broken, text: why, value: Value::Null }
    }

    /// Reads a JSON-RPC answer to `tools/call`.
    pub fn from_rpc(tool: &str, rpc: &Value) -> Reply {
        if let Some(error) = rpc.get("error").filter(|e| e.is_object()) {
            return Reply::broken(tool, format!("JSON-RPC error: {error}"));
        }
        let Some(result) = rpc.get("result").filter(|r| r.is_object()) else {
            return Reply::broken(tool, format!("no result: {rpc}"));
        };
        let text = result["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let lower = text.to_ascii_lowercase();
        let answer = if lower.contains("unknown tool") || lower.contains("tool not found") || lower.contains("no such tool") || value["code"] == "unknown_tool" {
            Answer::Broken
        } else if result["isError"] == true || value["ok"] == false || value.get("error").is_some_and(|e| !e.is_null() && e != "") {
            Answer::Refused
        } else {
            Answer::Ok
        };
        Reply { tool: tool.into(), answer, text, value }
    }

    #[track_caller]
    pub fn ok(self) -> Reply {
        match self.answer {
            Answer::Ok => self,
            Answer::Broken => panic!("{} is broken (missing tool, unknown tool or no answer): {}", self.tool, self.text),
            Answer::Refused => panic!("{} refused: {}", self.tool, self.text),
        }
    }
}

pub struct Http {
    pub status: u16,
    pub session: Option<String>,
    /// The body, or the last `data:` event of an event stream.
    pub body: String,
}

/// Reads a whole HTTP/1.1 answer (requests say `Connection: close`).
pub fn parse_http(raw: &[u8]) -> Result<Http, String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no end of headers")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or("no status line")?;
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let header = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    let mut body = raw[split + 4..].to_vec();
    if header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        body = dechunk(&body).ok_or("broken chunked body")?;
    }
    let mut body = String::from_utf8_lossy(&body).into_owned();
    if header("content-type").is_some_and(|t| t.contains("event-stream")) {
        body = body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default().to_string();
    }
    Ok(Http { status, session: header("mcp-session-id"), body })
}

fn dechunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = rest.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..eol]).split(';').next()?.trim(), 16).ok()?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

fn post_mcp(port: u16, headers: &[(&str, &str)], body: &str, limit: Duration) -> Result<Http, String> {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    // A read that ran out of time says so, with the limit.
    let said = |e: std::io::Error| why(&e, limit, "POST /mcp");
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(limit)).map_err(|e| e.to_string())?;
    let mut req = format!("POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("{MCP_TOKEN_HEADER}: {}\r\n\r\n", mcp_token(port)));
    req.push_str(body);
    s.write_all(req.as_bytes()).map_err(said)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(said)?;
    parse_http(&raw)
}

static RPC_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_id() -> u64 {
    RPC_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The backend binary: `DUCKY_SOAK_BACKEND`, else this build's. Missing is a failure, never a skip.
pub fn backend_exe_from(named: Option<PathBuf>, built: Option<&str>) -> Result<PathBuf, String> {
    let exe = named.or_else(|| built.map(PathBuf::from)).ok_or("no Ducky-Backend binary: run through `cargo test -p backend` or set DUCKY_SOAK_BACKEND")?;
    if exe.is_file() {
        Ok(exe)
    } else {
        Err(format!("Ducky-Backend not found at {}", exe.display()))
    }
}

/// Variable names the backend never inherits (logins and keys of the person running the tests).
const SECRET_HINTS: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "API_KEY", "CREDENTIAL", "AUTH", "COOKIE", "SESSION", "ANTHROPIC_", "OPENAI_", "GITHUB_", "AWS_", "AZURE_", "GOOGLE_", "DOCKER_"];

/// The real backend in the run's own folder, with one made-up chat's MCP session and sandbox.
/// Dropping it clears that chat's sandbox (only its own), then stops the backend.
pub struct Ducky {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    port: u16,
    session: String,
    pub conv: String,
    /// The backend's UEFN-Ducky data folder (the window's local secret is in it).
    data: PathBuf,
}

impl Ducky {
    /// `Err(why)`: Ducky has no engine on this PC and none is required (asked once, before the
    /// first engine call; with `WALLS_LIVE_REQUIRE_VM` set that is a failure instead).
    pub fn start(run: &Run) -> Result<Ducky, String> {
        let exe = backend_exe_from(std::env::var_os("DUCKY_SOAK_BACKEND").map(PathBuf::from), option_env!("CARGO_BIN_EXE_Ducky-Backend")).unwrap_or_else(|e| panic!("{e}"));
        let home = run.root.join("ducky");
        // A prepared data folder (`WALLS_LIVE_DATA`) brings its set-up VM, as the image cases.
        let (local, roaming, tmp) = (local_data(shared_data(), home.join("local")), home.join("roaming"), home.join("tmp"));
        for d in [&local, &roaming, &tmp] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut cmd = Command::new(&exe);
        for (k, _) in std::env::vars_os() {
            let upper = k.to_string_lossy().to_ascii_uppercase();
            if SECRET_HINTS.iter().any(|s| upper.contains(s)) {
                cmd.env_remove(&k);
            }
        }
        cmd.args(["--port", "0"])
            .env("DUCKY_TESTS_ISOLATED_APPDATA", "1")
            .env("DUCKY_MCP_PUBLISH", "off")
            .env("DUCKY_WORKFLOW_SCHEDULER", "off")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", &local)
            .env("APPDATA", &roaming)
            .env("XDG_DATA_HOME", &local)
            .env("XDG_CONFIG_HOME", &roaming)
            .env("XDG_CACHE_HOME", tmp.join("cache"))
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env("TMPDIR", &tmp)
            .current_dir(&home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().unwrap_or_else(|e| panic!("start {}: {e}", exe.display()));
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        // Keeps reading after the hello, so the backend never blocks on a full pipe.
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let port = loop {
            let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Ducky-Backend said no hello within 60 s");
            };
            let Ok(hello) = serde_json::from_str::<Value>(&line) else { continue };
            if hello["t"] == "hello" {
                match hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0) {
                    Some(port) => {
                        remember_mcp_token(port, &hello);
                        break port;
                    }
                    None => {
                        let _ = child.kill();
                        panic!("Ducky-Backend's hello has no port: {line}");
                    }
                }
            }
        };
        let mut ducky = Ducky { child, stdin, port, session: String::new(), conv: format!("soak-{}", run.ns), data: local.join("UEFN-Ducky") };
        ducky.session = ducky.open().unwrap_or_else(|e| panic!("MCP session on Ducky-Backend: {e}"));
        // Nobody answers an Allow card here: without this a run waits on its card.
        allow_everything(ducky.port, &ducky.data, &ducky.conv).unwrap_or_else(|e| panic!("{e}"));
        let open = ducky.call("sandbox_open", json!({}), UP).ok();
        assert!(open.value["work"].as_str().is_some_and(|w| !w.is_empty()), "sandbox_open named no work folder: {}", open.text);
        let status = || {
            let r = ducky.call("sandbox_open", json!({}), STATUS);
            if r.answer == Answer::Ok { Ok(r.value) } else { Err(r.text) }
        };
        let required = engine_required();
        // This run's backend brings the VM up itself, as the Sandbox tab's click does: a VM
        // only another process set up mounts that process's folder (`vm_up_once`).
        let vm_start = || panel_call(ducky.port, &ducky.data, "sandbox_vm_start", &json!({}), UP);
        if let Err(why) = vm_up_once(vm_start) {
            if required {
                panic!("{REQUIRE_ENGINE} is set and {why}");
            }
            return Err(why);
        }
        match engine_gate(required, status, UP).unwrap_or_else(|why| panic!("{why}")) {
            None => Ok(ducky),
            Some(why) => Err(why),
        }
    }

    fn rpc(&self, session: Option<&str>, msg: &Value, limit: Duration) -> Result<(Value, Option<String>), String> {
        let identity = json!({"conv_id": self.conv, "agent_id": self.conv, "run_id": format!("desktop-soak-{}", self.conv)}).to_string();
        let headers: Vec<(&str, &str)> = match session {
            Some(s) => vec![("mcp-session-id", s)],
            None => vec![("x-ducky-identity", identity.as_str())],
        };
        // A call that got no answer names its tool and the limit.
        let r = post_mcp(self.port, &headers, &msg.to_string(), limit).map_err(|e| format!("{}: {e}", asked(msg)))?;
        if r.status >= 400 {
            return Err(format!("POST /mcp: HTTP {} {}", r.status, r.body));
        }
        let v = if r.body.trim().is_empty() { Value::Null } else { serde_json::from_str(&r.body).map_err(|e| format!("POST /mcp: {e}: {}", r.body))? };
        Ok((v, r.session))
    }

    fn open(&self) -> Result<String, String> {
        let init = json!({"jsonrpc": "2.0", "id": next_id(), "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "desktop-soak", "version": "1"}}});
        let (answer, session) = self.rpc(None, &init, CALL)?;
        let session = session.filter(|s| !s.is_empty()).ok_or_else(|| format!("initialize gave no session: {answer}"))?;
        self.rpc(Some(&session), &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), CALL)?;
        Ok(session)
    }

    /// Calls `tool`; never panics (see [`Reply::ok`]).
    pub fn call(&self, tool: &str, args: Value, limit: Duration) -> Reply {
        let msg = json!({"jsonrpc": "2.0", "id": next_id(), "method": "tools/call", "params": {"name": tool, "arguments": args}});
        let began = Instant::now();
        let reply = match self.rpc(Some(&self.session), &msg, limit) {
            Ok((v, _)) => Reply::from_rpc(tool, &v),
            Err(why) => Reply::broken(tool, why),
        };
        // The time each call took: a slow stop shows which call waited (S9.26).
        eprintln!("soak: {tool} ({:.1} s) -> {:?}: {}", began.elapsed().as_secs_f64(), reply.answer, reply.text.chars().take(400).collect::<String>());
        reply
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Ducky {
    fn drop(&mut self) {
        let mut left = Vec::new();
        if !self.session.is_empty() {
            // A card this case left open is cancelled first (it would refuse the clear), and
            // fails the case once the backend is stopped.
            left = close_questions(&[self.conv.as_str()], |method, args| panel_call(self.port, &self.data, method, &args, CALL));
            let _ = self.call("sandbox_clear", json!({}), STEP);
        }
        drop(self.stdin.take()); // the backend's normal stop
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A VM the backend made in this run's own folder goes too (a shared one stays).
        crate::vm_teardown::remove_own_vm(&self.data, shared_data().as_deref());
        fail_if_left(&left);
    }
}

// -- the Ducky driver: the load as image runs, and what Ducky reports
//
// Compose stacks are not in this version of Ducky (they stay off), so the load is what an
// agent can run: the pinned image the image cases use, in `sandbox_run` with `image`, kept up
// in the background and stopped with `sandbox_stop` (which removes its container).

/// What a background run holds open until the soak stops it.
const HOLD: &str = "sleep 3600";

/// The pinned image the image cases run (`PYTHON_IMAGE` in images.lock.json).
fn soak_image() -> String {
    pinned(&lock(), "PYTHON_IMAGE", native_platform()).expect("images.lock.json pins PYTHON_IMAGE for this platform")
}

/// One waited run, so the image is in Ducky's engine before anything is timed: it must exit 0.
fn warm(d: &Ducky) -> String {
    let image = soak_image();
    let r = d.call("sandbox_run", json!({"command": "true", "image": image, "timeout_s": 1800}), UP).ok();
    assert_eq!(r.value["exit_code"], 0, "the soak image did not run: {}", r.text);
    image
}

/// Whether a `sandbox_output` answer is a run that is still going.
pub fn still_up(output: &Value) -> bool {
    output["ok"] == true && output["running"] == true
}

/// Whether a `sandbox_stop` answer stopped the run (or found it already ended).
pub fn stopped(answer: &Value) -> bool {
    answer["ok"] == true && (answer["stopped"] == true || answer["already_finished"] == true)
}

/// Starts `image` holding open in the background; its session id once it is seen running.
fn run_up(d: &Ducky, image: &str) -> String {
    let r = d.call("sandbox_run", json!({"command": HOLD, "image": image, "background": true, "timeout_s": 3600}), UP).ok();
    let id = r.value["session_id"].as_str().unwrap_or_else(|| panic!("sandbox_run gave no session_id: {}", r.text)).to_string();
    std::thread::sleep(Duration::from_secs(2));
    let out = d.call("sandbox_output", json!({"session_id": id}), CALL).ok();
    assert!(still_up(&out.value), "image run {id} did not stay up: {}", out.text);
    id
}

/// Stops a background run: stop and remove, as an image run's stop takes its container.
/// The seconds the stop took.
fn run_down(d: &Ducky, id: &str) -> f64 {
    let began = Instant::now();
    let r = d.call("sandbox_stop", json!({"session_id": id}), UP).ok();
    assert!(stopped(&r.value), "sandbox_stop {id}: {}", r.text);
    began.elapsed().as_secs_f64()
}

/// An interrupted start (the caller gives up on a waited `sandbox_run`) and a cancelled run
/// (stopped right after it started), S6.18.
fn interrupted_and_cancelled(d: &Ducky, image: &str) {
    let cut = d.call("sandbox_run", json!({"command": "sleep 5", "image": image, "timeout_s": 60}), Duration::from_secs(2));
    eprintln!("soak: interrupted start answered {:?}", cut.answer);
    // The run the caller left ends by itself; the samples after it show anything it left.
    std::thread::sleep(Duration::from_secs(6));
    let r = d.call("sandbox_run", json!({"command": HOLD, "image": image, "background": true, "timeout_s": 3600}), UP).ok();
    let id = r.value["session_id"].as_str().unwrap_or_else(|| panic!("sandbox_run gave no session_id: {}", r.text)).to_string();
    run_down(d, &id);
}

/// The objects in an answer that look like inventory rows: a `kind` and an id or name.
fn inventory_rows(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(m) => {
            if m.get("kind").is_some_and(Value::is_string) && (m.contains_key("id") || m.contains_key("name")) {
                out.push(v.clone());
            }
            m.values().for_each(|x| inventory_rows(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| inventory_rows(x, out)),
        _ => {}
    }
}

/// One sample from Ducky's own inventory and the backend process; volumes are the kept items.
/// The containers only: a run leaves its image on purpose, and `all` lists that too.
/// ponytail: the inventory's first page; a soak's two runs fit in it.
fn ducky_sample(d: &Ducky, root: &Path, at: Duration) -> (Sample, Vec<String>) {
    let inv = d.call("sandbox_inventory", json!({"kind": "service"}), CALL).ok();
    let mut rows = Vec::new();
    inventory_rows(&inv.value, &mut rows);
    let (backend_bytes, handles, threads, thread_names) = backend_counts(d.pid());
    let mut s = Sample { at, backend_bytes, handles, threads, thread_names, disk_bytes: dir_bytes(root), ..Sample::default() };
    let mut kept = Vec::new();
    for r in &rows {
        let kind = r["kind"].as_str().unwrap_or_default();
        let id = format!("{kind}:{}", r["id"].as_str().or_else(|| r["name"].as_str()).unwrap_or_default());
        let state = ["state", "status"].iter().find_map(|k| r[*k].as_str()).unwrap_or_default().to_ascii_lowercase();
        if kind == "volume" {
            kept.push(id.clone());
        } else if state.starts_with("running") || state == "up" || state.starts_with("up ") {
            s.processes += 1;
        }
        s.owned.push(id);
    }
    (s, kept)
}

pub fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|x| find_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

/// The idle check's event sources and the key in Ducky's health answer that carries each
/// (all four under `ducky_health`'s `sandbox_idle`: `sandbox_vm` is `vm::idle::health_snapshot`,
/// the counters are the inventory's and the watchdog's).
pub const SOURCES: &[(&str, &str)] = &[("VM state", "sandbox_vm"), ("background sampling", "sampler_ticks"), ("engine calls", "engine_calls"), ("watchdog", "watchdog")];

/// Where the idle sources are read: `ducky_health`'s `sandbox_idle` when the answer has one.
/// Its `storage` also carries a `sandbox_vm` (the self-care disk row, no `state`), and it comes
/// first: read from the whole answer, the VM's state was never seen, so its exit never was.
fn idle_part(health: &Value) -> &Value {
    health.get("sandbox_idle").filter(|part| part.is_object()).unwrap_or(health)
}

/// Sources the health answer does not carry: named in the result, never passed.
pub fn unmeasured(health: &Value) -> Vec<&'static str> {
    SOURCES.iter().filter(|(_, k)| find_key(idle_part(health), k).is_none()).map(|(name, _)| *name).collect()
}

/// The idle verdict: a measured pass is a pass; anything unmeasured is not.
pub fn verdict(idle: Result<Duration, String>, unmeasured: &[&str]) -> Result<Duration, String> {
    let took = idle?;
    if unmeasured.is_empty() {
        Ok(took)
    } else {
        Err(format!("unmeasured, not passed: {}", unmeasured.join(", ")))
    }
}

pub fn vm_running(health: &Value) -> Option<bool> {
    find_key(idle_part(health), "sandbox_vm")?["state"].as_str().map(|s| matches!(s, "ready" | "starting" | "stopping"))
}

/// What changed between two health answers, as idle events at `t`.
pub fn health_events(prev: &Value, now: &Value, t: Duration) -> Vec<(Duration, Ev)> {
    let mut out = Vec::new();
    match (vm_running(prev), vm_running(now)) {
        (Some(true), Some(false)) => out.push((t, Ev::VmExit)),
        (Some(false), Some(true)) => out.push((t, Ev::VmStart)),
        _ => {}
    }
    let count = |v: &Value, k: &str| find_key(idle_part(v), k).and_then(Value::as_u64);
    for (k, ev) in [("sampler_ticks", Ev::SamplerTick), ("engine_calls", Ev::EngineCall)] {
        if let (Some(a), Some(b)) = (count(prev, k), count(now, k)) {
            if b > a {
                out.push((t, ev));
            }
        }
    }
    if find_key(idle_part(now), "watchdog").is_some_and(|w| matches!(w, Value::Bool(false)) || w.as_str() == Some("off")) {
        out.push((t, Ev::WatchdogOff));
    }
    out
}

/// How often the VM's state is read once its exit is near.
pub const EXIT_LOOK: Duration = Duration::from_secs(5);
/// The fine reads start this long before the idle time runs out.
pub const EXIT_LOOK_BEFORE: Duration = Duration::from_secs(30);

/// How long to wait before the next health read: `every`, or [`EXIT_LOOK`] from
/// [`EXIT_LOOK_BEFORE`] ahead of `grace` while the VM still runs, so its exit is timed within
/// seconds, not at the next once-a-minute sample (walls vm-soak-idle: an exit seen only at
/// 684.8 s, the sample before at about 623 s). After the exit: `every` again.
pub fn exit_watch_pause(since_stop: Duration, vm_up: bool, grace: Duration, every: Duration) -> Duration {
    if vm_up && since_stop + every >= grace.saturating_sub(EXIT_LOOK_BEFORE) {
        EXIT_LOOK.min(every)
    } else {
        every
    }
}

/// The samples `judge` sees: those after the `warmup` cycles.
pub fn judged(samples: &[Sample], warmup: usize) -> &[Sample] {
    &samples[warmup.min(samples.len())..]
}

/// Every cycle's sample, warm-up first (`warmup` cycles exactly like the judged ones).
fn ducky_cycles(d: Ducky, run: &Run, began: Instant, warmup: usize) -> (Vec<Sample>, Vec<String>, u32) {
    let image = warm(&d);
    let (mut samples, mut kept) = (Vec::new(), BTreeSet::new());
    // `DUCKY_SOAK_CYCLES`: a shorter local look (judged `TooShort` under 20, never a pass).
    for i in 0..warmup + env_u64("DUCKY_SOAK_CYCLES", CYCLES as u64) as usize {
        // Create, then update: the new run is up before the old one goes, as a replace.
        let first = run_up(&d, &image);
        let second = run_up(&d, &image);
        // Stop and remove both.
        let mut stops_s = Vec::new();
        for id in [&first, &second] {
            eprintln!("soak: cycle {i}: stop {id}");
            stops_s.push(run_down(&d, id));
        }
        if i % 10 == 5 {
            interrupted_and_cancelled(&d, &image);
        }
        std::thread::sleep(Duration::from_secs(2));
        let (mut s, k) = ducky_sample(&d, &run.root, began.elapsed());
        s.stops_s = stops_s;
        kept.extend(k);
        samples.push(s);
    }
    (samples, kept.into_iter().collect(), d.pid())
}

struct IdleRun {
    samples: Vec<Sample>,
    kept: Vec<String>,
    idle: Result<Duration, String>,
    unmeasured: Vec<&'static str>,
    /// After an idle restart: what ran just before the VM came back ([`WslWatch`]).
    booted_by: String,
}

/// The VM came back with nothing to run: the verdict is in.
fn idle_restart(events: &[(Duration, Ev)], grace: Duration) -> bool {
    idle_check(events, grace).is_err_and(|why| why.starts_with("idle restart"))
}

/// What ran on this PC while the idle soak watched its VM (Windows, where any program can boot a
/// WSL distro and Ducky's own log says nothing of it): every new process, written by a hidden
/// PowerShell until dropped. It never asks WSL anything: a watch that listed the running distros
/// every second could itself keep the VM from doing what the soak looks for.
struct WslWatch {
    child: Option<std::process::Child>,
    log: PathBuf,
}

/// It looks a few times a second; a distro takes longer than that to boot, so what booted it is
/// still there. Command lines and ends of WSL's and Ducky's own programs only (`vmmem…` is WSL's
/// own VM). Each line starts with the clock in milliseconds.
#[cfg(windows)]
const WSL_WATCH: &str = r#"
$seen = @{}; $first = $true; $ours = '^(vmmem|wsl|podman|win-sshproxy|Ducky)'
function Say($what) { Add-Content -LiteralPath $env:DUCKY_WSL_WATCH -Value ('{0} {1}' -f [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds(), $what) }
while ($true) {
  $here = @{}; $all = @(Get-CimInstance Win32_Process); $names = @{}
  foreach ($p in $all) { $names[[string]$p.ProcessId] = $p.Name }
  foreach ($p in $all) {
    $key = '{0}-{1}' -f $p.ProcessId, $p.CreationDate.Ticks
    $here[$key] = 1
    if ($seen.ContainsKey($key)) { continue }
    $seen[$key] = [string]$p.Name
    if ($first) { continue }
    $line = ''
    if ($p.Name -match $ours) { $line = [string]$p.CommandLine; if ($line.Length -gt 300) { $line = '...' + $line.Substring($line.Length - 300) } }
    Say ('ran {0} pid {1} parent {2} ({3}) {4}' -f $p.Name, $p.ProcessId, $p.ParentProcessId, $names[[string]$p.ParentProcessId], $line)
  }
  foreach ($key in @($seen.Keys)) {
    if ($here.ContainsKey($key)) { continue }
    if ($seen[$key] -match $ours) { Say ('ended {0} pid {1}' -f $seen[$key], $key.Split('-')[0]) }
    $seen.Remove($key)
  }
  $first = $false
  Start-Sleep -Milliseconds 100
}
"#;

impl WslWatch {
    fn start(run: &Run) -> WslWatch {
        // Not under the run's root: its size is one of the soak's measures.
        let log = std::env::temp_dir().join(format!("{}-wsl-watch.log", run.ns));
        #[cfg(windows)]
        let child = {
            use std::os::windows::process::CommandExt;
            let mut cmd = Command::new("powershell.exe");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", WSL_WATCH]).env("DUCKY_WSL_WATCH", &log);
            cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            cmd.spawn().ok()
        };
        #[cfg(not(windows))]
        let child = None;
        WslWatch { child, log }
    }

    fn came_back(&self, began_ms: u64, events: &[(Duration, Ev)]) -> String {
        came_back(&std::fs::read_to_string(&self.log).unwrap_or_default(), began_ms, events)
    }
}

impl Drop for WslWatch {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.log);
    }
}

/// The [`WslWatch`] lines from the VM's last stop (and the 20 s before Ducky said it was gone) to
/// its comeback, each with its seconds after that stop. `events` count from `began_ms`.
pub fn came_back(log: &str, began_ms: u64, events: &[(Duration, Ev)]) -> String {
    const MOST: usize = 150;
    let last = |wanted: Ev| events.iter().rev().find(|(_, ev)| *ev == wanted).map(|(at, _)| began_ms + at.as_millis() as u64);
    let (Some(gone), Some(back)) = (last(Ev::VmExit), last(Ev::VmStart)) else { return "the VM did not come back".into() };
    let seen = log.lines().filter_map(|line| {
        let (at, what) = line.trim_start_matches('\u{feff}').split_once(' ')?;
        let at: u64 = at.parse().ok()?;
        (at + 20_000 >= gone && at <= back).then(|| format!("{:+.1} s {}", (at as f64 - gone as f64) / 1000.0, what.trim_end()))
    });
    let lines: Vec<String> = seen.collect();
    if lines.is_empty() {
        return "the watch saw no program start or end".into();
    }
    lines[lines.len().saturating_sub(MOST)..].join("\n")
}

fn ducky_idle(d: Ducky, run: &Run, minutes: u64, every: Duration) -> IdleRun {
    let image = warm(&d);
    let watch = WslWatch::start(run);
    let began = Instant::now();
    let began_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let mut events = Vec::new();
    let id = run_up(&d, &image);
    events.push((began.elapsed(), Ev::Start(id.clone())));
    run_down(&d, &id);
    events.push((began.elapsed(), Ev::Stop(id.clone())));
    let stopped = Instant::now();
    let grace = Duration::from_secs(env_u64("DUCKY_SOAK_IDLE_MINUTES", 10) * 60);
    let mut prev = d.call("ducky_health", json!({}), CALL).ok().value;
    let missing = unmeasured(&prev);
    let (mut samples, mut kept) = (Vec::new(), BTreeSet::new());
    let end = began + Duration::from_secs(minutes * 60);
    while Instant::now() < end && !idle_restart(&events, grace) {
        // Every sample reopens the inventory: once the VM is gone that must not wake the engine.
        let (s, k) = ducky_sample(&d, &run.root, began.elapsed());
        events.push((s.at, Ev::InventoryOpen));
        kept.extend(k);
        samples.push(s);
        let now = d.call("ducky_health", json!({}), CALL).ok().value;
        events.extend(health_events(&prev, &now, began.elapsed()));
        prev = now;
        // Until the next sample: near the idle time, the VM's state is read every few seconds.
        let next = Instant::now() + every;
        loop {
            let left = next.saturating_duration_since(Instant::now());
            let pause = exit_watch_pause(stopped.elapsed(), vm_running(&prev) == Some(true), grace, every).min(left);
            std::thread::sleep(pause);
            if Instant::now() >= next {
                break;
            }
            let now = d.call("ducky_health", json!({}), CALL).ok().value;
            events.extend(health_events(&prev, &now, began.elapsed()));
            prev = now;
        }
    }
    let booted_by = if idle_restart(&events, grace) { watch.came_back(began_ms, &events) } else { String::new() };
    IdleRun { samples, kept: kept.into_iter().collect(), idle: idle_check(&events, grace), unmeasured: missing, booted_by }
}

// -- the raw-engine reference (S9.25)

fn compose(engine: &str, run: &Run, files: &[&str], args: &[&str], limit: Duration) -> Result<Output, String> {
    let mut c = Command::new(engine);
    c.arg("compose").args(["-p", &run.ns]).current_dir(dir());
    for f in files {
        c.arg("-f").arg(dir().join(f));
    }
    c.args(args).envs(run.env(&lock(), native_platform().unwrap()));
    run_for(&mut c, limit)
}

fn ok(step: &str, r: Result<Output, String>) {
    match r {
        Ok(o) if o.status.success() => {}
        Ok(o) => panic!("{step}: {}", String::from_utf8_lossy(&o.stderr)),
        Err(e) => panic!("{step}: {e}"),
    }
}

/// Takes the project down (volumes too) on any exit, panics included: only this run's namespace.
struct Down<'a>(&'a str, &'a Run);

impl Drop for Down<'_> {
    fn drop(&mut self) {
        let _ = compose(self.0, self.1, &["compose.yaml"], &["down", "-v", "--remove-orphans"], STEP);
    }
}

/// ponytail: per-OS process probes, no new dependency; macOS reports no handle count.
fn backend_counts(pid: u32) -> (u64, u64, u64, String) {
    let num = |s: &str| s.trim().parse::<u64>().unwrap_or_default();
    if cfg!(windows) {
        let ps = format!("$p=Get-Process -Id {pid}; \"$($p.PrivateMemorySize64) $($p.HandleCount) $($p.Threads.Count) $($p.Threads.Id)\"");
        let out = run_for(Command::new("powershell").args(["-NoProfile", "-Command", &ps]), Duration::from_secs(30));
        let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let v: Vec<u64> = text.split_whitespace().map(num).collect();
        let names = by_name(v.iter().skip(3).map(|id| thread_name(*id as u32)));
        return (v.first().copied().unwrap_or_default(), v.get(1).copied().unwrap_or_default(), v.get(2).copied().unwrap_or_default(), names);
    }
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        let field = |k: &str| status.lines().find(|l| l.starts_with(k)).map_or(0, |l| num(l[k.len()..].trim_end_matches("kB")));
        let open = std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
        let open: Vec<String> = open.map(|fd| std::fs::read_link(fd.path()).unwrap_or_default().to_string_lossy().into_owned()).collect();
        let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
        let names = by_name(tasks.map(|t| std::fs::read_to_string(t.path().join("comm")).unwrap_or_default().trim().to_string()));
        return (field("VmRSS:") << 10, handles(&open), field("Threads:"), format!("{names} | {}", by_name(open.iter().map(|to| kind(pid, to)))));
    }
    let out = run_for(Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]), Duration::from_secs(30));
    (out.map_or(0, |o| num(&String::from_utf8_lossy(&o.stdout)) << 10), 0, 0, String::new())
}

/// The handles that count. SQLite keeps the database file of a closed connection open while
/// another connection holds a lock (closing it would drop that lock) and gives it to the next
/// one: a file then has more handles than connections (one `-wal` each), never more than were
/// open at once. Up to four of those are no growth.
fn handles(open: &[String]) -> u64 {
    let of = |name: &str| open.iter().filter(|to| *to == name).count() as u64;
    let databases: BTreeSet<&str> = open.iter().filter_map(|to| to.strip_suffix("-wal")).collect();
    let kept: u64 = databases.iter().map(|db| of(db).saturating_sub(of(&format!("{db}-wal"))).min(4)).sum();
    open.len() as u64 - kept
}

/// What a handle leads to, for a failure's text: a file's name, a socket's ports and state
/// (`08`: the other side closed it and this one did not).
fn kind(pid: u32, to: &str) -> String {
    let Some(inode) = to.strip_prefix("socket:[").and_then(|rest| rest.strip_suffix(']')) else {
        return if to.starts_with("pipe:") { "pipe".into() } else { to.rsplit('/').next().unwrap_or_default().into() };
    };
    for (net, at) in [("tcp", 9), ("tcp6", 9), ("unix", 6)] {
        let table = std::fs::read_to_string(format!("/proc/{pid}/net/{net}")).unwrap_or_default();
        let Some(row) = table.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|w| w.get(at) == Some(&inode)) else { continue };
        let port = |hex: &str| hex.rsplit(':').next().and_then(|p| u32::from_str_radix(p, 16).ok()).unwrap_or_default();
        return if net == "unix" { format!("unix {}", row.get(7).unwrap_or(&"(no path)")) } else { format!("{net} {}-{} state {}", port(row[1]), port(row[2]), row[3]) };
    }
    "socket".into()
}

/// `tokio-rt-worker x9, sandbox-vm-idle x1`: each name once, with how many threads have it.
fn by_name(names: impl Iterator<Item = String>) -> String {
    let mut counts = std::collections::BTreeMap::<String, u32>::new();
    for name in names {
        *counts.entry(if name.is_empty() { "(no name)".into() } else { name }).or_default() += 1;
    }
    counts.iter().map(|(name, n)| format!("{name} x{n}")).collect::<Vec<_>>().join(", ")
}

/// The name a thread was spawned with: Rust gives it to Windows as the thread's description.
#[cfg(windows)]
fn thread_name(id: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: the handle is checked before use and closed once; the text is a string Windows
    // ends with 0, copied before it is freed.
    unsafe {
        let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id);
        if thread.is_null() {
            return "(ended)".into();
        }
        let mut text = std::ptr::null_mut();
        let got = GetThreadDescription(thread, &mut text);
        CloseHandle(thread);
        if got < 0 || text.is_null() {
            return String::new();
        }
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        let name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        name
    }
}

#[cfg(not(windows))]
fn thread_name(_id: u32) -> String {
    String::new() // read from /proc by the caller
}

#[test]
fn soak_a_file_sqlite_keeps_for_its_next_connection_is_no_growth() {
    let open = |files: usize, connections: usize| {
        let mut all = vec!["/d/ducky.db".to_string(); files];
        all.extend(vec!["/d/ducky.db-wal".to_string(); connections]);
        all.extend(["/d/ducky.db-shm", "/d/users.lock", "pipe:[7]", "pipe:[8]"].map(String::from));
        handles(&all)
    };
    let settled = open(6, 6);
    assert_eq!(settled, 16);
    assert_eq!(open(7, 6), settled, "one kept file");
    assert_eq!(open(7, 7), settled + 2, "one more connection counts");
    assert_eq!(open(56, 6), settled + 46, "a file left open at each cycle counts");
    assert_eq!((kind(0, "/d/ducky.db").as_str(), kind(0, "pipe:[7]").as_str(), kind(0, "socket:[9]").as_str()), ("ducky.db", "pipe", "socket"));
}

#[test]
fn soak_driver_counts_threads_by_name() {
    assert_eq!(by_name(["b", "a", "", "b"].into_iter().map(String::from)), "(no name) x1, a x1, b x2");
    if cfg!(target_os = "macos") {
        return; // no thread list there
    }
    let (stop, wait) = std::sync::mpsc::channel::<()>();
    let (up, ready) = std::sync::mpsc::channel();
    let held = std::thread::Builder::new().name("soak-named".into()).spawn(move || {
        up.send(()).unwrap();
        let _ = wait.recv();
    }).unwrap();
    ready.recv().unwrap();
    let (_, _, threads, names) = backend_counts(std::process::id());
    drop(stop);
    held.join().unwrap();
    assert!(threads > 1 && names.contains("soak-named x1"), "{threads}: {names}");
}

fn engine_sample(engine: &str, run: &Run, pid: Option<u32>, at: Duration) -> Sample {
    let label = format!("label=com.docker.compose.project={}", run.ns);
    let ids = |args: &[&str]| -> Vec<String> {
        let out = run_for(Command::new(engine).args(args), Duration::from_secs(60)).unwrap();
        String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
    };
    let containers = ids(&["ps", "-q", "--filter", &label]);
    let mut owned = ids(&["ps", "-a", "-q", "--filter", &label]);
    owned.extend(ids(&["volume", "ls", "-q", "--filter", &label]));
    let (backend_bytes, handles, threads, thread_names) = pid.map_or((0, 0, 0, String::new()), backend_counts);
    Sample { at, backend_bytes, handles, threads, thread_names, processes: containers.len() as u64, owned,
        disk_bytes: dir_bytes(&run.root), ..Sample::default() }
}

fn backend_pid() -> Option<u32> {
    env_var("DUCKY_SOAK_BACKEND_PID").and_then(|p| p.trim().parse().ok())
}

fn engine_cycles(engine: &str, run: &Run, began: Instant) -> Vec<Sample> {
    let _down = Down(engine, run);
    let mut samples = Vec::new();
    for i in 0..CYCLES {
        ok("create", compose(engine, run, &["compose.yaml"], &["up", "-d", "--wait"], STEP));
        ok("update", compose(engine, run, &["compose.yaml", "compose.api-v2.yaml"], &["up", "-d", "--wait"], STEP));
        ok("stop", compose(engine, run, &["compose.yaml"], &["stop"], STEP));
        ok("remove", compose(engine, run, &["compose.yaml"], &["down", "-v"], STEP));
        if i % 10 == 5 {
            // Interrupted start, then cancel: the cut-off `up` may or may not have finished.
            let _ = compose(engine, run, &["compose.yaml"], &["up", "-d"], Duration::from_secs(2));
            ok("cancel", compose(engine, run, &["compose.yaml"], &["down", "-v", "--remove-orphans"], STEP));
        }
        std::thread::sleep(Duration::from_secs(2));
        samples.push(engine_sample(engine, run, backend_pid(), began.elapsed()));
    }
    samples
}

fn engine_idle(engine: &str, run: &Run, minutes: u64, every: Duration) -> Vec<Sample> {
    let _down = Down(engine, run);
    ok("create", compose(engine, run, &["compose.yaml"], &["up", "-d", "--wait"], STEP));
    ok("remove", compose(engine, run, &["compose.yaml"], &["down", "-v"], STEP));
    let began = Instant::now();
    let end = began + Duration::from_secs(minutes * 60);
    let mut samples = Vec::new();
    while Instant::now() < end {
        samples.push(engine_sample(engine, run, backend_pid(), began.elapsed()));
        std::thread::sleep(every);
    }
    samples
}

/// Measured evidence goes to `DUCKY_SOAK_OUT`, one file per case and machine.
fn keep_evidence(case: &str, v: &Value) {
    let Some(out) = std::env::var_os("DUCKY_SOAK_OUT") else { return };
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "this-pc".into());
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(Path::new(&out).join(format!("{case}-{host}.json")), serde_json::to_string_pretty(v).unwrap()).unwrap();
}

/// No engine here and none required: unsupported, said out loud and kept as evidence too.
fn skipped(case: &str, why: &str) {
    keep_evidence(case, &json!({"driver": "ducky", "unsupported": why, "line": unsupported_line(&format!("soak::{case}"), why)}));
    unsupported(&format!("soak::{case}"), why);
}

/// The live cases share one machine, and the idle case judges the machine's own stop: another
/// case's running containers hold that stop off (a stop under them would end them), so one
/// live case runs at a time, whatever `--test-threads` says.
static ONE_LIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn one_live_case() -> std::sync::MutexGuard<'static, ()> {
    ONE_LIVE.lock().unwrap_or_else(|p| p.into_inner())
}

/// 50 create, update, stop and remove cycles with an interrupted start and a cancelled run
/// every tenth, through Ducky's image runs (or the raw-engine reference).
#[test]
#[ignore = "soak: 50 cycles through Ducky"]
fn soak_live_restart_cycles_leave_no_orphans() {
    let _alone = one_live_case();
    let case = "soak_live_restart_cycles_leave_no_orphans";
    let (run, began) = (Run::new(), Instant::now());
    let warmup = env_u64("DUCKY_SOAK_WARMUP", WARMUP as u64) as usize;
    let (driver, warmup, (samples, kept, pid)) = match driver() {
        Driver::Ducky => ("ducky", warmup, {
            let d = match Ducky::start(&run) {
                Ok(d) => d,
                Err(why) => return skipped(case, &why),
            };
            let (s, k, pid) = ducky_cycles(d, &run, began, warmup);
            (s, k, Some(pid))
        }),
        // The raw engine keeps none of Ducky's histories: nothing to warm.
        Driver::Engine(engine) => ("reference", 0, (engine_cycles(&engine, &run, began), Vec::new(), backend_pid())),
    };
    let keep: Vec<&str> = kept.iter().map(String::as_str).collect();
    let findings = judge(judged(&samples, warmup), &keep);
    keep_evidence(case, &json!({"driver": driver, "seconds": began.elapsed().as_secs(), "backend_pid": pid, "cycles": CYCLES,
        "warmup": warmup, "partial": driver == "ducky" && warmup < WARMUP,
        "kept": kept, "findings": format!("{findings:?}"), "samples": samples.iter().map(Sample::to_json).collect::<Vec<_>>(),
        "unmeasured": ["VM memory", "engine calls per refresh"]}));
    // Straight to stderr, past the test's capture: a pass shows how close it was too.
    let counts: Vec<String> = judged(&samples, warmup).iter().map(|s| s.threads.to_string()).collect();
    let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("soak: threads per judged cycle: {}\n", counts.join(" ")).as_bytes());
    let names: Vec<String> = judged(&samples, warmup).iter().map(|s| format!("{:.0} s: {} threads, {} handles ({})", s.at.as_secs_f64(), s.threads, s.handles, s.thread_names)).collect();
    assert_eq!(findings, vec![], "{case} ({driver})\nper judged cycle:\n{}", names.join("\n"));
}

/// Stopped for `DUCKY_SOAK_MINUTES` (default 120; less is partial), sampled every
/// `DUCKY_SOAK_EVERY_S`: nothing owned stays, nothing grows, the VM exits by the idle grace
/// plus 60 s, no sampling or engine wakeup after that, the watchdog stays on while needed.
#[test]
#[ignore = "soak: two-hour idle window through Ducky"]
fn soak_live_idle_window_stays_flat() {
    let _alone = one_live_case();
    let case = "soak_live_idle_window_stays_flat";
    let (minutes, every) = (env_u64("DUCKY_SOAK_MINUTES", 120), Duration::from_secs(env_u64("DUCKY_SOAK_EVERY_S", 60).max(1)));
    let run = Run::new();
    let (driver, r) = match driver() {
        Driver::Ducky => match Ducky::start(&run) {
            Ok(d) => ("ducky", ducky_idle(d, &run, minutes, every)),
            Err(why) => return skipped(case, &why),
        },
        Driver::Engine(engine) => {
            let samples = engine_idle(&engine, &run, minutes, every);
            ("reference", IdleRun { samples, kept: Vec::new(), idle: Err("not measured on the reference path".into()), unmeasured: vec!["VM state", "background sampling", "engine calls", "watchdog"], booted_by: String::new() })
        }
    };
    let keep: Vec<&str> = r.kept.iter().map(String::as_str).collect();
    let findings = judge(&r.samples, &keep);
    let idle = verdict(r.idle.clone(), &r.unmeasured);
    keep_evidence(case, &json!({"driver": driver, "minutes": minutes, "partial": minutes < 120, "every_s": every.as_secs(),
        "findings": format!("{findings:?}"), "idle": format!("{:?}", r.idle), "unmeasured": r.unmeasured, "verdict": format!("{idle:?}"),
        "samples": r.samples.iter().map(Sample::to_json).collect::<Vec<_>>(), "unchecked": ["panel visible vs hidden"]}));
    // Said first: the soak stopped there, so its samples are too few to judge.
    if !r.booted_by.is_empty() {
        panic!("{case}: {}; what ran before the VM came back:\n{}", idle.unwrap_err(), r.booted_by);
    }
    assert!(r.samples.len() <= history_cap(HISTORY_WINDOW, every) + 1, "history bounded by the 24-hour window");
    assert_eq!(findings, vec![], "{case} ({driver})");
    if driver == "ducky" {
        idle.unwrap_or_else(|e| panic!("{case}: {e}"));
    }
}

// -- plain checks of the driver (no backend, no engine)

/// Run side by side, the cycles case kept the machine busy past the idle case's deadline
/// (walls soak-x64: `VM still up after the last stop, deadline 660s`).
#[test]
fn soak_driver_runs_the_live_cases_one_at_a_time() {
    let source = include_str!("soak.rs");
    for case in ["fn soak_live_restart_cycles_leave_no_orphans() {", "fn soak_live_idle_window_stays_flat() {"] {
        let body = &source[source.find(case).unwrap_or_else(|| panic!("{case}")) + case.len()..];
        assert!(body.trim_start().starts_with("let _alone = one_live_case();"), "{case} takes the one-live-case lock first");
    }
    let first = one_live_case();
    assert!(ONE_LIVE.try_lock().is_err(), "a second live case waits");
    drop(first);
}

/// A VM that came back by itself is reported with every program that started or ended between
/// its stop and its comeback.
#[test]
fn soak_driver_names_what_ran_before_the_vm_came_back() {
    let began = 1_800_000_000_000u64;
    let at = |s: u64, what: &str| format!("{} {what}\n", began + s * 1000);
    let log = [at(100, "ran early.exe pid 4 parent 1 "), at(640, "ran podman.exe pid 5 parent 1 machine stop a"), at(700, "ran wsl.exe pid 9 parent 8 wsl -u root -d podman-a sh"), at(701, "ran vmmemWSL pid 11 parent 1 "), at(720, "ran late.exe pid 12 parent 1 ")].concat();
    let events = [(t(8), Ev::Stop("a".into())), (t(650), Ev::VmExit), (t(714), Ev::VmStart)];
    assert_eq!(came_back(&log, began, &events), "-10.0 s ran podman.exe pid 5 parent 1 machine stop a\n+50.0 s ran wsl.exe pid 9 parent 8 wsl -u root -d podman-a sh\n+51.0 s ran vmmemWSL pid 11 parent 1");
    let busy: String = (0..400).map(|i| at(655, &format!("ran other.exe pid {i} parent 1 "))).collect();
    assert_eq!(came_back(&(busy + &log), began, &events).lines().count(), 150, "the last lines before the comeback");
    assert_eq!(came_back("", began, &events), "the watch saw no program start or end");
    assert_eq!(came_back(&log, began, &events[..2]), "the VM did not come back");
    #[cfg(windows)]
    assert!(!WSL_WATCH.contains("wsl.exe"), "the watch never asks WSL: that alone can keep its VM up");
    // The soak ends there: a VM start with nothing to run, never the start of a job.
    let grace = Duration::from_secs(600);
    let mut events = vec![(t(0), Ev::Start("a".into())), (t(8), Ev::Stop("a".into())), (t(650), Ev::VmExit)];
    assert!(!idle_restart(&events, grace));
    events.push((t(714), Ev::VmStart));
    assert!(idle_restart(&events, grace));
}

#[test]
fn soak_driver_judges_only_the_cycles_after_warmup() {
    assert_eq!(WARMUP, 69, "256 kept answers / 4 a cycle, rounded up, plus 5");
    let growing = |i: usize| Sample { backend_bytes: (200 << 20) + (i as u64) * (64 << 10), ..base(i) };
    // Growing warm-up (histories filling), then flat judged cycles: clean.
    let s: Vec<Sample> = (0..WARMUP + CYCLES).map(|i| if i < WARMUP { growing(i) } else { base(i) }).collect();
    assert_eq!(judged(&s, WARMUP).len(), CYCLES);
    assert_eq!(judge(judged(&s, WARMUP), &[]), vec![]);
    // Flat warm-up, then growing judged cycles: still Monotonic.
    let s: Vec<Sample> = (0..WARMUP + CYCLES).map(|i| if i < WARMUP { base(i) } else { growing(i) }).collect();
    assert_eq!(judge(judged(&s, WARMUP), &[]), vec![Finding::Monotonic("backend memory")]);
    // A warm-up longer than the run leaves nothing to judge: too short, never a pass.
    assert_eq!(judged(&s, s.len() + 1).len(), 0);
}

#[test]
fn soak_driver_defaults_to_ducky() {
    assert_eq!(driver_from(None, None), Ok(Driver::Ducky));
    assert_eq!(driver_from(None, Some("podman")), Ok(Driver::Ducky), "the engine variable alone does not switch");
    assert_eq!(driver_from(Some("0"), Some("docker")), Ok(Driver::Ducky));
}

#[test]
fn soak_driver_reference_path_needs_the_variable() {
    assert!(driver_from(Some("1"), None).unwrap_err().contains("DUCKY_FIXTURE_ENGINE"));
    assert!(driver_from(Some("1"), Some("  ")).is_err());
    assert_eq!(driver_from(Some("1"), Some("docker")), Ok(Driver::Engine("docker".into())));
}

#[test]
fn soak_driver_missing_backend_is_a_failure() {
    assert!(backend_exe_from(None, None).unwrap_err().contains("Ducky-Backend"));
    let gone = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-such-Ducky-Backend.exe");
    assert!(backend_exe_from(Some(gone), None).unwrap_err().contains("not found"));
    let run = Run::new();
    let exe = run.root.join("Ducky-Backend");
    std::fs::write(&exe, "").unwrap();
    assert_eq!(backend_exe_from(None, exe.to_str()), Ok(exe));
}

#[test]
fn soak_driver_unknown_tool_reads_as_broken() {
    let rpc = |text: &str, is_error: bool| json!({"result": {"content": [{"type": "text", "text": text}], "isError": is_error}});
    assert_eq!(Reply::from_rpc("sandbox_stack_up", &rpc("Unknown tool: sandbox_stack_up", true)).answer, Answer::Broken);
    assert_eq!(Reply::from_rpc("sandbox_stack_up", &rpc(r#"{"ok": false, "code": "unknown_tool", "error": "x"}"#, true)).answer, Answer::Broken);
    assert_eq!(Reply::from_rpc("t", &json!({"error": {"code": -32601, "message": "no"}})).answer, Answer::Broken);
    assert_eq!(Reply::from_rpc("t", &json!({"id": 1})).answer, Answer::Broken);
    assert_eq!(Reply::from_rpc("t", &rpc(r#"{"ok": false, "error": "over_budget"}"#, true)).answer, Answer::Refused);
    let fine = Reply::from_rpc("sandbox_stack_up", &rpc(r#"{"ok": true, "revision": "r1"}"#, false));
    assert_eq!((fine.answer, fine.value["revision"].as_str()), (Answer::Ok, Some("r1")));
    let broken = Reply::from_rpc("sandbox_job_cancel", &rpc("Unknown tool: sandbox_job_cancel", true));
    let why = std::panic::catch_unwind(|| broken.ok()).unwrap_err();
    let why = why.downcast_ref::<String>().unwrap();
    assert!(why.contains("sandbox_job_cancel") && why.contains("broken"), "{why}");
}

#[test]
fn soak_driver_unexposed_event_source_reads_as_unmeasured() {
    let health = json!({"ok": true, "sandbox_vm": {"state": "stopped", "containers": 0}});
    assert_eq!(unmeasured(&health), vec!["background sampling", "engine calls", "watchdog"]);
    assert!(verdict(Ok(t(30)), &unmeasured(&health)).unwrap_err().contains("unmeasured, not passed: background sampling"));
    assert_eq!(verdict(Ok(t(30)), &[]), Ok(t(30)));
    assert_eq!(verdict(Err("late".into()), &[]), Err("late".into()));
    assert_eq!(unmeasured(&json!({})).len(), SOURCES.len(), "nothing exposed, nothing measured");
    // Exposed sources turn into idle events.
    let a = json!({"x": {"sandbox_vm": {"state": "ready"}, "sampler_ticks": 4, "engine_calls": 9, "watchdog": true}});
    let b = json!({"x": {"sandbox_vm": {"state": "stopped"}, "sampler_ticks": 5, "engine_calls": 9, "watchdog": "off"}});
    assert!(unmeasured(&a).is_empty());
    assert_eq!(health_events(&a, &b, t(7)), vec![(t(7), Ev::VmExit), (t(7), Ev::SamplerTick), (t(7), Ev::WatchdogOff)]);
    assert_eq!(health_events(&b, &a, t(8)), vec![(t(8), Ev::VmStart)]);
}

#[test]
fn soak_driver_reads_the_vm_state_from_sandbox_idle_not_the_storage_row() {
    // `ducky_health`'s own order: `storage` (with the self-care `sandbox_vm` row) before `sandbox_idle`.
    let answer = |state: &str| {
        json!({"ok": true, "storage": {"chats_mb": 1, "sandbox_vm": {"name": "Sandbox VM", "total_mb": 3584, "offer": {"action": "sandbox_vm_remove"}}},
            "sandbox_idle": {"sandbox_vm": {"state": state, "containers": 0}, "sampler_ticks": 4, "engine_calls": 9, "watchdog": true}})
    };
    let (up, down) = (answer("ready"), answer("stopped"));
    assert_eq!((vm_running(&up), vm_running(&down)), (Some(true), Some(false)));
    assert_eq!(health_events(&up, &down, t(600)), vec![(t(600), Ev::VmExit)], "the VM's exit is seen");
    assert!(unmeasured(&up).is_empty());
    // Without its `sandbox_idle` the VM state is unmeasured, never the storage row's.
    let no_idle = json!({"ok": true, "storage": up["storage"].clone()});
    assert_eq!(vm_running(&no_idle), None);
}

#[test]
fn soak_driver_reads_image_runs() {
    // `sandbox_output` of a background image run: still going, ended, refused.
    assert!(still_up(&json!({"ok": true, "session_id": "image-1", "running": true, "output": ""})));
    assert!(!still_up(&json!({"ok": true, "running": false, "exit_code": 125, "output": "Error: statfs /ducky/data/x/work"})));
    assert!(!still_up(&json!({"ok": false, "error": "No background sandbox run image-9 in this chat."})));
    // `sandbox_stop`: stopped, already ended, or not stopped.
    assert!(stopped(&json!({"ok": true, "session_id": "image-1", "stopped": true, "container": "c"})));
    assert!(stopped(&json!({"ok": true, "session_id": "image-1", "stopped": false, "already_finished": true})));
    assert!(!stopped(&json!({"ok": true, "stopped": false})));
    assert!(!stopped(&json!({"ok": false, "error": "No background sandbox run image-9 in this chat."})));
    // The image the soak runs is the pinned one the image cases use, when this platform has it.
    if native_platform().is_some() {
        assert!(soak_image().contains("@sha256:"), "{}", soak_image());
    }
}
