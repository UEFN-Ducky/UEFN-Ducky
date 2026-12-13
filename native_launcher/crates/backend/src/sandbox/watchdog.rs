//! Ducky's resource watchdog (S8.31): where the OS can't hold a cap, Ducky checks the
//! numbers and stops what passed.
//!
//! macOS can't cap a group of programs, an older WSL can't cap containers (S6.14's `each`
//! and `watched`), and no OS caps the sum of sandbox apps. [`run`] lives only while there is
//! something to watch: [`wake`] starts it (`programs::start`, a sandbox terminal's run,
//! `vm::hold`) and it ends at the first tick with nothing left. Each tick (5 s) takes a
//! snapshot without containers; every third (15 s), and only below caps level `total`, with
//! them. [`Watchdog::decide`] is pure: the snapshot, the rows' caps, the budgets and what the
//! OS holds go in, actions come out.
//!
//! A floor, not a wall: memory may pass a cap for two ticks before it is stopped. What the
//! OS already holds is never stopped, nor are Ducky's own processes. A lowered priority
//! stays until the program restarts on macOS and Linux (an unprivileged Ducky can't raise it
//! back).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::proc;

use super::programs;
use super::stats::{Measure, Meter, Row, Snapshot, Target};
use super::vm::exit::Ended;
use super::vm::limits::Budgets;

pub const TICK: Duration = Duration::from_secs(5);
/// Containers are measured every third tick (S6.14's `WATCH_EVERY`, 15 s).
const CONTAINER_EVERY: u32 = 3;
/// Ticks in a row over a memory cap or budget before something is stopped.
const STRIKES: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    App,
    Terminal,
    Container,
    Cluster,
}

impl Kind {
    fn is_container(self) -> bool {
        matches!(self, Kind::Container | Kind::Cluster)
    }
}

/// One watched row: what the meter measures, plus its CPU cap and who holds its caps.
#[derive(Clone, Debug, PartialEq)]
pub struct Watched {
    /// Its name (unique across chats), sandbox, what it is made of and its memory cap.
    pub target: Target,
    pub kind: Kind,
    /// CPU cap in cores.
    pub cpus: Option<f64>,
    /// The OS holds this row's caps (a Job Object, a cgroup): it is never stopped for them.
    pub held_by_os: bool,
}

/// Which of the three budgets (S8.23) the OS holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldByOs {
    pub containers: bool,
    pub clusters: bool,
    pub apps: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Stop { name: String, why: Ended },
    LowPriority(String),
}

/// What the watchdog remembers between ticks: strikes, and what it already acted on.
#[derive(Default)]
pub struct Watchdog {
    strikes: HashMap<String, u32>,
    stopped: HashSet<String>,
    lowered: HashSet<String>,
}

impl Watchdog {
    /// A second tick in a row over: true (and the count starts over).
    fn strike(&mut self, key: &str, over: bool) -> bool {
        if !over {
            self.strikes.remove(key);
            return false;
        }
        let n = self.strikes.entry(key.to_string()).or_default();
        *n += 1;
        if *n < STRIKES {
            return false;
        }
        self.strikes.remove(key);
        true
    }

    /// What to do this tick. A row the snapshot didn't measure (a container between
    /// container ticks) keeps its strikes.
    pub fn decide(&mut self, snap: &Snapshot, rows: &[Watched], budgets: &Budgets, held: HeldByOs) -> Vec<Action> {
        // A row that is gone is forgotten: its name may come back as a new run.
        let names: HashSet<&str> = rows.iter().map(|w| w.target.name.as_str()).collect();
        self.stopped.retain(|n| names.contains(n.as_str()));
        self.lowered.retain(|n| names.contains(n.as_str()));
        self.strikes.retain(|n, _| n.starts_with("budget:") || names.contains(n.as_str()));

        let used: HashMap<&str, &Row> = snap.rows.iter().map(|r| (r.name.as_str(), r)).collect();
        let mut out = Vec::new();

        for w in rows {
            let name = w.target.name.as_str();
            let Some(r) = used.get(name) else { continue };
            if self.stopped.contains(name) || w.held_by_os {
                continue;
            }
            if let Some(cap) = w.target.limit_mb {
                if self.strike(name, r.memory_mb > cap) {
                    self.stopped.insert(name.to_string());
                    out.push(Action::Stop { name: name.to_string(), why: Ended::Cap { mb: cap } });
                    continue;
                }
            }
            // ponytail: only a process tree can be lowered; a container's CPU waits for its cgroup.
            let over_cpu = w.cpus.is_some_and(|cores| r.cpu_percent > cores * 100.0);
            if over_cpu && matches!(w.target.measure, Measure::Tree(_)) && self.lowered.insert(name.to_string()) {
                out.push(Action::LowPriority(name.to_string()));
            }
        }

        let groups = [
            ("budget:apps", budgets.apps, held.apps, false),
            ("budget:containers", budgets.containers, held.containers, true),
            ("budget:clusters", budgets.clusters, held.clusters, true),
        ];
        for (key, budget, os, containers) in groups {
            if os || (containers && !snap.containers) {
                continue;
            }
            let in_group = |w: &&Watched| match key {
                "budget:apps" => matches!(w.kind, Kind::App | Kind::Terminal),
                "budget:containers" => w.kind == Kind::Container,
                _ => w.kind == Kind::Cluster,
            };
            let members: Vec<(&Watched, &Row)> = rows
                .iter()
                .filter(in_group)
                .filter(|w| !self.stopped.contains(&w.target.name))
                .filter_map(|w| used.get(w.target.name.as_str()).map(|r| (w, *r)))
                .collect();
            let memory: u64 = members.iter().map(|(_, r)| r.memory_mb).sum();
            if self.strike(key, budget.memory_mb > 0 && memory > budget.memory_mb) {
                if let Some((w, _)) = members.iter().max_by_key(|(_, r)| r.memory_mb) {
                    self.stopped.insert(w.target.name.clone());
                    out.push(Action::Stop { name: w.target.name.clone(), why: Ended::Budget { mb: budget.memory_mb } });
                }
            }
            if containers || budget.cpus == 0 {
                continue;
            }
            let cpu: f64 = members.iter().map(|(_, r)| r.cpu_percent).sum();
            if cpu > f64::from(budget.cpus) * 100.0 {
                let busiest = members
                    .iter()
                    .filter(|(w, _)| !self.lowered.contains(&w.target.name) && matches!(w.target.measure, Measure::Tree(_)))
                    .max_by(|a, b| a.1.cpu_percent.total_cmp(&b.1.cpu_percent));
                if let Some((w, _)) = busiest {
                    self.lowered.insert(w.target.name.clone());
                    out.push(Action::LowPriority(w.target.name.clone()));
                }
            }
        }
        out
    }
}

/// S7.13's sentence for a stop Ducky made, as the tools show it.
pub fn sentence(why: &Ended) -> String {
    format!("{} Held by Ducky.", why.sentence())
}

/// What the loop needs from the PC; the wiring implements it, tests fake it.
pub trait Host: Send + Sync {
    /// Every row to watch now: sandbox apps, background runs, terminal commands, containers.
    fn rows(&self) -> Vec<Watched>;
    fn budgets(&self) -> Budgets;
    fn held(&self) -> HeldByOs;
    /// Caps level below `total` (S6.14): the OS doesn't hold every container's numbers.
    fn watch_containers(&self) -> bool;
    /// The numbers for `targets` (blocks; the loop calls it in `spawn_blocking`).
    fn snapshot(&self, targets: &[Target], with_containers: bool) -> Snapshot;
    /// Stop the row ([`stop_app`], [`stop_below`], or `podman` with [`podman_stop_args`]) and
    /// leave `sentence` where its tool reads it.
    fn stop(&self, row: &Watched, sentence: &str);
    /// Lower the row's priority ([`lower_tree`]).
    fn lower(&self, row: &Watched);
}

/// The rows worth a tick: containers only while the OS doesn't hold them.
fn watched(host: &dyn Host) -> Vec<Watched> {
    let containers = host.watch_containers();
    host.rows().into_iter().filter(|w| containers || !w.kind.is_container()).collect()
}

/// Ticks until nothing is left to watch.
pub async fn run(host: Arc<dyn Host>, tick: Duration) {
    let mut dog = Watchdog::default();
    for n in 0u32.. {
        tokio::time::sleep(tick).await;
        let rows = watched(&*host);
        if rows.is_empty() {
            break;
        }
        let with_containers = n % CONTAINER_EVERY == 0 && rows.iter().any(|w| w.kind.is_container());
        let targets: Vec<Target> = rows.iter().map(|w| w.target.clone()).collect();
        let h = Arc::clone(&host);
        let Ok(snap) = tokio::task::spawn_blocking(move || h.snapshot(&targets, with_containers)).await else { continue };
        for action in dog.decide(&snap, &rows, &host.budgets(), host.held()) {
            let (Action::Stop { name, .. } | Action::LowPriority(name)) = &action;
            let Some(row) = rows.iter().find(|w| &w.target.name == name) else { continue };
            match &action {
                Action::Stop { why, .. } => {
                    let said = sentence(why);
                    tracing::warn!(row = %name, "watchdog: {said}");
                    remember(name, &said);
                    host.stop(row, &said);
                }
                Action::LowPriority(_) => host.lower(row),
            }
        }
    }
}

static HOST: OnceLock<Arc<dyn Host>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The wiring hands its host in once; until then [`wake`] does nothing.
pub fn connect(host: Arc<dyn Host>) {
    let _ = HOST.set(host);
}

/// Something started that may need watching: start the loop unless it runs.
pub fn wake() {
    let Some(host) = HOST.get().cloned() else { return };
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    rt.spawn(async move {
        loop {
            run(Arc::clone(&host), TICK).await;
            RUNNING.store(false, Ordering::SeqCst);
            // A start between the last tick and here found RUNNING still set: look once more.
            if watched(&*host).is_empty() || RUNNING.swap(true, Ordering::SeqCst) {
                break;
            }
        }
    });
}

static REASONS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

fn remember(name: &str, sentence: &str) {
    let mut reasons = REASONS.lock().unwrap_or_else(|p| p.into_inner());
    // ponytail: unread reasons are few (one per stop); a cap keeps a forgotten pile small.
    if reasons.len() > 200 {
        reasons.clear();
    }
    reasons.insert(name.to_string(), sentence.to_string());
}

/// Why Ducky stopped the row `name`, once (a tool's answer carries it).
pub fn reason(name: &str) -> Option<String> {
    REASONS.lock().unwrap_or_else(|p| p.into_inner()).remove(name)
}

/// This backend and the launcher above it: never stopped or lowered.
fn ours(procs: &proc::Table) -> [i64; 2] {
    let me = i64::from(std::process::id());
    [me, procs.get(&me).map_or(me, |p| p.ppid)]
}

/// Lower `root` and everything it started; how many were lowered. Blocks.
pub fn lower_tree(root: i64) -> usize {
    let procs = proc::table();
    let ours = ours(&procs);
    proc::tree(&procs, root).into_iter().filter(|pid| !ours.contains(pid)).filter(|pid| proc::set_low_priority(*pid)).count()
}

/// End what the sandbox terminal's shell `shell` runs, keeping the shell; how many
/// commands ended. Blocks.
pub fn stop_below(shell: i64) -> usize {
    let procs = proc::table();
    let ours = ours(&procs);
    let Some(started) = procs.get(&shell).map(|p| p.started) else { return 0 };
    procs
        .values()
        .filter(|p| p.ppid == shell && p.pid != shell && p.started >= started && !ours.contains(&p.pid))
        .filter(|p| proc::terminate_tree(p.pid, &p.name))
        .count()
}

/// `podman stop` for one of a row's containers.
pub fn podman_stop_args(container: &str) -> Vec<String> {
    ["stop", "--time", "10", container].map(String::from).into()
}

/// The running sandbox apps as rows. Their cap is the memory asked at start: on Windows
/// the Job Object holds it, elsewhere Ducky (an rlimit caps one process, not the tree).
pub fn app_rows() -> Vec<Watched> {
    programs::all()
        .into_iter()
        .filter(|p| p.alive())
        .map(|p| Watched {
            target: Target {
                name: format!("{}/{}", p.conv_id, p.name),
                sandbox: p.conv_id.clone(),
                measure: Measure::Tree(i64::from(p.pid)),
                limit_mb: u64::try_from(p.memory_mb).ok().filter(|mb| *mb > 0),
            },
            kind: Kind::App,
            cpus: None,
            held_by_os: cfg!(windows),
        })
        .collect()
}

/// Stop the sandbox app whose helper is `pid` and leave `sentence` at the end of its log,
/// where `sandbox_output` reads it.
pub async fn stop_app(pid: i64, sentence: String) -> bool {
    let Some(prog) = programs::all().into_iter().find(|p| i64::from(p.pid) == pid) else { return false };
    prog.stop(Duration::from_secs(5)).await;
    let log = prog.log.clone();
    let _ = tokio::task::spawn_blocking(move || append(&log, &sentence)).await;
    true
}

#[allow(clippy::disallowed_methods)] // one line, in spawn_blocking
fn append(log: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).create(true).open(log) {
        let _ = writeln!(file, "\n{line}");
    }
}

/// A meter of the watchdog's own: the tab's snapshots never stand in for its rows.
pub fn live_snapshot(targets: &[Target], with_containers: bool) -> Snapshot {
    static METER: LazyLock<Meter> = LazyLock::new(Meter::default);
    METER.snapshot(&super::stats::Live, targets, None, with_containers, Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::Budget;

    const NONE: Budget = Budget { memory_mb: 0, cpus: 0 };

    fn budgets(apps: Budget, containers: Budget) -> Budgets {
        Budgets { containers, clusters: NONE, apps }
    }

    fn app(name: &str, cap: Option<u64>, cpus: Option<f64>) -> Watched {
        Watched {
            target: Target { name: name.into(), sandbox: "s1".into(), measure: Measure::Tree(10), limit_mb: cap },
            kind: Kind::App,
            cpus,
            held_by_os: false,
        }
    }

    fn snap(rows: &[(&str, u64, f64)]) -> Snapshot {
        let rows = rows.iter().map(|(name, mb, cpu)| Row { name: (*name).into(), memory_mb: *mb, cpu_percent: *cpu, ..Row::default() }).collect();
        Snapshot { containers: true, rows, ..Snapshot::default() }
    }

    fn stop(name: &str, why: Ended) -> Action {
        Action::Stop { name: name.into(), why }
    }

    #[test]
    fn a_row_over_its_cap_twice_is_stopped_once() {
        let mut dog = Watchdog::default();
        let rows = [app("dev", Some(4096), None)];
        let (b, h) = (budgets(NONE, NONE), HeldByOs::default());
        // One tick over, then under: the count starts over.
        assert!(dog.decide(&snap(&[("dev", 5000, 0.0)]), &rows, &b, h).is_empty());
        assert!(dog.decide(&snap(&[("dev", 3000, 0.0)]), &rows, &b, h).is_empty());
        assert!(dog.decide(&snap(&[("dev", 5000, 0.0)]), &rows, &b, h).is_empty());
        assert_eq!(dog.decide(&snap(&[("dev", 5000, 0.0)]), &rows, &b, h), vec![stop("dev", Ended::Cap { mb: 4096 })]);
        // Still ending: never stopped twice.
        assert!(dog.decide(&snap(&[("dev", 5000, 0.0)]), &rows, &b, h).is_empty());
        assert!(dog.decide(&snap(&[("dev", 5000, 0.0)]), &rows, &b, h).is_empty());
        let said = sentence(&Ended::Cap { mb: 4096 });
        assert!(said.starts_with("It was stopped by its memory cap (4096 MB).") && said.ends_with("Held by Ducky."), "{said}");
        // A container between container ticks keeps its strike.
        let mut c = app("db", Some(512), None);
        c.kind = Kind::Container;
        c.target.measure = Measure::Containers(vec!["db".into()]);
        let mut dog = Watchdog::default();
        assert!(dog.decide(&snap(&[("db", 900, 0.0)]), std::slice::from_ref(&c), &b, h).is_empty());
        assert!(dog.decide(&Snapshot::default(), std::slice::from_ref(&c), &b, h).is_empty());
        assert_eq!(dog.decide(&snap(&[("db", 900, 0.0)]), &[c], &b, h), vec![stop("db", Ended::Cap { mb: 512 })]);
    }

    #[test]
    fn a_full_budget_stops_its_largest_row() {
        let mut dog = Watchdog::default();
        let rows = [app("a", None, None), app("b", None, None), app("c", None, None)];
        let b = budgets(Budget { memory_mb: 2048, cpus: 0 }, NONE);
        let now = snap(&[("a", 800, 0.0), ("b", 1200, 0.0), ("c", 300, 0.0)]);
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
        assert_eq!(dog.decide(&now, &rows, &b, HeldByOs::default()), vec![stop("b", Ended::Budget { mb: 2048 })]);
        // `b` is on its way out and no longer counts: 1100 MB fits.
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
    }

    #[test]
    fn what_the_os_holds_is_left_alone() {
        let mut dog = Watchdog::default();
        let mut held_row = app("dev", Some(1024), Some(0.5));
        held_row.held_by_os = true;
        let rows = [held_row, app("other", None, None)];
        let b = budgets(Budget { memory_mb: 1024, cpus: 1 }, NONE);
        let held = HeldByOs { apps: true, ..HeldByOs::default() };
        let now = snap(&[("dev", 9000, 400.0), ("other", 9000, 400.0)]);
        for _ in 0..4 {
            assert!(dog.decide(&now, &rows, &b, held).is_empty());
        }
    }

    #[test]
    fn cpu_over_its_cap_lowers_priority() {
        let mut dog = Watchdog::default();
        let rows = [app("busy", None, Some(1.0)), app("calm", None, Some(1.0))];
        let b = budgets(NONE, NONE);
        let now = snap(&[("busy", 100, 180.0), ("calm", 100, 40.0)]);
        assert_eq!(dog.decide(&now, &rows, &b, HeldByOs::default()), vec![Action::LowPriority("busy".into())]);
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty(), "lowered once");
        // The apps' CPU budget: the busiest not yet lowered.
        let mut dog = Watchdog::default();
        let rows = [app("x", None, None), app("y", None, None)];
        let b = budgets(Budget { memory_mb: 0, cpus: 2 }, NONE);
        let now = snap(&[("x", 100, 150.0), ("y", 100, 120.0)]);
        assert_eq!(dog.decide(&now, &rows, &b, HeldByOs::default()), vec![Action::LowPriority("x".into())]);
        assert_eq!(dog.decide(&now, &rows, &b, HeldByOs::default()), vec![Action::LowPriority("y".into())]);
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
    }

    /// Rows for `ticks` ticks, then nothing; counts snapshots and stops.
    struct Fake {
        ticks: Mutex<u32>,
        snaps: Mutex<u32>,
        stops: Mutex<Vec<String>>,
    }

    impl Host for Fake {
        fn rows(&self) -> Vec<Watched> {
            let mut left = self.ticks.lock().unwrap();
            if *left == 0 {
                return Vec::new();
            }
            *left -= 1;
            vec![app("dev", Some(100), None)]
        }
        fn budgets(&self) -> Budgets {
            budgets(NONE, NONE)
        }
        fn held(&self) -> HeldByOs {
            HeldByOs::default()
        }
        fn watch_containers(&self) -> bool {
            false
        }
        fn snapshot(&self, _: &[Target], with_containers: bool) -> Snapshot {
            assert!(!with_containers, "no container rows: no podman");
            *self.snaps.lock().unwrap() += 1;
            snap(&[("dev", 500, 0.0)])
        }
        fn stop(&self, row: &Watched, sentence: &str) {
            self.stops.lock().unwrap().push(format!("{}: {sentence}", row.target.name));
        }
        fn lower(&self, _: &Watched) {}
    }

    #[tokio::test]
    async fn it_ends_when_nothing_runs() {
        let tick = Duration::from_millis(1);
        let idle = Arc::new(Fake { ticks: Mutex::new(0), snaps: Mutex::new(0), stops: Mutex::default() });
        tokio::time::timeout(Duration::from_secs(5), run(idle.clone(), tick)).await.expect("ends at the first empty tick");
        assert_eq!(*idle.snaps.lock().unwrap(), 0);

        let busy = Arc::new(Fake { ticks: Mutex::new(3), snaps: Mutex::new(0), stops: Mutex::default() });
        tokio::time::timeout(Duration::from_secs(5), run(busy.clone(), tick)).await.expect("ends once the rows are gone");
        assert_eq!(*busy.snaps.lock().unwrap(), 3);
        let stops = busy.stops.lock().unwrap().clone();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert!(stops[0].starts_with("dev: It was stopped by its memory cap (100 MB).") && stops[0].ends_with("Held by Ducky."));
        assert!(reason("dev").is_some_and(|said| said.ends_with("Held by Ducky.")) && reason("dev").is_none());
    }
}
