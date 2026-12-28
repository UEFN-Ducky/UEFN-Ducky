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
//! Sockets (S8.53): every 3 s, one process table and one TCP table, no snapshot and no
//! `podman`. A row (app, background run, terminal command) whose pids hold more than
//! `programs::SOCKET_CAP` sockets, counting the pid-0 TIME_WAIT rows on its listening ports
//! (a connect-and-close loop leaves those, S1.14), is stopped on that look. Containers are
//! not counted (S9.29); off Windows the table is empty, as in main's guard.
//!
//! Projects: a project with a budget of its own is watched at every caps level (no OS holds
//! that sum). Over it on two container looks, its newest container is stopped
//! ([`Watchdog::decide_projects`]); the containers budget stays the total above them all.
//!
//! A floor, not a wall: memory may pass a cap for two ticks before it is stopped. What the
//! OS already holds is never stopped, nor are Ducky's own processes. A lowered priority
//! stays until the program restarts on macOS and Linux (an unprivileged Ducky can't raise it
//! back).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::time::MissedTickBehavior;

use crate::api::socket_watch::{self, TcpRow, LISTEN, TIME_WAIT};
use crate::proc;

use super::programs;
use super::stats::{self, Measure, Row, Snapshot, Target};
use super::vm::Budget;
use super::vm::exit::Ended;
use super::vm::limits::Budgets;

pub const TICK: Duration = Duration::from_secs(5);
/// The socket look (main's guard: 3 s).
pub const SOCKET_EVERY: Duration = Duration::from_secs(3);
/// Containers are measured every third tick (S6.14's `WATCH_EVERY`, 15 s).
const CONTAINER_EVERY: u32 = 3;
/// Ticks in a row over a memory cap or budget before something is stopped.
const STRIKES: u32 = 2;
/// Ticks after its last growth in which a row still counts as growing (30 s).
const LATELY: u64 = 6;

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

/// A project with a budget of its own, and its running containers.
#[derive(Clone, Debug, PartialEq)]
pub struct Project {
    pub name: String,
    /// 0 MB: no memory limit of its own.
    pub memory_mb: u64,
    pub members: Vec<Member>,
}

/// One running container of a [`Project`]: a row of its own, so it alone can be stopped.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub row: Watched,
    /// Seconds since it last started.
    pub up_secs: u64,
}

/// When a row came, and when it last grew.
struct Age {
    /// The tick it was first seen, then its place in that look's list (launch order).
    order: (u64, usize),
    grew: u64,
    /// Its memory then.
    mb: u64,
}

/// What the watchdog remembers between ticks: strikes, and what it already acted on.
#[derive(Default)]
pub struct Watchdog {
    tick: u64,
    ages: HashMap<String, Age>,
    strikes: HashMap<String, u32>,
    stopped: HashSet<String>,
    lowered: HashSet<String>,
    /// Looks in a row each project was over its budget.
    project_strikes: HashMap<String, u32>,
    /// Containers stopped for their project, with how long each had run: one that ran for
    /// less since is a new run and counts again.
    project_stopped: HashMap<String, u64>,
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

    /// Each measured row's [`Age`]: a tenth more (100 MB at least) is growth.
    fn note_ages(&mut self, rows: &[Watched], used: &HashMap<&str, &Row>) {
        self.tick += 1;
        let tick = self.tick;
        for (at, w) in rows.iter().enumerate() {
            let Some(mb) = used.get(w.target.name.as_str()).map(|r| r.memory_mb) else { continue };
            let age = self.ages.entry(w.target.name.clone()).or_insert(Age { order: (tick, at), grew: tick, mb });
            if mb > age.mb + (age.mb / 10).max(100) {
                (age.grew, age.mb) = (tick, mb);
            }
            age.mb = age.mb.min(mb);
        }
    }

    /// Which of `members` ends when they are `over` MB above their budget: the one that started
    /// or grew last among those whose end is enough, so the one furthest along goes on. The
    /// largest only when no single one is enough. Of several that grew lately, the newest.
    fn to_stop<'a>(&self, members: &[(&'a Watched, &'a Row)], over: u64) -> Option<&'a Watched> {
        let last = |w: &Watched| {
            self.ages.get(&w.target.name).map(|age| (if self.tick - age.grew <= LATELY { self.tick } else { age.grew }, age.order))
        };
        let enough = members.iter().filter(|(_, r)| r.memory_mb >= over).max_by_key(|(w, _)| last(w));
        enough.or_else(|| members.iter().max_by_key(|(_, r)| r.memory_mb)).map(|(w, _)| *w)
    }

    /// The socket look: rows over `cap`, each stopped once (a second look, or main's guard
    /// having stopped it already, does nothing).
    pub fn socket_stops(&mut self, rows: &[(String, Vec<i64>)], tcp: &[TcpRow], cap: usize) -> Vec<(String, usize)> {
        over_socket_cap(rows, tcp, cap).into_iter().filter(|(name, _)| self.stopped.insert(name.clone())).collect()
    }

    /// What to do this tick. A row the snapshot didn't measure (a container between
    /// container ticks) keeps its strikes.
    pub fn decide(&mut self, snap: &Snapshot, rows: &[Watched], budgets: &Budgets, held: HeldByOs) -> Vec<Action> {
        // A row that is gone is forgotten: its name may come back as a new run.
        let names: HashSet<&str> = rows.iter().map(|w| w.target.name.as_str()).collect();
        self.stopped.retain(|n| names.contains(n.as_str()));
        self.lowered.retain(|n| names.contains(n.as_str()));
        self.strikes.retain(|n, _| n.starts_with("budget:") || names.contains(n.as_str()));

        self.ages.retain(|n, _| names.contains(n.as_str()));

        let used: HashMap<&str, &Row> = snap.rows.iter().map(|r| (r.name.as_str(), r)).collect();
        self.note_ages(rows, &used);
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
                if let Some(w) = self.to_stop(&members, memory - budget.memory_mb) {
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

    /// The newest container of each project that is over its own memory budget for the second
    /// container look in a row, with the sentence its row says. Other projects are left alone.
    // ponytail: memory only. A container's CPU can't be lowered from here, so a project's cores
    // are held where its caps are set (`resource_control::project_refusal`).
    pub fn decide_projects(&mut self, snap: &Snapshot, projects: &[Project]) -> Vec<(Watched, String)> {
        let running: HashMap<&str, u64> = projects.iter().flat_map(|p| &p.members).map(|m| (m.row.target.name.as_str(), m.up_secs)).collect();
        self.project_stopped.retain(|name, ran| running.get(name.as_str()).is_some_and(|up| *up >= *ran));
        self.project_strikes.retain(|name, _| projects.iter().any(|p| p.name == *name));
        if !snap.containers {
            return Vec::new();
        }
        let mut out = Vec::new();
        for p in projects {
            let left: Vec<(&Member, u64)> = p
                .members
                .iter()
                .filter(|m| !self.project_stopped.contains_key(&m.row.target.name))
                .filter_map(|m| snap.parts.get(&m.row.target.name).map(|(_, mb)| (m, *mb)))
                .collect();
            let used: u64 = left.iter().map(|(_, mb)| mb).sum();
            if p.memory_mb == 0 || used <= p.memory_mb {
                self.project_strikes.remove(&p.name);
                continue;
            }
            let strikes = self.project_strikes.entry(p.name.clone()).or_default();
            *strikes += 1;
            if *strikes < STRIKES {
                continue;
            }
            self.project_strikes.remove(&p.name);
            if let Some((m, _)) = left.iter().min_by_key(|(m, _)| m.up_secs) {
                self.project_stopped.insert(m.row.target.name.clone(), m.up_secs);
                out.push((m.row.clone(), project_sentence(&p.name, &m.row.target.name, used, p.memory_mb)));
            }
        }
        out
    }
}

/// Why a project's newest container was stopped, for its row and its chat's tools.
fn project_sentence(project: &str, container: &str, used_mb: u64, budget_mb: u64) -> String {
    let gb = |mb: u64| (mb as f64 / 1024.0 * 10.0).round() / 10.0;
    format!(
        "{project} used {} GB, over its memory budget of {} GB, so its newest container ({container}) was stopped. \
         Stop something else in {project}, or ask the person to raise its budget in the Sandbox tab. Held by Ducky.",
        gb(used_mb),
        gb(budget_mb)
    )
}

/// The sockets `pids` hold: their own rows, plus the pid-0 TIME_WAIT rows whose local or
/// remote port is one they listen on.
pub fn sockets_held(pids: &[i64], tcp: &[TcpRow]) -> usize {
    let mine: HashSet<i64> = pids.iter().copied().filter(|pid| *pid > 0).collect();
    let listening: HashSet<u16> = tcp.iter().filter(|r| r.state == LISTEN && r.local != 0 && mine.contains(&r.pid)).map(|r| r.local).collect();
    tcp.iter()
        .filter(|r| mine.contains(&r.pid) || (r.pid == 0 && r.state == TIME_WAIT && (listening.contains(&r.local) || listening.contains(&r.remote))))
        .count()
}

/// The rows (name, pids: each row's joined tree) holding more than `cap` sockets, most first.
pub fn over_socket_cap(rows: &[(String, Vec<i64>)], tcp: &[TcpRow], cap: usize) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = rows.iter().map(|(name, pids)| (name.clone(), sockets_held(pids, tcp))).filter(|(_, held)| *held > cap).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

/// A row's name as its chat knows it (apps are kept as `<chat>/<name>`).
fn shown(row: &Watched) -> &str {
    let name = row.target.name.as_str();
    name.strip_prefix(row.target.sandbox.as_str()).and_then(|rest| rest.strip_prefix('/')).unwrap_or(name)
}

/// The notice main's guard sends today, for any kind of row.
pub fn socket_notice(name: &str, held: usize) -> String {
    format!(
        "[Sandbox] Stopped `{name}`: its processes held {held} network sockets (the cap is {}). \
         A program that opens connections in a loop runs Windows out of ports and can take the PC down. \
         Find the loop before launching it again.",
        programs::SOCKET_CAP
    )
}

/// What the rows of the same budget as `row` use, without it: (name, MB).
fn others_use(row: &Watched, rows: &[Watched], snap: &Snapshot) -> Vec<(String, u64)> {
    let budget = |kind: Kind| if kind == Kind::Terminal { Kind::App } else { kind };
    rows.iter()
        .filter(|w| budget(w.kind) == budget(row.kind) && w.target.name != row.target.name)
        .filter_map(|w| snap.rows.iter().find(|r| r.name == w.target.name).map(|r| (shown(w).to_string(), r.memory_mb)))
        .collect()
}

/// Each app's and terminal's memory at the last look, by row name.
static USE: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);

/// What the programs outside the VM use: the running rows with their last measured MB. One
/// started since the last look is not in it yet.
pub fn apps_use() -> Vec<(String, u64)> {
    let rows = rows_now();
    let used = USE.lock().unwrap_or_else(|p| p.into_inner());
    rows.iter().filter(|w| !w.kind.is_container()).filter_map(|w| used.get(&w.target.name).map(|mb| (shown(w).to_string(), *mb))).collect()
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
    /// The projects with a budget of their own and their running containers.
    fn projects(&self) -> Vec<Project> {
        Vec::new()
    }
    /// Caps level below `total` (S6.14): the OS doesn't hold every container's numbers.
    fn watch_containers(&self) -> bool;
    /// The numbers for `targets` (blocks; the loop calls it in `spawn_blocking`), with the
    /// VM's budget for the Stats page. Once per memory look: it also feeds the day of history
    /// (S8.33, [`live_snapshot`]).
    fn snapshot(&self, targets: &[Target], with_containers: bool, budget: Option<Budget>) -> Snapshot;
    /// Stop the row ([`stop_app`], [`stop_below`], or `podman` with [`podman_stop_args`]) and
    /// leave `sentence` where its tool reads it.
    fn stop(&self, row: &Watched, sentence: &str);
    /// Lower the row's priority ([`lower_tree`]).
    fn lower(&self, row: &Watched);
    /// One process table and one TCP table ([`live_sockets`]); blocks.
    fn sockets(&self) -> (proc::Table, Vec<TcpRow>);
    /// A row's pids: an app's joined tree (S3.4, the walled child too), else its tree.
    fn pids(&self, row: &Watched, procs: &proc::Table) -> Vec<i64> {
        row_pids(row, procs)
    }
    /// After a socket stop: the sandbox record, the chat's notice, the count ([`tell_socket_stop`]).
    fn stopped_for_sockets(&self, row: &Watched, held: usize);
}

/// The rows worth a tick: containers only while the OS doesn't hold them.
fn watched(host: &dyn Host) -> Vec<Watched> {
    let containers = host.watch_containers();
    host.rows().into_iter().filter(|w| containers || !w.kind.is_container()).collect()
}

/// Looks (memory and CPU every `memory_every`, sockets every `sockets_every`) until nothing
/// is left to watch.
pub async fn run(host: Arc<dyn Host>, memory_every: Duration, sockets_every: Duration) {
    let mut dog = Watchdog::default();
    let start = tokio::time::Instant::now();
    let mut memory = tokio::time::interval_at(start + memory_every, memory_every);
    let mut sockets = tokio::time::interval_at(start + sockets_every, sockets_every);
    memory.set_missed_tick_behavior(MissedTickBehavior::Delay);
    sockets.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut n = 0u32;
    loop {
        let memory_look = tokio::select! {
            _ = memory.tick() => true,
            _ = sockets.tick() => false,
        };
        let rows = watched(&*host);
        if rows.is_empty() {
            break;
        }
        TICKS.fetch_add(1, Ordering::Relaxed);
        if memory_look {
            memory_tick(&host, &mut dog, &rows, n).await;
            n = n.wrapping_add(1);
        } else {
            socket_look(&host, &mut dog, &rows).await;
        }
    }
}

async fn socket_look(host: &Arc<dyn Host>, dog: &mut Watchdog, rows: &[Watched]) {
    let trees: Vec<Watched> = rows.iter().filter(|w| !w.kind.is_container()).cloned().collect();
    if trees.is_empty() {
        return;
    }
    let h = Arc::clone(host);
    let Ok((pids, tcp)) = tokio::task::spawn_blocking(move || {
        let (procs, tcp) = h.sockets();
        (trees.iter().map(|w| (w.target.name.clone(), h.pids(w, &procs))).collect::<Vec<_>>(), tcp)
    })
    .await
    else {
        return;
    };
    for (name, held) in dog.socket_stops(&pids, &tcp, programs::SOCKET_CAP) {
        let Some(row) = rows.iter().find(|w| w.target.name == name) else { continue };
        let said = format!("{} Held by Ducky.", socket_notice(shown(row), held));
        tracing::error!(row = %name, held, cap = programs::SOCKET_CAP, "watchdog: a sandbox row holds too many sockets (a connection loop)");
        remember(&name, &said);
        host.stopped_for_sockets(row, held);
        STOPS.fetch_add(1, Ordering::Relaxed);
        host.stop(row, &said);
    }
}

async fn memory_tick(host: &Arc<dyn Host>, dog: &mut Watchdog, rows: &[Watched], n: u32) {
    let with_containers = n.is_multiple_of(CONTAINER_EVERY) && rows.iter().any(|w| w.kind.is_container());
    let targets: Vec<Target> = rows.iter().map(|w| w.target.clone()).collect();
    // The containers budget is the VM's (S6.13); 0: none to show.
    let budget = Some(host.budgets().containers).filter(|b| b.memory_mb > 0);
    let h = Arc::clone(host);
    let Ok(snap) = tokio::task::spawn_blocking(move || h.snapshot(&targets, with_containers, budget)).await else { return };
    *USE.lock().unwrap_or_else(|p| p.into_inner()) = snap.rows.iter().map(|r| (r.name.clone(), r.memory_mb)).collect();
    for action in dog.decide(&snap, rows, &host.budgets(), host.held()) {
        let (Action::Stop { name, .. } | Action::LowPriority(name)) = &action;
        let Some(row) = rows.iter().find(|w| &w.target.name == name) else { continue };
        match &action {
            Action::Stop { why, .. } => {
                let said = format!("{} Held by Ducky.", why.sentence_with(&others_use(row, rows, &snap)));
                if matches!(why, Ended::Budget { .. }) && !row.kind.is_container() {
                    super::waiting::stopped(name);
                }
                tracing::warn!(row = %name, "watchdog: {said}");
                remember_stop(row, &snap, &said);
                super::events::store().append(&row.target.sandbox, &row.target.sandbox, memory_stop(row, &said));
                STOPS.fetch_add(1, Ordering::Relaxed);
                host.stop(row, &said);
            }
            Action::LowPriority(_) => host.lower(row),
        }
    }
    if !snap.containers {
        return;
    }
    for (row, said) in dog.decide_projects(&snap, &host.projects()) {
        tracing::warn!(row = %row.target.name, "watchdog: {said}");
        remember_stop(&row, &snap, &said);
        super::events::store().append(&row.target.sandbox, &row.target.sandbox, memory_stop(&row, &said));
        STOPS.fetch_add(1, Ordering::Relaxed);
        host.stop(&row, &said);
    }
}

static HOST: OnceLock<Arc<dyn Host>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Looks taken and rows stopped since start: counters only, for `ducky_health`.
static TICKS: AtomicU64 = AtomicU64::new(0);
static STOPS: AtomicU64 = AtomicU64::new(0);

/// `ducky_health`'s `watchdog`: `"off"` only when a row needs watching and no loop runs
/// (the idle check's failure); else whether it runs, with its counters.
pub fn health() -> serde_json::Value {
    let on = RUNNING.load(Ordering::SeqCst);
    let needed = || HOST.get().is_some_and(|host| !watched(&**host).is_empty());
    health_of(on, !on && needed(), TICKS.load(Ordering::SeqCst), STOPS.load(Ordering::SeqCst))
}

fn health_of(on: bool, off_but_needed: bool, ticks: u64, stops: u64) -> serde_json::Value {
    if off_but_needed {
        return json!("off");
    }
    json!({"on": on, "ticks": ticks, "stops": stops})
}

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
            run(Arc::clone(&host), TICK, SOCKET_EVERY).await;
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

/// Why Ducky stopped a container, by its name, with when (Unix seconds). Its row is read again
/// and again, so this is kept, unlike [`REASONS`].
static CONTAINER_STOPS: LazyLock<Mutex<HashMap<String, (u64, String)>>> = LazyLock::new(Mutex::default);

/// Keeps `said` where the row's reader looks: a container's own row, else [`reason`]. Of a stack,
/// only the containers `snap` measured: one that had ended before was not stopped by this.
fn remember_stop(row: &Watched, snap: &Snapshot, said: &str) {
    let Measure::Containers(names) = &row.target.measure else { return remember(&row.target.name, said) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut stops = CONTAINER_STOPS.lock().unwrap_or_else(|p| p.into_inner());
    for name in names.iter().filter(|name| snap.parts.contains_key(*name)) {
        // ponytail: a removed container's sentence stays until 200 newer ones came.
        if stops.len() >= 200 {
            if let Some(oldest) = stops.iter().min_by_key(|(_, (at, _))| *at).map(|(name, _)| name.clone()) {
                stops.remove(&oldest);
            }
        }
        stops.insert(name.clone(), (now, said.to_string()));
    }
}

/// Why Ducky stopped the container `name`, as often as it is asked; None once it `started`
/// (Unix seconds) after that stop: whatever ended it then was something else.
pub fn container_reason(name: &str, started: u64) -> Option<String> {
    CONTAINER_STOPS.lock().unwrap_or_else(|p| p.into_inner()).get(name).filter(|(at, _)| *at >= started).map(|(_, said)| said.clone())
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

/// Rows outside `programs` (a sandbox MCP server), by guard id: (chat, name, pid).
static PIDS: LazyLock<Mutex<HashMap<u64, (String, String, i64)>>> = LazyLock::new(Mutex::default);

/// Keeps a [`watch_pid`] row while it lives.
pub struct Guard(u64);

impl Drop for Guard {
    fn drop(&mut self) {
        PIDS.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.0);
    }
}

/// One more watched row (a sandbox MCP server, `mcp-launch`'s hand-off) for the guard's
/// life: counted in the apps budget and the socket cap, and left out of Ducky's own watch.
pub fn watch_pid(conv_id: &str, name: &str, pid: i64) -> Guard {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    PIDS.lock().unwrap_or_else(|p| p.into_inner()).insert(id, (conv_id.to_string(), name.to_string(), pid));
    wake();
    Guard(id)
}

/// The [`watch_pid`] rows now (the wiring's `Host::rows` adds them).
pub fn pid_rows() -> Vec<Watched> {
    let pids = PIDS.lock().unwrap_or_else(|p| p.into_inner());
    pids.values()
        .map(|(conv, name, pid)| Watched {
            target: Target { name: format!("{conv}/{name}"), kind: "app".into(), sandbox: conv.clone(), measure: Measure::Tree(*pid), limit_mb: None },
            kind: Kind::App,
            cpus: None,
            held_by_os: false,
        })
        .collect()
}

/// Every row the watchdog watches now, as its host lists them: terminal commands, stacks
/// and clusters too. Before the wiring hands a host in: the apps and handed-off pids.
pub fn rows_now() -> Vec<Watched> {
    rows_of(HOST.get().map(|host| &**host as &dyn Host))
}

fn rows_of(host: Option<&dyn Host>) -> Vec<Watched> {
    match host {
        Some(host) => host.rows(),
        None => {
            let mut rows = app_rows();
            rows.extend(pid_rows());
            rows
        }
    }
}

/// Every pid of `rows` (apps' walled pids too).
pub fn rows_pids(rows: &[Watched], procs: &proc::Table) -> HashSet<i64> {
    rows.iter().flat_map(|w| row_pids(w, procs)).collect()
}

/// The pids of every watched row: the host's (terminal commands, background runs), the
/// apps' and the [`watch_pid`] rows. Ducky's own socket watch leaves these to S8.53. Blocks.
pub fn watched_pids(procs: &proc::Table) -> HashSet<i64> {
    let mut rows = HOST.get().map(|host| host.rows()).unwrap_or_default();
    rows.extend(app_rows());
    rows.extend(pid_rows());
    rows_pids(&rows, procs)
}

/// An app's joined tree (S3.4: the walled child's too), else the row's tree; none for containers.
pub fn row_pids(row: &Watched, procs: &proc::Table) -> Vec<i64> {
    let Measure::Tree(root) = &row.target.measure else { return Vec::new() };
    let root = *root;
    if row.kind == Kind::App {
        if let Some(prog) = programs::all().into_iter().find(|p| i64::from(p.pid) == root) {
            return prog.tree(procs);
        }
    }
    proc::tree(procs, root)
}

/// The live [`Host::sockets`]: one process table, one TCP table.
pub fn live_sockets() -> (proc::Table, Vec<TcpRow>) {
    (proc::table(), socket_watch::tcp_rows())
}

/// Synchronously record a priority-lowered action in `manifest.json` and the sandbox event
/// timeline (`sandbox_events`).
pub fn record_priority_lowered(row: &Watched) {
    let (conv, name) = (row.target.sandbox.clone(), shown(row).to_string());
    let pid = match &row.target.measure {
        Measure::Tree(pid) => *pid,
        Measure::Containers(_) => 0,
    };
    if let Ok(dir) = super::paths::sandbox_dir(&conv, false) {
        super::paths::record(&dir, "priority_lowered", json!({"pid": pid, "name": name, "by": "watchdog"}));
    }
    super::events::store().append(
        &conv,
        &conv,
        super::events::Draft {
            kind: super::events::Kind::Limit,
            service: name.clone(),
            action: "priority_lowered".into(),
            detail: json!({"pid": pid, "message": format!("{name} used more CPU than the apps budget; lowered its priority.")}),
            ..Default::default()
        },
    );
}

/// The timeline's one row for a row Ducky stopped on memory. Out of memory is confirmed here,
/// not guessed from an exit code: Ducky measured it over its cap or budget twice and ended it.
fn memory_stop(row: &Watched, said: &str) -> super::events::Draft {
    super::events::Draft {
        kind: super::events::Kind::Exit,
        service: shown(row).to_string(),
        action: "stopped_memory".into(),
        oom_confirmed: true,
        detail: json!({"message": said}),
        ..Default::default()
    }
}

/// Synchronously record a socket stop in `manifest.json` and the sandbox event timeline
/// (`sandbox_events`), so callers reading immediately after a stop see it without racing.
/// On the timeline it is the row's end, so Diagnose finds it.
pub fn record_socket_stop(row: &Watched, held: usize) {
    let (conv, name) = (row.target.sandbox.clone(), shown(row).to_string());
    let pid = match &row.target.measure {
        Measure::Tree(pid) => *pid,
        Measure::Containers(_) => 0,
    };
    if let Ok(dir) = super::paths::sandbox_dir(&conv, false) {
        super::paths::record(&dir, "stopped_sockets", json!({"pid": pid, "name": name, "sockets": held, "by": "watchdog"}));
    }
    super::events::store().append(&conv, &conv, socket_stop(&name, pid, held));
}

fn socket_stop(name: &str, pid: i64, held: usize) -> super::events::Draft {
    super::events::Draft {
        kind: super::events::Kind::Exit,
        service: name.to_string(),
        action: "stopped_sockets".into(),
        detail: json!({"pid": pid, "sockets": held, "message": socket_notice(name, held)}),
        ..Default::default()
    }
}

/// What main's guard does after a socket stop, for any row: the notice in its chat and
/// `sandbox.cap_hit` (sockets, watchdog). (`record_socket_stop` already wrote `manifest.json`
/// and `sandbox_events` synchronously.)
pub async fn tell_socket_stop(api: &crate::api::Api, row: &Watched, held: usize) {
    let (conv, name) = (row.target.sandbox.clone(), shown(row).to_string());
    let pid = match &row.target.measure {
        Measure::Tree(pid) => *pid,
        Measure::Containers(_) => 0,
    };
    if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
        let _ = mail.notice(&format!("sandbox:{pid}"), &conv, &socket_notice(&name, held), crate::terminals::session::now()).await;
    }
    crate::api::usage_events::sandbox_cap_hit(api, "sockets", "watchdog").await;
}

/// `podman stop` for one of a row's containers.
pub fn podman_stop_args(container: &str) -> Vec<String> {
    ["stop", "--time", "10", container].map(String::from).into()
}

/// The running sandbox apps as rows, with their caps now (S8.32): held by the OS where
/// their Job Object holds them, else by Ducky.
pub fn app_rows() -> Vec<Watched> {
    programs::all()
        .into_iter()
        .filter(|p| p.alive())
        .map(|p| Watched {
            target: Target {
                name: format!("{}/{}", p.conv_id, p.name),
                kind: "app".into(),
                sandbox: p.conv_id.clone(),
                measure: Measure::Tree(i64::from(p.pid)),
                limit_mb: u64::try_from(p.memory_cap_mb()).ok().filter(|mb| *mb > 0),
            },
            kind: Kind::App,
            cpus: p.cpus(),
            held_by_os: p.held_by_os(),
        })
        .collect()
}

/// Stop the sandbox app whose helper is `pid`, leave `sentence` at the end of its log, where
/// `sandbox_output` reads it, and record the stop with it in the sandbox's record (as the
/// launch records a memory-cap exit), where its history and `sandbox_open` read it.
pub async fn stop_app(pid: i64, sentence: String) -> bool {
    let Some(prog) = programs::all().into_iter().find(|p| i64::from(p.pid) == pid) else { return false };
    prog.stop(Duration::from_secs(5)).await;
    let (log, conv, name) = (prog.log.clone(), prog.conv_id.clone(), prog.name.clone());
    let _ = tokio::task::spawn_blocking(move || {
        append(&log, &sentence);
        record_app_stop(&conv, pid, &name, &sentence);
    })
    .await;
    true
}

/// The `stopped` line for an app the watchdog stopped, its reason the tools' sentence.
fn record_app_stop(conv: &str, pid: i64, name: &str, sentence: &str) {
    if let Ok(dir) = super::paths::sandbox_dir(conv, false) {
        super::paths::record(&dir, "stopped", json!({"pid": pid, "name": name, "reason": sentence, "by": "watchdog"}));
    }
}

#[allow(clippy::disallowed_methods)] // one line, in spawn_blocking
fn append(log: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).create(true).open(log) {
        let _ = writeln!(file, "\n{line}");
    }
}

/// The live [`Host::snapshot`]: one look through Ducky's one meter, which also keeps the
/// day of minute points (S8.33). Its `tick` adds containers once a minute on its own; the
/// watchdog's container looks (15 s, below `total`) ask for them outright.
pub fn live_snapshot(targets: &[Target], with_containers: bool, budget: Option<Budget>) -> Snapshot {
    let (meter, now) = (stats::meter(), Instant::now());
    if with_containers {
        meter.snapshot(&stats::Live, targets, budget, true, now)
    } else {
        meter.tick(&stats::Live, targets, budget, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::stats::tests::{p as stats_p, set as stats_set, Fake as StatsPc};

    #[test]
    fn health_says_off_only_when_a_row_needs_the_loop() {
        assert_eq!(health_of(false, true, 7, 1), json!("off"));
        assert_eq!(health_of(true, false, 7, 1), json!({"on": true, "ticks": 7, "stops": 1}));
        assert_eq!(health_of(false, false, 0, 0), json!({"on": false, "ticks": 0, "stops": 0}), "nothing to watch: not off");
        // A look moves `ticks` (the counter is the process's; other tests may move it too).
        let before = TICKS.load(Ordering::SeqCst);
        TICKS.fetch_add(1, Ordering::SeqCst);
        assert!(health_of(true, false, TICKS.load(Ordering::SeqCst), 0)["ticks"].as_u64().unwrap() > before);
    }
    use crate::sandbox::stats::{Meter, Range};

    const NONE: Budget = Budget { memory_mb: 0, cpus: 0 };

    #[test]
    fn an_app_the_watchdog_stopped_is_recorded_with_its_reason() {
        let conv = format!("wd-stop-{}", crate::api::uuid4());
        let dir = crate::sandbox::paths::sandbox_dir(&conv, true).unwrap();
        let said = sentence(&Ended::Cap { mb: 128 });
        record_app_stop(&conv, 42, "kept-0", &said);
        let stopped: Vec<serde_json::Value> = crate::sandbox::paths::events(&dir).into_iter().filter(|e| e["kind"] == "stopped").collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(stopped.len(), 1, "{stopped:?}");
        assert_eq!((&stopped[0]["pid"], &stopped[0]["name"], &stopped[0]["by"]), (&json!(42), &json!("kept-0"), &json!("watchdog")));
        assert!(stopped[0]["reason"].as_str().unwrap().contains("memory cap (128 MB)"), "{stopped:?}");
    }

    fn budgets(apps: Budget, containers: Budget) -> Budgets {
        Budgets { containers, clusters: NONE, apps }
    }

    fn app(name: &str, cap: Option<u64>, cpus: Option<f64>) -> Watched {
        Watched {
            target: Target { name: name.into(), kind: "app".into(), sandbox: "s1".into(), measure: Measure::Tree(10), limit_mb: cap },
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
    fn a_full_budget_stops_its_newest_row_that_is_enough() {
        let mut dog = Watchdog::default();
        let rows = [app("a", None, None), app("b", None, None), app("c", None, None)];
        let b = budgets(Budget { memory_mb: 2048, cpus: 0 }, NONE);
        let now = snap(&[("a", 800, 0.0), ("b", 1200, 0.0), ("c", 300, 0.0)]);
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
        assert_eq!(dog.decide(&now, &rows, &b, HeldByOs::default()), vec![stop("c", Ended::Budget { mb: 2048 })], "300 MB are enough: the big one goes on");
        // `c` is on its way out and no longer counts: 2000 MB fits.
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
        assert!(dog.decide(&now, &rows, &b, HeldByOs::default()).is_empty());
    }

    #[test]
    fn the_old_big_row_is_stopped_only_when_no_newer_one_is_enough() {
        let (rows, b, h) = ([app("old", None, None), app("new", None, None)], budgets(Budget { memory_mb: 8192, cpus: 0 }, NONE), HeldByOs::default());
        let run = |old: u64, new: u64| {
            let mut dog = Watchdog::default();
            for _ in 0..10 {
                assert!(dog.decide(&snap(&[("old", 6000, 0.0)]), &rows[..1], &b, h).is_empty());
            }
            let over = snap(&[("old", old, 0.0), ("new", new, 0.0)]);
            assert!(dog.decide(&over, &rows, &b, h).is_empty(), "one look is not enough");
            let out = dog.decide(&over, &rows, &b, h);
            assert!((0..4).all(|_| dog.decide(&over, &rows, &b, h).is_empty()), "never two for one overrun");
            out
        };
        assert_eq!(run(6000, 2500), vec![stop("new", Ended::Budget { mb: 8192 })]);
        // 400 MB less would not help: only the old one is big enough.
        assert_eq!(run(8900, 400), vec![stop("old", Ended::Budget { mb: 8192 })]);
    }

    #[test]
    fn the_row_that_grew_last_is_stopped_before_a_newer_steady_one() {
        let mut dog = Watchdog::default();
        let rows = [app("grows", None, None), app("steady", None, None)];
        let (b, h) = (budgets(Budget { memory_mb: 8192, cpus: 0 }, NONE), HeldByOs::default());
        for _ in 0..10 {
            assert!(dog.decide(&snap(&[("grows", 2000, 0.0), ("steady", 3500, 0.0)]), &rows, &b, h).is_empty());
        }
        let over = snap(&[("grows", 5500, 0.0), ("steady", 3520, 0.0)]);
        assert!(dog.decide(&over, &rows, &b, h).is_empty());
        assert_eq!(dog.decide(&over, &rows, &b, h), vec![stop("grows", Ended::Budget { mb: 8192 })]);
    }

    #[test]
    fn a_budget_stop_names_the_others_of_its_budget() {
        let mut db = app("db", None, None);
        db.kind = Kind::Container;
        let mut run = app("s1/run", None, None);
        run.kind = Kind::Terminal;
        let rows = [app("s1/Garage", None, None), run, app("s1/Doors", None, None), db];
        let look = snap(&[("s1/Garage", 2048, 0.0), ("s1/run", 1024, 0.0), ("s1/Doors", 3000, 0.0), ("db", 900, 0.0)]);
        assert_eq!(others_use(&rows[2], &rows, &look), [("Garage".to_string(), 2048), ("run".to_string(), 1024)]);
    }

    /// `(name, up_secs)` containers of `name`, with `memory_mb` for all of them.
    fn project(name: &str, memory_mb: u64, members: &[(&str, u64)]) -> Project {
        let members = members
            .iter()
            .map(|(c, up_secs)| {
                let mut row = app(c, None, None);
                row.kind = Kind::Container;
                row.target.measure = Measure::Containers(vec![(*c).into()]);
                Member { row, up_secs: *up_secs }
            })
            .collect();
        Project { name: name.into(), memory_mb, members }
    }

    fn parts(used: &[(&str, u64)]) -> Snapshot {
        Snapshot { containers: true, parts: used.iter().map(|(n, mb)| ((*n).to_string(), (0.0, *mb))).collect(), ..Snapshot::default() }
    }

    #[test]
    fn a_project_over_its_budget_loses_its_newest_container() {
        let mut dog = Watchdog::default();
        let shop = |up: u64| [project("shop", 2048, &[("shop-db", 900 + up), ("shop-web", 800 + up), ("shop-jobs", 20 + up)])];
        let over = parts(&[("shop-db", 1200), ("shop-web", 800), ("shop-jobs", 458)]);
        assert!(dog.decide_projects(&over, &shop(0)).is_empty(), "one look over is not enough");
        // A look without containers says nothing: the strike stays.
        assert!(dog.decide_projects(&Snapshot::default(), &shop(5)).is_empty());
        let out = dog.decide_projects(&over, &shop(15));
        assert_eq!(out.iter().map(|(row, _)| row.target.name.as_str()).collect::<Vec<_>>(), ["shop-jobs"], "the newest, not the largest");
        assert!(out[0].1.starts_with("shop used 2.4 GB, over its memory budget of 2 GB, so its newest container (shop-jobs) was stopped."), "{}", out[0].1);
        assert!(out[0].1.ends_with("Held by Ducky."));
        // Still ending: it no longer counts, and what is left fits.
        for up in [30, 45, 60] {
            assert!(dog.decide_projects(&over, &shop(up)).is_empty());
        }
        // Started again (it ran for less than when it was stopped): it counts again.
        let again = [project("shop", 2048, &[("shop-db", 990), ("shop-web", 890), ("shop-jobs", 3)])];
        assert!(dog.decide_projects(&over, &again).is_empty());
        assert_eq!(dog.decide_projects(&over, &again).len(), 1);
    }

    #[test]
    fn a_stopped_containers_row_keeps_the_reason_until_it_starts_again() {
        let mut row = app("wd-why-shop", None, None);
        row.kind = Kind::Container;
        row.target.measure = Measure::Containers(vec!["wd-why-web".into(), "wd-why-done".into()]);
        remember_stop(&row, &parts(&[("wd-why-web", 900)]), "It was over. Held by Ducky.");
        for _ in 0..3 {
            assert_eq!(container_reason("wd-why-web", 1000).as_deref(), Some("It was over. Held by Ducky."), "a row is read again and again");
        }
        assert_eq!(container_reason("wd-why-web", u64::MAX), None, "started again since: its next end is its own");
        assert_eq!(container_reason("wd-why-done", 1000), None, "it had ended before the stop");
    }

    #[test]
    fn another_project_is_left_alone() {
        let mut dog = Watchdog::default();
        let projects = [project("shop", 1024, &[("shop-web", 50)]), project("api", 4096, &[("api-web", 5)]), project("free", 0, &[("free-web", 1)])];
        let look = parts(&[("shop-web", 1500), ("api-web", 3000), ("free-web", 9000)]);
        let stopped: Vec<String> = (0..4).flat_map(|_| dog.decide_projects(&look, &projects)).map(|(row, _)| row.target.name).collect();
        assert_eq!(stopped, ["shop-web"], "only the project over its own budget");
        // Over once, then under: the count starts over.
        let mut dog = Watchdog::default();
        let (over, under) = (parts(&[("shop-web", 1500)]), parts(&[("shop-web", 500)]));
        for look in [&over, &under, &over, &under] {
            assert!(dog.decide_projects(look, &projects).is_empty());
        }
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

    /// One row (`name`, pid 10) for `ticks` looks, then nothing; counts snapshots, socket
    /// looks, stops and socket notices.
    struct Fake {
        name: &'static str,
        kind: Kind,
        ticks: Mutex<u32>,
        tcp: Vec<TcpRow>,
        snaps: Mutex<u32>,
        looks: Mutex<u32>,
        stops: Mutex<Vec<String>>,
        told: Mutex<Vec<(String, usize)>>,
        /// Set: the look goes through a meter's `tick` on a fixture PC, as the live host does.
        feed: Option<(Meter, Mutex<StatsPc>)>,
    }

    fn fake(name: &'static str, kind: Kind, ticks: u32, tcp: Vec<TcpRow>) -> Arc<Fake> {
        Arc::new(Fake { name, kind, ticks: Mutex::new(ticks), tcp, snaps: Mutex::default(), looks: Mutex::default(), stops: Mutex::default(), told: Mutex::default(), feed: None })
    }

    /// A fake whose look feeds a meter: `dev` (pid 10) at 50 MB, under its 100 MB cap.
    fn feeding(ticks: u32) -> Arc<Fake> {
        let pc = StatsPc::default();
        stats_set(&pc, &[stats_p(10, 1, "node", 50, 1.0)]);
        Arc::new(Fake { feed: Some((Meter::default(), Mutex::new(pc))), ..Arc::into_inner(fake("dev", Kind::App, ticks, Vec::new())).unwrap() })
    }

    impl Host for Fake {
        fn rows(&self) -> Vec<Watched> {
            let mut left = self.ticks.lock().unwrap();
            if *left == 0 {
                return Vec::new();
            }
            *left -= 1;
            let mut row = app(self.name, Some(100), None);
            row.kind = self.kind;
            vec![row]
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
        fn snapshot(&self, targets: &[Target], with_containers: bool, budget: Option<Budget>) -> Snapshot {
            assert!(!with_containers, "no container rows: no podman");
            *self.snaps.lock().unwrap() += 1;
            match &self.feed {
                Some((meter, pc)) => meter.tick(&*pc.lock().unwrap(), targets, budget, Instant::now()),
                None => snap(&[(self.name, 500, 0.0)]),
            }
        }
        fn stop(&self, row: &Watched, sentence: &str) {
            self.stops.lock().unwrap().push(format!("{}: {sentence}", row.target.name));
        }
        fn lower(&self, _: &Watched) {}
        fn sockets(&self) -> (proc::Table, Vec<TcpRow>) {
            *self.looks.lock().unwrap() += 1;
            (proc::Table::new(), self.tcp.clone())
        }
        fn pids(&self, _: &Watched, _: &proc::Table) -> Vec<i64> {
            vec![10]
        }
        fn stopped_for_sockets(&self, row: &Watched, held: usize) {
            self.told.lock().unwrap().push((row.target.name.clone(), held));
        }
    }

    const SLOW: Duration = Duration::from_secs(3600);
    const FAST: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn it_ends_when_nothing_runs() {
        let idle = fake("dev", Kind::App, 0, Vec::new());
        tokio::time::timeout(Duration::from_secs(5), run(idle.clone(), FAST, SLOW)).await.expect("ends at the first empty tick");
        assert_eq!(*idle.snaps.lock().unwrap(), 0);

        let busy = fake("dev", Kind::App, 3, Vec::new());
        tokio::time::timeout(Duration::from_secs(5), run(busy.clone(), FAST, SLOW)).await.expect("ends once the rows are gone");
        assert_eq!(*busy.snaps.lock().unwrap(), 3);
        let stops = busy.stops.lock().unwrap().clone();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert!(stops[0].starts_with("dev: It was stopped by its memory cap (100 MB).") && stops[0].ends_with("Held by Ducky."));
        assert!(reason("dev").is_some_and(|said| said.ends_with("Held by Ducky.")) && reason("dev").is_none());
    }

    #[tokio::test]
    async fn a_row_stopped_on_memory_leaves_one_out_of_memory_end_and_its_fix() {
        use crate::sandbox::events::{store, Reader};
        // Over its cap on every look: stopped on the second, still over on the next two.
        let host = fake("wd-oom-dev", Kind::App, 4, Vec::new());
        tokio::time::timeout(Duration::from_secs(5), run(host.clone(), FAST, SLOW)).await.expect("ends once the rows are gone");
        assert_eq!(host.stops.lock().unwrap().len(), 1);
        let ends: Vec<_> = store().agent_events().into_iter().filter(|e| e.owner_chat == "s1" && e.name == "wd-oom-dev").collect();
        assert_eq!(ends.len(), 1, "one row per end");
        assert_eq!(ends[0].kind, "stopped_memory");
        assert!(ends[0].message.starts_with("It was stopped by its memory cap (100 MB)."), "{}", ends[0].message);
        let d = store().diagnose(Reader::Ui, "s1", "s1", "wd-oom-dev").unwrap();
        assert_eq!(d["reason"], "out_of_memory");
        assert_eq!(d["next_actions"][0], "Do not retry it as is.");
    }

    #[test]
    fn a_socket_stop_is_the_rows_end_on_the_timeline() {
        use crate::sandbox::events::{Kind as Event, Reader, Store};
        let store = Store::default();
        let row = socket_stop("loop", 10, 2000);
        assert_eq!(row.kind, Event::Exit);
        assert!(row.said().contains("held 2000 network sockets"), "{}", row.said());
        store.append("s1", "s1", row);
        assert_eq!(store.diagnose(Reader::Ui, "s1", "s1", "loop").unwrap()["state"], "failed");
    }

    fn owned(pid: i64, n: usize) -> Vec<TcpRow> {
        (0..n).map(|i| TcpRow { pid, state: 5, local: 40000 + i as u16, remote: 443 }).collect()
    }

    #[test]
    fn a_row_over_the_socket_cap_is_stopped_at_once() {
        let mut dog = Watchdog::default();
        let rows = vec![("loop".to_string(), vec![10]), ("calm".to_string(), vec![20])];
        let tcp = [owned(10, programs::SOCKET_CAP + 1), owned(20, 50)].concat();
        assert_eq!(dog.socket_stops(&rows, &tcp, programs::SOCKET_CAP), vec![("loop".to_string(), programs::SOCKET_CAP + 1)]);
        // Still ending (or main's guard got it first): never stopped twice.
        assert!(dog.socket_stops(&rows, &tcp, programs::SOCKET_CAP).is_empty());
        // Exactly the cap is allowed, as in main.
        assert!(over_socket_cap(&rows, &owned(10, programs::SOCKET_CAP), programs::SOCKET_CAP).is_empty());
    }

    #[tokio::test]
    async fn a_terminal_command_in_a_loop_is_stopped() {
        let host = fake("s1/loop", Kind::Terminal, 2, owned(10, 2000));
        tokio::time::timeout(Duration::from_secs(5), run(host.clone(), SLOW, FAST)).await.expect("ends once the rows are gone");
        let stops = host.stops.lock().unwrap().clone();
        assert_eq!(stops.len(), 1, "stopped once, on the first look: {stops:?}");
        assert!(stops[0].starts_with("s1/loop: [Sandbox] Stopped `loop`: its processes held 2000 network sockets (the cap is 1500).") && stops[0].ends_with("Held by Ducky."), "{}", stops[0]);
        assert_eq!(*host.told.lock().unwrap(), vec![("s1/loop".to_string(), 2000)]);
        assert!(reason("s1/loop").is_some());
    }

    #[test]
    fn a_walled_pids_sockets_count() {
        // S1.14: the walled child's rows sit under its own pid; the joined tree holds both.
        let tcp = [owned(10, 800), owned(20, 800)].concat();
        let rows = vec![("app".to_string(), vec![10, 20])];
        assert_eq!(over_socket_cap(&rows, &tcp, programs::SOCKET_CAP), vec![("app".to_string(), 1600)]);
        assert!(over_socket_cap(&[("app".to_string(), vec![10])], &tcp, programs::SOCKET_CAP).is_empty());
        // Never pid 0 as one of a row's own: TIME_WAIT rows are counted only by port.
        assert_eq!(sockets_held(&[0], &owned(0, 10)), 0);
    }

    #[test]
    fn time_wait_rows_on_a_rows_ports_count() {
        let listen = TcpRow { pid: 10, state: LISTEN, local: 8080, remote: 0 };
        let wait = |local, remote| TcpRow { pid: 0, state: TIME_WAIT, local, remote };
        let mut tcp = vec![listen];
        // A connect-and-close loop to its own port: the client side's rows...
        tcp.extend((0..900).map(|i| wait(50000 + i, 8080)));
        // ...and the server side's.
        tcp.extend((0..700).map(|i| wait(8080, 50000 + i)));
        // Someone else's TIME_WAIT rows are not this row's.
        tcp.extend((0..5000).map(|i| wait(30000 + (i % 1000), 9999)));
        assert_eq!(sockets_held(&[10], &tcp), 1601);
        assert_eq!(over_socket_cap(&[("app".to_string(), vec![10])], &tcp, programs::SOCKET_CAP), vec![("app".to_string(), 1601)]);
        // No listening port: nothing on the PC's TIME_WAIT pile counts.
        assert_eq!(sockets_held(&[11], &tcp), 0);
    }

    fn table(rows: &[(i64, i64, f64)]) -> proc::Table {
        rows.iter().map(|(pid, ppid, started)| (*pid, proc::Proc { pid: *pid, ppid: *ppid, started: *started, ..proc::Proc::default() })).collect()
    }

    #[test]
    fn a_watched_pid_is_a_row_until_its_guard_drops() {
        let guard = watch_pid("s9", "mcp", 4242);
        let row = pid_rows().into_iter().find(|w| w.target.name == "s9/mcp").expect("a row while the guard lives");
        assert_eq!((row.kind, &row.target.measure, row.target.sandbox.as_str()), (Kind::App, &Measure::Tree(4242), "s9"));
        let procs = table(&[(4242, 1, 10.0), (4243, 4242, 11.0), (4244, 1, 12.0)]);
        assert_eq!(rows_pids(&[row], &procs), HashSet::from([4242, 4243]));
        drop(guard);
        assert!(pid_rows().iter().all(|w| w.target.name != "s9/mcp"));
    }

    #[test]
    fn the_rows_read_now_are_the_hosts_own_terminal_rows_included() {
        let host = fake("s1/term", Kind::Terminal, 1, Vec::new());
        let rows = rows_of(Some(&*host as &dyn Host));
        assert_eq!(rows.iter().map(|w| (w.target.name.as_str(), w.kind)).collect::<Vec<_>>(), [("s1/term", Kind::Terminal)]);
    }

    #[test]
    fn a_terminal_commands_pids_are_left_to_the_watchdog() {
        // A sandbox terminal's shell (50) runs a command (51) holding 3,400 sockets.
        let mut row = app("s1/term", None, None);
        row.kind = Kind::Terminal;
        row.target.measure = Measure::Tree(50);
        let procs = table(&[(1, 0, 1.0), (50, 1, 10.0), (51, 50, 11.0), (60, 1, 12.0)]);
        let skip = rows_pids(&[row], &procs);
        let counts = HashMap::from([(51, 3400), (60, 3400)]);
        let names = HashMap::from([(51, "node.exe".to_string()), (60, "UEFN-Ducky.exe".to_string())]);
        // Ducky's own watch alerts only its own process (60); the command is S8.53's.
        let hits = socket_watch::over_cap(&[50, 51, 60], &skip, &names, &counts, socket_watch::CAP);
        assert_eq!(hits, vec![(60, "UEFN-Ducky.exe".to_string(), 3400)]);
        // ...and the watchdog stops it.
        let tcp = owned(51, 3400);
        assert_eq!(over_socket_cap(&[("s1/term".to_string(), skip.into_iter().collect())], &tcp, programs::SOCKET_CAP), vec![("s1/term".to_string(), 3400)]);
    }

    /// (minute points kept for `dev`, process tables read) after the run.
    fn fed(host: &Fake) -> (usize, u32) {
        let (meter, pc) = host.feed.as_ref().unwrap();
        (meter.history_range("dev", Range::Day, Instant::now()).len(), pc.lock().unwrap().tables.get())
    }

    #[tokio::test]
    async fn the_memory_look_feeds_the_history_once() {
        let host = feeding(1);
        tokio::time::timeout(Duration::from_secs(5), run(host.clone(), FAST, SLOW)).await.expect("ends once the row is gone");
        // One look: one process table, one minute point, nothing stopped.
        assert_eq!(fed(&host), (1, 1));
        assert!(host.stops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_socket_look_does_not() {
        let host = feeding(2);
        tokio::time::timeout(Duration::from_secs(5), run(host.clone(), SLOW, FAST)).await.expect("ends once the row is gone");
        assert_eq!(*host.looks.lock().unwrap(), 2);
        assert_eq!(fed(&host), (0, 0));
    }

    #[tokio::test]
    async fn an_idle_watchdog_feeds_nothing() {
        let host = feeding(0);
        tokio::time::timeout(Duration::from_secs(5), run(host.clone(), FAST, FAST)).await.expect("ends at the first look");
        assert_eq!(fed(&host), (0, 0));
        assert_eq!((*host.snaps.lock().unwrap(), *host.looks.lock().unwrap()), (0, 0));
    }

    #[tokio::test]
    async fn no_snapshot_for_the_socket_look() {
        let host = fake("s1/quiet", Kind::App, 3, owned(10, 20));
        tokio::time::timeout(Duration::from_secs(5), run(host.clone(), SLOW, FAST)).await.expect("ends once the rows are gone");
        assert_eq!((*host.snaps.lock().unwrap(), *host.looks.lock().unwrap()), (0, 3));
        assert!(host.stops.lock().unwrap().is_empty() && host.told.lock().unwrap().is_empty());
    }
}
