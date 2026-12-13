//! Restart and idle cost (S9.26): repeated create, update, stop and remove cycles, idle exit,
//! leak attribution, bounded history, budgets and cleanup. Fixture cases need no engine; the
//! `soak_live_*` cases (ignored) drive a real engine and run only in the final test phase.
//!
//! Wire into the harness with `#[path = "desktop_cases/soak.rs"] mod soak;` in desktop_cases.rs.
//! Filters: see `FILTERS` (`cargo test -p backend --test desktop_cases soak_`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::support::*;

/// Every filter the harness runs; `soak_filters_each_match_cases` rejects a zero-test match.
pub const FILTERS: &[&str] = &["soak_", "soak_judge_", "soak_idle_", "soak_store_", "soak_budget_", "soak_live_"];
pub const CYCLES: usize = 50;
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
    pub disk_bytes: u64,
    /// Measured cache: excluded from disk growth.
    pub cache_bytes: u64,
    /// Explicitly saved data: excluded from disk growth.
    pub retained_bytes: u64,
    /// Owned job, container and volume IDs alive at this sample.
    pub owned: Vec<String>,
    pub vm_running: bool,
}

impl Sample {
    fn unexplained_disk(&self) -> u64 {
        self.disk_bytes.saturating_sub(self.cache_bytes + self.retained_bytes)
    }

    fn to_json(&self) -> Value {
        json!({"at_s": self.at.as_secs_f64(), "backend": self.backend_bytes, "vm": self.vm_bytes, "cores": self.cores,
            "processes": self.processes, "handles": self.handles, "threads": self.threads, "disk": self.disk_bytes,
            "cache": self.cache_bytes, "retained": self.retained_bytes, "owned": self.owned, "vm_running": self.vm_running})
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
    let sized: [(&'static str, fn(&Sample) -> u64, u64); 2] =
        [("backend memory", |x| x.backend_bytes, LEAK_BYTES), ("disk", Sample::unexplained_disk, DISK_SLACK)];
    for (what, f, slack) in sized {
        let (a, b) = pair(f);
        if b.saturating_sub(a) > slack {
            out.push(Finding::Growth { what, first: a, last: b });
        } else if b > a && s.windows(2).all(|w| f(&w[0]) <= f(&w[1])) {
            out.push(Finding::Monotonic(what));
        }
    }
    let counts: [(&'static str, fn(&Sample) -> u64); 3] =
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

// ---- live cases: a real engine, final test phase only ----

/// The value of `var`, or an explicit skip. `DUCKY_SOAK_REQUIRE=1` turns a skip into a failure.
fn need(case: &str, var: &str) -> Option<String> {
    match std::env::var(var) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => {
            assert!(std::env::var_os("DUCKY_SOAK_REQUIRE").is_none(), "{case}: needs {var}");
            eprintln!("SKIP {case}: set {var}");
            None
        }
    }
}

const STEP: Duration = Duration::from_secs(300);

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
fn backend_counts(pid: u32) -> (u64, u64, u64) {
    let num = |s: &str| s.trim().parse::<u64>().unwrap_or_default();
    if cfg!(windows) {
        let ps = format!("$p=Get-Process -Id {pid}; \"$($p.PrivateMemorySize64) $($p.HandleCount) $($p.Threads.Count)\"");
        let out = run_for(Command::new("powershell").args(["-NoProfile", "-Command", &ps]), Duration::from_secs(30));
        let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let v: Vec<u64> = text.split_whitespace().map(num).collect();
        return (v.first().copied().unwrap_or_default(), v.get(1).copied().unwrap_or_default(), v.get(2).copied().unwrap_or_default());
    }
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        let field = |k: &str| status.lines().find(|l| l.starts_with(k)).map_or(0, |l| num(l[k.len()..].trim_end_matches("kB")));
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |d| d.count() as u64);
        return (field("VmRSS:") << 10, fds, field("Threads:"));
    }
    let out = run_for(Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]), Duration::from_secs(30));
    (out.map_or(0, |o| num(&String::from_utf8_lossy(&o.stdout)) << 10), 0, 0)
}

fn live_sample(engine: &str, run: &Run, pid: Option<u32>, at: Duration) -> Sample {
    let label = format!("label=com.docker.compose.project={}", run.ns);
    let ids = |args: &[&str]| -> Vec<String> {
        let out = run_for(Command::new(engine).args(args), Duration::from_secs(60)).unwrap();
        String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
    };
    let containers = ids(&["ps", "-q", "--filter", &label]);
    let mut owned = ids(&["ps", "-a", "-q", "--filter", &label]);
    owned.extend(ids(&["volume", "ls", "-q", "--filter", &label]));
    let (backend_bytes, handles, threads) = pid.map_or((0, 0, 0), backend_counts);
    Sample { at, backend_bytes, handles, threads, processes: containers.len() as u64, owned,
        disk_bytes: dir_bytes(&run.root), ..Sample::default() }
}

/// Measured evidence goes to `DUCKY_SOAK_OUT`, one file per case and machine.
fn keep_evidence(case: &str, v: &Value) {
    let Some(out) = std::env::var_os("DUCKY_SOAK_OUT") else { return };
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "this-pc".into());
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(Path::new(&out).join(format!("{case}-{host}.json")), serde_json::to_string_pretty(v).unwrap()).unwrap();
}

fn backend_pid() -> Option<u32> {
    std::env::var("DUCKY_SOAK_BACKEND_PID").ok().and_then(|p| p.parse().ok())
}

/// 50 create, update, stop and remove cycles, with interrupted starts cancelled, on a real
/// engine. Needs `DUCKY_FIXTURE_ENGINE`; `DUCKY_SOAK_BACKEND_PID` adds backend memory, handles
/// and threads.
#[test]
#[ignore = "soak: 50 real cycles with an engine"]
fn soak_live_restart_cycles_leave_no_orphans() {
    let case = "soak_live_restart_cycles_leave_no_orphans";
    let Some(engine) = need(case, "DUCKY_FIXTURE_ENGINE") else { return };
    let run = Run::new();
    let _down = Down(&engine, &run);
    let (pid, began) = (backend_pid(), Instant::now());
    let mut samples = Vec::new();
    for i in 0..CYCLES {
        ok("create", compose(&engine, &run, &["compose.yaml"], &["up", "-d", "--wait"], STEP));
        ok("update", compose(&engine, &run, &["compose.yaml", "compose.api-v2.yaml"], &["up", "-d", "--wait"], STEP));
        ok("stop", compose(&engine, &run, &["compose.yaml"], &["stop"], STEP));
        ok("remove", compose(&engine, &run, &["compose.yaml"], &["down", "-v"], STEP));
        if i % 10 == 5 {
            // Interrupted start, then cancel: the cut-off `up` may or may not have finished.
            let _ = compose(&engine, &run, &["compose.yaml"], &["up", "-d"], Duration::from_secs(2));
            ok("cancel", compose(&engine, &run, &["compose.yaml"], &["down", "-v", "--remove-orphans"], STEP));
        }
        std::thread::sleep(Duration::from_secs(2));
        samples.push(live_sample(&engine, &run, pid, began.elapsed()));
    }
    let findings = judge(&samples, &[]);
    keep_evidence(case, &json!({"seconds": began.elapsed().as_secs(), "backend_pid": pid, "cycles": CYCLES,
        "findings": format!("{findings:?}"), "samples": samples.iter().map(Sample::to_json).collect::<Vec<_>>(),
        "unchecked": ["VM state", "engine calls per refresh"]}));
    assert_eq!(findings, vec![], "{case}");
}

/// The project idles stopped for `DUCKY_SOAK_MINUTES` (default 120; less is a partial run)
/// sampled every `DUCKY_SOAK_EVERY_S` (default 60): nothing owned stays, nothing grows.
#[test]
#[ignore = "soak: two-hour idle window with an engine"]
fn soak_live_idle_window_stays_flat() {
    let case = "soak_live_idle_window_stays_flat";
    let Some(engine) = need(case, "DUCKY_FIXTURE_ENGINE") else { return };
    let env_u64 = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (minutes, every) = (env_u64("DUCKY_SOAK_MINUTES", 120), Duration::from_secs(env_u64("DUCKY_SOAK_EVERY_S", 60).max(1)));
    let run = Run::new();
    let _down = Down(&engine, &run);
    ok("create", compose(&engine, &run, &["compose.yaml"], &["up", "-d", "--wait"], STEP));
    ok("remove", compose(&engine, &run, &["compose.yaml"], &["down", "-v"], STEP));
    let (pid, began) = (backend_pid(), Instant::now());
    let end = began + Duration::from_secs(minutes * 60);
    let mut samples = Vec::new();
    while Instant::now() < end {
        samples.push(live_sample(&engine, &run, pid, began.elapsed()));
        std::thread::sleep(every);
    }
    let findings = judge(&samples, &[]);
    assert!(samples.len() <= history_cap(HISTORY_WINDOW, every) + 1, "history bounded by the 24-hour window");
    keep_evidence(case, &json!({"minutes": minutes, "partial": minutes < 120, "every_s": every.as_secs(),
        "findings": format!("{findings:?}"), "samples": samples.iter().map(Sample::to_json).collect::<Vec<_>>(),
        "unchecked": ["VM exit at idle grace + 60 s", "panel visible vs hidden", "engine wakeups on inventory reopen"]}));
    assert_eq!(findings, vec![], "{case}");
}
