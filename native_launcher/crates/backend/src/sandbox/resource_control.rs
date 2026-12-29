//! Budgets and caps reach what runs (S8.23, S8.31, S8.32): the watchdog's production host
//! ([`Monitor`]), `sandbox_limits`' production host ([`ChatLimits`]) and the VM capacity
//! report ([`capacity`]).
//!
//! The settings are read at [`connect_monitor`] and again at [`budget_changed`]; every look
//! reads the numbers now, so a new budget or cap holds for what runs and for what starts next.
//! Containers, stacks, clusters and sandbox terminals come from their owners through
//! [`connect_sources`]; until then ([`DEFAULT_SOURCES`]) the apps and the sandbox MCP
//! servers are watched and the service rows come from the shared inventory's cache.
//!
//! The VM's size is reported apart from the budget: workloads get the lower of the two, less
//! the guest's own share. Nothing here writes `.wslconfig`: a VM smaller than the budget is
//! shown as a restriction, never grown.
//!
//! Baselines (S8.52): each memory look also keeps every healthy owned service's last healthy
//! run for the recovery comparison, at most once a minute each, from the look's own numbers
//! and what its owner already knows ([`Service`]): no engine call of its own. The same rows
//! and builder answer the comparison's hooks ([`change_hooks`]).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::socket_watch::TcpRow;
use crate::api::Api;
use crate::proc;

use super::changes;
use super::containers;
use super::panel::ChangeHooks;
use super::programs;
use super::settings::{self, SandboxSettings};
use super::stats::{Measure, Snapshot, Target};
use super::vm::budget;
use super::vm::caps::{self, CapsLevel};
use super::vm::limits::{self, Budgets, HeldBy, LimitsHost, Row, RowKind};
use super::vm::{Budget, EngineState};
use super::watchdog::{self, HeldByOs, Kind, Watched};

/// The guest's own share, kept out of what workloads may hold (as in `vm/budget.rs`).
pub const GUEST_RESERVE_MB: u64 = 512;
const MB: u64 = 1024 * 1024;

/// What the budgets are resolved from.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub settings: SandboxSettings,
    /// Who holds the caps (S6.14); `Watched` until a probe said more.
    pub level: CapsLevel,
    pub pc_mb: u64,
    pub threads: u32,
    /// The Linux VM's memory as its guest reports it; `None` until a guest look said so.
    pub vm_mb: Option<u64>,
}

impl State {
    fn for_pc() -> Self {
        State {
            settings: SandboxSettings::from_fields(|_| Value::Null),
            level: CapsLevel::Watched,
            pc_mb: proc::memory().0 / MB,
            threads: budget::pc_threads(),
            vm_mb: None,
        }
    }
}

/// `b` as the VM can hold it: never above its memory less the guest's share.
// ponytail: the VM's cores aren't known here; its CPU share is the budget as set.
pub fn within_vm(b: Budget, vm_mb: Option<u64>) -> Budget {
    match vm_mb {
        Some(vm) => Budget { memory_mb: b.memory_mb.min(vm.saturating_sub(GUEST_RESERVE_MB)), ..b },
        None => b,
    }
}

/// The three budgets as numbers. Apps run on the PC, never in the VM.
pub fn budgets_of(s: &State) -> Budgets {
    Budgets {
        containers: within_vm(budget::budget(s.settings.containers, s.pc_mb, s.threads).budget, s.vm_mb),
        clusters: within_vm(budget::cluster_budget(s.settings.clusters).budget, s.vm_mb),
        apps: programs::apps_budget(s.settings.apps),
    }
}

/// `project`'s own budget, never above the containers budget; `None` when it has none. A
/// figure it leaves at 0 is the containers budget's.
pub fn project_budget(s: &State, project: &str) -> Option<Budget> {
    let row = s.settings.projects.get(project)?;
    let total = budgets_of(s).containers;
    let memory_mb = if row.memory_gb > 0.0 { ((row.memory_gb * 1024.0).round() as u64).min(total.memory_mb) } else { total.memory_mb };
    Some(Budget { memory_mb, cpus: if row.cores > 0 { row.cores.min(total.cpus) } else { total.cpus } })
}

/// The projects with a memory budget of their own and their running containers, for the
/// watchdog. A project is its containers' compose project (or pod), whichever chat runs them.
fn projects_of(s: &State, services: &[Service]) -> Vec<watchdog::Project> {
    s.settings
        .projects
        .iter()
        .filter(|(_, row)| row.memory_gb > 0.0)
        .filter_map(|(name, _)| {
            let members = services
                .iter()
                .filter(|x| x.running && x.project == *name)
                .map(|x| watchdog::Member {
                    row: Watched {
                        target: Target { name: x.row.clone(), kind: "container".into(), sandbox: x.owner.clone(), measure: Measure::Containers(vec![x.row.clone()]), limit_mb: None },
                        kind: Kind::Container,
                        cpus: None,
                        held_by_os: false,
                    },
                    up_secs: x.up_secs,
                })
                .collect();
            Some(watchdog::Project { name: name.clone(), memory_mb: project_budget(s, name)?.memory_mb, members })
        })
        .collect()
}

/// Which budgets the OS holds at `level`. No OS caps the sum of sandbox apps.
pub fn held_by_os(level: CapsLevel) -> HeldByOs {
    let (_, total) = caps::watchdog_holds(level);
    HeldByOs { containers: !total, clusters: !total, apps: false }
}

/// The containers budget as set, the VM's size, and what workloads really get.
pub fn capacity(s: &State) -> Value {
    let set = budget::budget(s.settings.containers, s.pc_mb, s.threads);
    let effective = within_vm(set.budget, s.vm_mb);
    let restricted = effective != set.budget;
    let mut out = json!({
        "configured": set.state(),
        "vm": {"memory_mb": s.vm_mb, "guest_reserve_mb": GUEST_RESERVE_MB},
        "effective": {"memory_mb": effective.memory_mb, "cpus": effective.cpus},
        "restricted": restricted,
        "caps": s.level.as_str(),
    });
    if restricted {
        out["why"] = format!(
            "The Linux VM has {} MB and keeps {GUEST_RESERVE_MB} MB for itself, so workloads get {} MB of the {} MB budget. \
             Ducky never raises the VM's Windows-wide limit itself.",
            s.vm_mb.unwrap_or_default(),
            effective.memory_mb,
            set.budget.memory_mb,
        )
        .into();
    }
    if s.vm_mb.is_none() {
        out["note"] = "The VM's size isn't known yet (it hasn't run since Ducky started): the budget is shown as set.".into();
    }
    out
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::for_pc()));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

/// The numbers now.
pub fn now() -> State {
    state().clone()
}

/// The three budgets now (the watchdog's, `sandbox_limits`' and the per-service preview's).
pub fn budgets() -> Budgets {
    budgets_of(&now())
}

pub fn caps_level() -> CapsLevel {
    state().level
}

/// New settings: what runs is held to them from the next look on.
pub fn apply(settings: SandboxSettings) {
    state().settings = settings;
    watchdog::wake();
}

/// The caps level a machine start decided (`CapsCache`).
pub fn set_caps_level(level: CapsLevel) {
    state().level = level;
    watchdog::wake();
}

/// The VM's memory as its guest reports it (a guest look, `pod_stats`).
pub fn set_vm_memory(mb: u64) {
    state().vm_mb = Some(mb).filter(|mb| *mb > 0);
    watchdog::wake();
}

/// After any save of a sandbox field (`sandbox_set_budget` or the settings tool): read the
/// settings again, then the VM idle time and the box and cluster rows count, and what runs is
/// held to them.
pub async fn budget_changed(api: &Api) {
    match settings::load(api).await {
        Ok(s) => {
            settings::take_effect(&s);
            apply(s)
        }
        Err(e) => tracing::warn!("sandbox budgets: settings unreadable, keeping the last ones: {e}"),
    }
}

/// What the container, stack, cluster and terminal owners hand in.
#[derive(Clone, Copy)]
pub struct Sources {
    /// Every container, stack, cluster and sandbox terminal row now.
    pub watched: fn() -> Vec<Watched>,
    /// One chat's container, service, cluster and terminal rows for `sandbox_limits`.
    pub limit_rows: fn(&str) -> Vec<Row>,
    /// Keeps a non-app row's cap: (chat, name, MB, cores).
    pub keep: fn(&str, &str, u64, f64) -> Result<(), String>,
    /// `podman <args>` in the VM; blocks, never wakes a sleeping machine.
    pub podman: fn(&[String]) -> Result<(), String>,
    /// A container's (`memory.max`, `cpu.max`).
    pub cgroup: fn(&str) -> Result<(String, String), String>,
    /// Every owned stack service now, as its owner knows it (no engine call).
    pub services: fn() -> Vec<Service>,
}

/// One owned service as its owner knows it now; the baseline pass reads nothing else.
#[derive(Clone, Debug, Default)]
pub struct Service {
    pub owner: String,
    pub project: String,
    pub service: String,
    /// Its watched row's name in the meter's snapshot.
    pub row: String,
    pub running: bool,
    pub restarting: bool,
    /// Its health check's answer; `None`: it has none.
    pub healthy: Option<bool>,
    /// Seconds since it last started.
    pub up_secs: u64,
    pub revision: String,
    pub image: String,
    pub memory_mb: u64,
    pub cpus: f64,
    /// Config pairs; only their hashes are kept ([`changes::fingerprints`]).
    pub config: Vec<(String, String)>,
    pub ports: Vec<u16>,
    /// The last event that observed it.
    pub seq: u64,
}

/// Without a health check, running this long with no restart is healthy.
pub const SETTLED: Duration = Duration::from_secs(60);
/// One baseline a minute per service at most.
pub const BASELINE_EVERY: Duration = Duration::from_secs(60);

impl Service {
    fn is_healthy(&self) -> bool {
        self.running && !self.restarting && self.healthy.unwrap_or(self.up_secs >= SETTLED.as_secs())
    }

    fn key(&self) -> (String, String, String) {
        (self.owner.clone(), self.project.clone(), self.service.clone())
    }

    /// `ok`, or the reason code the comparison shows.
    fn health(&self) -> &'static str {
        match () {
            _ if !self.running => "stopped",
            _ if self.restarting => "restarting",
            _ if self.healthy == Some(false) => "unhealthy",
            _ if self.is_healthy() => "ok",
            _ => "starting",
        }
    }

    /// Its comparison state with the CPU and memory a look measured: the one builder for
    /// baselines and for the state now.
    fn snapshot(&self, cpu_pct: f64, memory_used_mb: u64, at: &str) -> changes::Snapshot {
        let pairs: Vec<(&str, &str)> = self.config.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        changes::Snapshot {
            revision: self.revision.clone(),
            spec: changes::Spec { image: self.image.clone(), memory_mb: self.memory_mb, cpus: self.cpus },
            config: changes::fingerprints(&pairs),
            ports: self.ports.clone(),
            health: self.health().into(),
            cpu_pct,
            memory_used_mb,
            at: at.to_string(),
            seq: self.seq,
        }
    }
}

/// When each service's baseline was last saved.
#[derive(Default)]
pub struct Baselines {
    saved: HashMap<(String, String, String), Instant>,
}

pub type Save<'a> = &'a mut dyn FnMut(&str, &str, &str, changes::Snapshot);

impl Baselines {
    /// Saves each healthy service the look measured, unless it got one in the last minute.
    /// A failing, restarting or stopped service saves nothing: its last healthy run stays.
    pub fn pass(&mut self, services: &[Service], snap: &Snapshot, now: Instant, at: &str, save: Save<'_>) {
        let keys: HashSet<_> = services.iter().map(Service::key).collect();
        self.saved.retain(|k, _| keys.contains(k));
        for s in services.iter().filter(|s| s.is_healthy()) {
            let Some(used) = snap.rows.iter().find(|r| r.name == s.row) else { continue };
            let k = s.key();
            if self.saved.get(&k).is_some_and(|t| now.duration_since(*t) < BASELINE_EVERY) {
                continue;
            }
            self.saved.insert(k, now);
            save(&s.owner, &s.project, &s.service, s.snapshot(used.cpu_percent, used.memory_mb, at));
        }
    }
}

/// One memory look: `measure` gets the budget as given, then the baselines pass reads it.
#[allow(clippy::too_many_arguments)]
fn sample(
    measure: fn(&[Target], bool, Option<Budget>) -> Snapshot,
    targets: &[Target],
    with_containers: bool,
    budget: Option<Budget>,
    services: &[Service],
    baselines: &Mutex<Baselines>,
    now: Instant,
    save: Save<'_>,
) -> Snapshot {
    let snap = measure(targets, with_containers, budget);
    if !services.is_empty() {
        let at = crate::skills::memory::iso_now();
        baselines.lock().unwrap_or_else(|p| p.into_inner()).pass(services, &snap, now, &at, save);
    }
    snap
}

static SOURCES: OnceLock<Sources> = OnceLock::new();

/// Overrides [`DEFAULT_SOURCES`] (tests, or an owner with live rows).
pub fn connect_sources(sources: Sources) {
    let _ = SOURCES.set(sources);
    watchdog::wake();
}

/// What the monitor reads until [`connect_sources`]: the shared inventory's cached rows with
/// the caps kept here merged in, open sandbox terminals, and the VM's quiet `podman` and
/// cgroup read (neither wakes a sleeping machine).
pub const DEFAULT_SOURCES: Sources = Sources {
    watched: live_watched,
    limit_rows: live_limit_rows,
    keep: keep_cap,
    podman: super::vm::podman_quiet_named,
    cgroup: super::vm::cgroup_caps,
    services: live_services,
};

/// Caps kept for non-app rows, by (chat, row name) and (chat, container): MB and cores.
// ponytail: in memory, so a restart forgets them (the OS-held cgroup keeps a live container's
// cap); a stack manifest / container record that keeps them is the upgrade.
static CAPS: LazyLock<Mutex<HashMap<(String, String), (u64, f64)>>> = LazyLock::new(Mutex::default);

fn kept(chat: &str, key: &str) -> Option<(u64, f64)> {
    CAPS.lock().unwrap_or_else(|p| p.into_inner()).get(&(chat.to_string(), key.to_string())).copied()
}

fn store_cap(chat: &str, name: &str, container: Option<&str>, memory_mb: u64, cpus: f64) {
    let mut caps = CAPS.lock().unwrap_or_else(|p| p.into_inner());
    for key in std::iter::once(name).chain(container) {
        caps.insert((chat.to_string(), key.to_string()), (memory_mb, cpus));
    }
}

/// `Sources.keep`: one of the chat's own rows in the inventory's cache, else refused.
fn keep_cap(chat: &str, name: &str, memory_mb: u64, cpus: f64) -> Result<(), String> {
    let rows = super::inventory::limit_rows(chat);
    let row = rows.iter().find(|r| r.name == name).ok_or_else(|| format!("not_found: no row {name} in this chat."))?;
    store_cap(chat, name, row.container.as_deref(), memory_mb, cpus);
    watchdog::wake();
    Ok(())
}

/// The OS holds each container's own cap at this level (else the watchdog does).
fn os_holds_each(level: CapsLevel) -> bool {
    !caps::watchdog_holds(level).0
}

/// A cached watched row with what the cache can't know: its kept cap (a group's is the sum
/// of its containers', when each has one) and who holds it.
fn with_limit(mut w: Watched, level: CapsLevel, kept: impl Fn(&str, &str) -> Option<(u64, f64)>) -> Watched {
    let chat = w.target.sandbox.clone();
    let parts: Option<Vec<(u64, f64)>> = match &w.target.measure {
        Measure::Containers(names) if !names.is_empty() => names.iter().map(|c| kept(&chat, c)).collect(),
        _ => None,
    };
    let cap = parts.map(|p| p.iter().fold((0, 0.0), |(m, c), (mb, cpus)| (m + mb, c + cpus))).or_else(|| kept(&chat, &w.target.name));
    if let Some((mb, cpus)) = cap {
        w.target.limit_mb = Some(mb);
        w.cpus = Some(cpus).filter(|c| *c > 0.0);
    }
    w.held_by_os = matches!(w.target.measure, Measure::Containers(_)) && os_holds_each(level);
    w
}

/// A sandbox terminal as a watched row: its shell and what it runs.
fn terminal_row(chat: &str, session: &str, shell_pid: i64) -> Watched {
    Watched {
        target: Target { name: format!("{chat}/terminal-{session}"), kind: "terminal".into(), sandbox: chat.into(), measure: Measure::Tree(shell_pid), limit_mb: None },
        kind: Kind::Terminal,
        cpus: None,
        held_by_os: false,
    }
}

/// Every open terminal whose folder is inside its chat's sandbox.
fn terminal_rows() -> Vec<Watched> {
    let manager = &crate::terminals::manager::MANAGER;
    manager
        .list()
        .into_iter()
        .filter_map(|t| {
            let (id, chat, cwd) = (t["session_id"].as_str()?, t["conv_id"].as_str()?, t["cwd"].as_str()?);
            if chat.is_empty() || t["alive"] == false {
                return None;
            }
            let sandbox = super::paths::sandbox_dir(chat, false).ok()?;
            if !super::teardown::is_chats(cwd, &sandbox) {
                return None;
            }
            let pid = manager.get(id)?.pid;
            (pid > 0).then(|| terminal_row(chat, id, i64::from(pid)))
        })
        .collect()
}

fn live_watched() -> Vec<Watched> {
    let level = caps_level();
    let mut rows: Vec<Watched> = super::inventory::watched().into_iter().map(|w| with_limit(w, level, kept)).collect();
    rows.extend(terminal_rows());
    rows
}

/// A cached limits row with its cap (kept here, else its cgroup, else its budget), its use
/// from the meter's last point, and who holds it.
fn with_caps(
    mut r: Row,
    chat: &str,
    level: CapsLevel,
    b: Budgets,
    kept: impl Fn(&str, &str) -> Option<(u64, f64)>,
    cgroup: impl Fn(&str) -> (Option<u64>, Option<f64>),
    usage: impl Fn(&str) -> (f64, u64),
) -> Row {
    let budget = if r.kind == RowKind::Cluster { b.clusters } else { b.containers };
    let (mb, cpus) = match kept(chat, &r.name) {
        Some((mb, cpus)) => (Some(mb), Some(cpus)),
        None => r.container.as_deref().map_or((None, None), &cgroup),
    };
    r.memory_mb = mb.unwrap_or(budget.memory_mb);
    r.cpus = cpus.unwrap_or(f64::from(budget.cpus));
    let by_name = usage(&r.name).1;
    r.used_mb = if by_name > 0 { by_name } else { r.container.as_deref().map_or(0, |c| usage(c).1) };
    r.held_by = if os_holds_each(level) { HeldBy::Os } else { HeldBy::Ducky };
    r
}

fn live_limit_rows(chat: &str) -> Vec<Row> {
    let (level, b) = (caps_level(), budgets());
    let cgroup = |c: &str| (sources().cgroup)(c).map_or((None, None), |(m, cpu)| limits::parse_cgroup(&m, &cpu));
    super::inventory::limit_rows(chat).into_iter().map(|r| with_caps(r, chat, level, b, kept, cgroup, usage_now)).collect()
}

/// A service with its kept cap, by its container (`row`) or its `project/service` row.
fn with_service_cap(mut s: Service, kept: impl Fn(&str, &str) -> Option<(u64, f64)>) -> Service {
    if let Some((mb, cpus)) = kept(&s.owner, &s.row).or_else(|| kept(&s.owner, &format!("{}/{}", s.project, s.service))) {
        (s.memory_mb, s.cpus) = (mb, cpus);
    }
    s
}

fn live_services() -> Vec<Service> {
    super::inventory::services().into_iter().map(|s| with_service_cap(s, kept)).collect()
}

fn sources() -> Sources {
    SOURCES.get().copied().unwrap_or(DEFAULT_SOURCES)
}

/// The watchdog's host on this PC.
pub struct Monitor {
    api: Arc<Api>,
    baselines: Mutex<Baselines>,
}

/// `sandbox.cap_hit`'s kind for a stop; `None` for a socket stop (`tell_socket_stop` counts it).
fn cap_kind(row: &Watched, sentence: &str) -> Option<&'static str> {
    if sentence.contains("network sockets") {
        return None;
    }
    Some(if sentence.contains("memory budget") {
        "budget"
    } else if matches!(row.kind, Kind::Container | Kind::Cluster) {
        "container"
    } else {
        "app"
    })
}

/// Ends a row's processes or containers; whether anything ended. Blocks.
fn end(row: &Watched) -> bool {
    match &row.target.measure {
        Measure::Tree(root) if row.kind == Kind::Terminal => watchdog::stop_below(*root) > 0,
        // A sandbox MCP server (`watch_pid`): not a program, so its tree.
        Measure::Tree(root) => {
            let name = proc::table().get(root).map(|p| p.name.clone()).unwrap_or_default();
            proc::terminate_tree(*root, &name)
        }
        Measure::Containers(names) => {
            let s = sources();
            names.iter().filter(|c| (s.podman)(&watchdog::podman_stop_args(c)).is_ok()).count() > 0
        }
    }
}

impl watchdog::Host for Monitor {
    fn rows(&self) -> Vec<Watched> {
        let mut rows = watchdog::app_rows();
        rows.extend(watchdog::pid_rows());
        rows.extend((sources().watched)());
        rows
    }
    fn budgets(&self) -> Budgets {
        budgets()
    }
    fn held(&self) -> HeldByOs {
        held_by_os(caps_level())
    }
    fn projects(&self) -> Vec<watchdog::Project> {
        let s = now();
        if s.settings.projects.is_empty() {
            return Vec::new();
        }
        projects_of(&s, &(sources().services)())
    }
    /// Below `total`, or while a project has a memory budget of its own: no OS holds that sum.
    fn watch_containers(&self) -> bool {
        let s = state();
        s.level != CapsLevel::Total || s.settings.projects.values().any(|p| p.memory_gb > 0.0)
    }
    fn snapshot(&self, targets: &[Target], with_containers: bool, budget: Option<Budget>) -> Snapshot {
        let services = (sources().services)();
        let mut save = |owner: &str, project: &str, service: &str, s: changes::Snapshot| changes::recovery().save_healthy(owner, project, service, s);
        sample(watchdog::live_snapshot, targets, with_containers, budget, &services, &self.baselines, Instant::now(), &mut save)
    }
    fn stop(&self, row: &Watched, sentence: &str) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let (row, said, api) = (row.clone(), sentence.to_string(), Arc::clone(&self.api));
        rt.spawn(async move {
            let app = match &row.target.measure {
                Measure::Tree(pid) if row.kind == Kind::App => watchdog::stop_app(*pid, said.clone()).await,
                _ => false,
            };
            let ended = app || {
                let r = row.clone();
                tokio::task::spawn_blocking(move || end(&r)).await.unwrap_or(false)
            };
            if let (true, Some(kind)) = (ended, cap_kind(&row, &said)) {
                crate::api::usage_events::sandbox_cap_hit(&api, kind, "watchdog").await;
            }
        });
    }
    fn lower(&self, row: &Watched) {
        let Measure::Tree(root) = &row.target.measure else { return };
        let root = *root;
        watchdog::record_priority_lowered(row);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(move || watchdog::lower_tree(root));
        }
    }
    fn sockets(&self) -> (proc::Table, Vec<TcpRow>) {
        watchdog::live_sockets()
    }
    fn stopped_for_sockets(&self, row: &Watched, held: usize) {
        watchdog::record_socket_stop(row, held);
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let (row, api) = (row.clone(), Arc::clone(&self.api));
        rt.spawn(async move { watchdog::tell_socket_stop(&api, &row, held).await });
    }
}

/// Once at the sandbox's start-up: the watchdog gets its host, programs wake it, and the
/// saved budgets are read.
pub fn connect_monitor(api: Arc<Api>) {
    watchdog::connect(Arc::new(Monitor { api: Arc::clone(&api), baselines: Mutex::default() }));
    programs::connect_watchdog(watchdog::wake);
    super::panel::connect_changes(change_hooks());
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        // The watchdog's numbers only. `apply_saved_budgets` puts the saved settings to work at
        // start-up; a second writer here landed its older idle time on one saved meanwhile.
        rt.spawn(async move {
            match settings::load(&api).await {
                Ok(saved) => apply(saved),
                Err(e) => tracing::warn!("sandbox budgets: settings unreadable at start-up: {e}"),
            }
        });
    }
}

/// `sandbox_limits`' host for one chat: its apps from `programs`, the rest from [`Sources`].
pub struct ChatLimits {
    chat: String,
    apps: fn(&str) -> Vec<Row>,
    set_caps: fn(&str, &str, i64, f64) -> Option<bool>,
}

/// The host `sandbox_limits` / `sandbox_set_limits` use for `chat`.
pub fn limits_host(chat: &str) -> ChatLimits {
    ChatLimits { chat: chat.to_string(), apps: app_limit_rows, set_caps: programs::set_caps_of }
}

/// How long the caps the tab shows are kept: a container's own cap is read from its cgroup,
/// one engine call each, and the tab asks every few seconds.
const SHOWN_FOR: Duration = Duration::from_secs(60);
/// A chat's shown caps: when they were read, for which rows, and the answer.
type Shown = (Instant, Vec<String>, Vec<Value>);
static SHOWN: LazyLock<Mutex<HashMap<String, Shown>>> = LazyLock::new(Mutex::default);

/// One cap as the tab reads it (`SandboxLimits`), by the name its meter has.
fn shown_cap(chat: &str, name: &str, memory_mb: u64, cpus: f64, by_os: bool) -> Value {
    json!({"sandbox": chat, "name": name, "memory_mb": memory_mb, "cpus": cpus, "enforced_by": if by_os { "os" } else { "watchdog" }})
}

/// The tab's caps for these running apps, and for the containers and clusters of `chats`.
/// Blocks; never wakes a sleeping machine.
pub fn shown_caps(apps: &[Watched], chats: &HashSet<String>) -> Vec<Value> {
    let budget = budgets().apps;
    let mut out: Vec<Value> = apps
        .iter()
        .map(|w| {
            let (chat, name) = (&w.target.sandbox, w.target.name.as_str());
            let name = name.strip_prefix(&format!("{chat}/")).unwrap_or(name);
            shown_cap(chat, name, w.target.limit_mb.unwrap_or(budget.memory_mb), w.cpus.unwrap_or(f64::from(budget.cpus)), w.held_by_os)
        })
        .collect();
    for chat in chats {
        let names: Vec<String> = super::inventory::limit_rows(chat).into_iter().filter_map(|r| r.container).collect();
        out.extend(kept_shown(chat, names, Instant::now(), || {
            let level = caps_level();
            (sources().limit_rows)(chat)
                .into_iter()
                .map(|r| {
                    // A service is listed by its container, a cluster by its own name.
                    let name = r.container.as_deref().filter(|_| r.kind != RowKind::Cluster).unwrap_or(&r.name);
                    shown_cap(chat, name, r.memory_mb, r.cpus, level != CapsLevel::Watched && r.held_by == HeldBy::Os)
                })
                .collect()
        }));
    }
    out
}

/// `chat`'s kept answer while it is fresh and for the same containers, else `read` again.
fn kept_shown(chat: &str, names: Vec<String>, now: Instant, read: impl FnOnce() -> Vec<Value>) -> Vec<Value> {
    if names.is_empty() {
        return Vec::new();
    }
    if let Some((at, had, caps)) = SHOWN.lock().unwrap_or_else(|p| p.into_inner()).get(chat) {
        if *had == names && now.duration_since(*at) < SHOWN_FOR {
            return caps.clone();
        }
    }
    let caps = read();
    SHOWN.lock().unwrap_or_else(|p| p.into_inner()).insert(chat.to_string(), (now, names, caps.clone()));
    caps
}

/// The project `row` belongs to: its service's, else the stack its name starts with.
fn project_of(services: &[Service], chat: &str, row: &Row) -> Option<String> {
    let container = row.container.as_deref()?;
    let known = services.iter().find(|s| s.owner == chat && s.row == container).map(|s| s.project.clone());
    known.or_else(|| row.name.split_once('/').map(|(stack, _)| stack.to_string())).filter(|p| !p.is_empty())
}

/// Refuses a cap that takes `project` over `budget`: the new cap and what the project's
/// `others` may take. One without a cap of its own (it shows the whole `total`) counts with
/// what it uses now. A 0 leaves that figure as it is.
fn project_refusal(project: &str, budget: Budget, total: Budget, others: &[Row], memory_mb: u64, cpus: f64) -> Option<Value> {
    let taken_mb: u64 = others.iter().map(|r| if r.memory_mb < total.memory_mb { r.memory_mb } else { r.used_mb }).sum();
    let taken_cpus: f64 = others.iter().map(|r| r.cpus).filter(|c| *c < f64::from(total.cpus)).sum();
    let memory = memory_mb > 0 && taken_mb + memory_mb > budget.memory_mb;
    let cores = cpus > 0.0 && taken_cpus + cpus > f64::from(budget.cpus);
    (memory || cores).then(|| {
        json!({
            "ok": false,
            "code": "over_budget",
            "error": format!(
                "{project}'s budget is {} MB and {} cores, and its other containers take {taken_mb} MB and {taken_cpus} cores of it: raise the project's budget in Limits first.",
                budget.memory_mb, budget.cpus
            ),
        })
    })
}

/// The refusal for a cap on `chat`'s `row` that takes its project over its own budget.
fn over_project(chat: &str, row: &Row, rows: &[Row], memory_mb: u64, cpus: f64) -> Option<Value> {
    if row.kind == RowKind::Cluster {
        return None;
    }
    let s = now();
    let services = (sources().services)();
    let project = project_of(&services, chat, row)?;
    let budget = project_budget(&s, &project)?;
    let others: Vec<Row> = rows.iter().filter(|r| r.name != row.name && project_of(&services, chat, r).as_deref() == Some(project.as_str())).cloned().collect();
    project_refusal(&project, budget, budgets_of(&s).containers, &others, memory_mb, cpus)
}

/// The name of `chat`'s row that `asked` means: the row's own, a stack's service as the other
/// tools take it (`shop/web`), its container's, or the name a lone container was given. No such
/// row: `asked`, which finds none either.
pub fn row_named(chat: &str, asked: &str) -> String {
    named_in(&super::inventory::limit_rows(chat), chat, asked.trim(), &|container| super::containers::plain_name(chat, container))
}

fn named_in(rows: &[Row], chat: &str, asked: &str, given: &dyn Fn(&str) -> Option<String>) -> String {
    let full = asked.split_once('/').map(|(stack, service)| format!("{}/{service}", super::vm::stacks::project_name(chat, stack)));
    let own = rows.iter().find(|r| r.name == asked);
    let found = own.or_else(|| rows.iter().find(|r| Some(&r.name) == full.as_ref() || r.container.as_deref() == Some(asked)));
    let found = found.or_else(|| rows.iter().find(|r| given(&r.name).as_deref() == Some(asked)));
    found.map_or_else(|| asked.to_string(), |r| r.name.clone())
}

/// The refusal when this cap on `chat`'s row `name` takes its project over the project's own
/// budget; `None` when it fits, there is no such row, or no project has a budget. Blocks.
pub fn project_refuses(chat: &str, name: &str, memory_mb: u64, cpus: f64) -> Option<Value> {
    if now().settings.projects.is_empty() {
        return None;
    }
    let rows = limits_host(chat).rows();
    let row = rows.iter().find(|r| r.name == name)?;
    over_project(chat, row, &rows, memory_mb, cpus)
}

/// [`limits::change`] for `chat`'s row `name`, held to its project's budget first.
fn change_limits(chat: &str, name: &str, memory_mb: u64, cpus: f64, force: bool) -> Value {
    project_refuses(chat, name, memory_mb, cpus).unwrap_or_else(|| limits::change(&limits_host(chat), budgets(), caps_level(), name, memory_mb, cpus, force))
}

/// The tab's `sandbox_set_limits`: one row of `chat`, by its own name or its container's.
pub fn set_limits(chat: &str, name: &str, memory_mb: u64, cpus: f64, force: bool) -> Value {
    let host = limits_host(chat);
    let Some(row) = host.rows().into_iter().find(|r| r.name == name || r.container.as_deref() == Some(name)) else {
        return json!({"ok": false, "code": "not_found", "error": format!("{name} isn't running, so it has no cap to change.")});
    };
    let mut out = change_limits(chat, &row.name, memory_mb, cpus, force);
    if out["code"] == "below_use" {
        // The tab asks the person, then sends it again with `force`.
        out["ask"] = format!("{name} uses {} MB now. A {memory_mb} MB cap can stop it. Set it anyway?", row.used_mb).into();
    }
    SHOWN.lock().unwrap_or_else(|p| p.into_inner()).remove(chat);
    out
}

/// A chat's running apps; without a cap of its own an app's cap is the apps budget. Blocks.
fn app_limit_rows(chat: &str) -> Vec<Row> {
    let apps = budgets().apps;
    let procs = proc::table();
    programs::of(chat)
        .into_iter()
        .filter(|p| p.alive())
        .map(|p| Row {
            name: p.name.clone(),
            kind: RowKind::App,
            memory_mb: u64::try_from(p.memory_cap_mb()).ok().filter(|mb| *mb > 0).unwrap_or(apps.memory_mb),
            cpus: p.cpus().unwrap_or(f64::from(apps.cpus)),
            used_mb: p.tree(&procs).iter().filter_map(|pid| procs.get(pid)).map(|x| x.rss).sum::<u64>() / MB,
            held_by: if p.held_by_os() { HeldBy::Os } else { HeldBy::Ducky },
            container: None,
        })
        .collect()
}

impl LimitsHost for ChatLimits {
    fn rows(&self) -> Vec<Row> {
        let mut rows = (self.apps)(&self.chat);
        rows.extend((sources().limit_rows)(&self.chat));
        rows
    }
    fn podman(&self, args: &[String]) -> Result<(), String> {
        (sources().podman)(args)
    }
    fn cgroup(&self, container: &str) -> Result<(String, String), String> {
        (sources().cgroup)(container)
    }
    /// An app's cap applies to the running program at once (S8.32).
    fn keep(&self, name: &str, memory_mb: u64, cpus: f64) -> Result<(), String> {
        if (self.apps)(&self.chat).iter().any(|r| r.name == name) {
            let mb = i64::try_from(memory_mb).unwrap_or(i64::MAX);
            return (self.set_caps)(&self.chat, name, mb, cpus).map(|_| ()).ok_or_else(|| format!("{name} is no longer running."));
        }
        (sources().keep)(&self.chat, name, memory_mb, cpus)
    }
}

// ── the last-healthy comparison's hooks (S8.52) ─────────────────────────────

/// The comparison's hooks on this PC: the monitor's service rows and builder, `ChatLimits`
/// for caps, the saved-container runner for images. Nothing here wakes a sleeping engine.
pub fn change_hooks() -> ChangeHooks {
    ChangeHooks { current: current_now, fits: fits_now, write: write_now, probe: probe_now }
}

/// The meter's last numbers for a row, or none yet.
fn usage_now(row: &str) -> (f64, u64) {
    super::stats::meter().history(row).last().map_or((0.0, 0), |p| (p.cpu_percent, p.memory_mb))
}

/// The memory each running project's containers use now, in MB (the meter's last look).
pub fn projects_in_use() -> std::collections::BTreeMap<String, u64> {
    use_of(&(sources().services)(), usage_now)
}

fn use_of(services: &[Service], usage: impl Fn(&str) -> (f64, u64)) -> std::collections::BTreeMap<String, u64> {
    let mut out = std::collections::BTreeMap::new();
    for s in services.iter().filter(|s| s.running && !s.project.is_empty()) {
        *out.entry(s.project.clone()).or_default() += usage(&s.row).1;
    }
    out
}

fn find<'a>(services: &'a [Service], project: &str, service: &str) -> Option<&'a Service> {
    // ponytail: the first owner wins if two chats reuse a project and service name.
    services.iter().find(|s| s.project == project && s.service == service)
}

/// `(owner, state now)` of `project/service`, built as the monitor builds a baseline.
fn current_in(services: &[Service], project: &str, service: &str, usage: impl Fn(&str) -> (f64, u64), at: &str) -> Option<(String, changes::Snapshot)> {
    let s = find(services, project, service)?;
    let (cpu, mb) = usage(&s.row);
    Some((s.owner.clone(), s.snapshot(cpu, mb, at)))
}

fn current_now(project: &str, service: &str) -> Option<(String, changes::Snapshot)> {
    current_in(&(sources().services)(), project, service, usage_now, &crate::skills::memory::iso_now())
}

/// The recheck `sandbox_limits` makes for a service's cap (`limits::change`): the
/// containers budget and the smallest cap.
fn fits_in(b: Budgets, spec: &changes::Spec) -> Result<(), String> {
    if spec.memory_mb < limits::MIN_MB || spec.cpus < limits::MIN_CPUS {
        return Err(format!("bad_argument: a cap is at least {} MB and {} core.", limits::MIN_MB, limits::MIN_CPUS));
    }
    let c = b.containers;
    if spec.memory_mb > c.memory_mb || spec.cpus > f64::from(c.cpus) {
        return Err(format!("over_budget: the containers budget is {} MB and {} cores: raise it in Settings first.", c.memory_mb, c.cpus));
    }
    Ok(())
}

fn fits_now(_owner: &str, spec: &changes::Spec) -> Result<(), String> {
    fits_in(budgets(), spec)
}

/// A `limits` answer as the comparison's `code: sentence`.
fn limits_result(out: &Value) -> Result<(), String> {
    if out["ok"] == true {
        return Ok(());
    }
    Err(format!("{}: {}", out["code"].as_str().unwrap_or("engine_unavailable"), out["error"].as_str().unwrap_or_default()))
}

fn write_now(owner: &str, project: &str, service: &str, field: &str, spec: &changes::Spec) -> Result<(), String> {
    match field {
        // The service's row as `sandbox_limits` names it (`stack/service`); never forced past its use.
        "cap" => limits_result(&change_limits(owner, &format!("{project}/{service}"), spec.memory_mb, spec.cpus, false)),
        "image" => write_image(owner, project, service, &spec.image),
        other => Err(format!("bad_argument: no writer for {other}")),
    }
}

/// The saved container `service` back on `image`, through the runner's replace (the old one
/// stays until the new one is healthy). A sleeping VM is refused, never started.
fn write_image(owner: &str, project: &str, service: &str, image: &str) -> Result<(), String> {
    let root = super::paths::sandbox_dir(owner, false)?;
    containers::with_live(owner, project, &root, |ctx| {
        if !matches!(ctx.engine.map(|e| e.state()), Some(EngineState::Ready)) {
            return Err("engine_unavailable: the sandbox VM is asleep; start it, then apply again.".to_string());
        }
        let rec = containers::known(ctx, service).ok_or_else(|| format!("not_found: no saved container '{service}' in this chat (a stack service changes through its compose file)."))?;
        let new = containers::Spec { image: image.to_string(), image_id: String::new(), ..rec.spec };
        containers::replace(ctx, &new).map(|_| ()).map_err(|p| match p {
            containers::Problem::Refused(why) => format!("refused: {why}"),
            containers::Problem::Conflict { port, .. } => format!("conflict: port {port} is taken on this PC."),
        })
    })?
}

/// One look at the row's health: the owner's own service, with a health check only.
fn probe_in(services: &[Service], owner: &str, project: &str, service: &str, usage: impl Fn(&str) -> (f64, u64)) -> Option<changes::Probe> {
    let s = find(services, project, service).filter(|s| s.owner == owner)?;
    let checked = s.healthy?;
    Some(changes::Probe {
        workload: format!("{project}/{service}"),
        ok: checked && s.running && !s.restarting,
        latency_ms: 0,
        memory_mb: usage(&s.row).1,
    })
}

fn probe_now(owner: &str, project: &str, service: &str) -> Option<changes::Probe> {
    probe_in(&(sources().services)(), owner, project, service, usage_now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::settings::Budget as Setting;
    use crate::sandbox::stats::Row as Used;
    use crate::sandbox::stats::{Vm, VmBudget};
    use crate::sandbox::vm::exit::Ended;
    use crate::sandbox::vm::limits;
    use crate::sandbox::watchdog::{Action, Watchdog};

    const AUTO: Setting = Setting { memory_gb: 0.0, cores: 0 };

    #[test]
    fn the_tab_reads_an_apps_cap_by_its_own_name() {
        let app = |limit_mb, cpus| Watched {
            target: Target { name: "c1/ducky-ui-dev".into(), kind: "app".into(), sandbox: "c1".into(), measure: Measure::Tree(10), limit_mb },
            kind: Kind::App,
            cpus,
            held_by_os: false,
        };
        let caps = shown_caps(&[app(Some(1024), Some(1.5))], &HashSet::new());
        assert_eq!(caps, [json!({"sandbox": "c1", "name": "ducky-ui-dev", "memory_mb": 1024, "cpus": 1.5, "enforced_by": "watchdog"})]);
        // Without a cap of its own it has the apps budget.
        let budget = budgets().apps;
        assert_eq!(shown_caps(&[app(None, None)], &HashSet::new())[0]["memory_mb"], budget.memory_mb);
    }

    #[test]
    fn a_containers_shown_cap_is_read_once_a_minute() {
        let reads = std::cell::Cell::new(0);
        let read = |names: &[&str], at: Instant| {
            kept_shown("shown-caps-test", names.iter().map(|n| n.to_string()).collect(), at, || {
                reads.set(reads.get() + 1);
                vec![json!(reads.get())]
            })
        };
        let start = Instant::now();
        assert_eq!(read(&["web"], start), [json!(1)]);
        assert_eq!(read(&["web"], start + Duration::from_secs(59)), [json!(1)], "kept");
        assert_eq!(read(&["web", "db"], start + Duration::from_secs(59)), [json!(2)], "a new container is read at once");
        assert_eq!(read(&["web", "db"], start + Duration::from_secs(120)), [json!(3)], "and again after a minute");
        assert!(read(&[], start).is_empty() && reads.get() == 3, "nothing listed, nothing asked");
    }

    fn pc(gb: u64, vm_gb: Option<u64>, level: CapsLevel) -> State {
        let settings = SandboxSettings { containers: AUTO, clusters: AUTO, apps: AUTO, ..SandboxSettings::from_fields(|_| Value::Null) };
        State { settings, level, pc_mb: gb * 1024, threads: 8, vm_mb: vm_gb.map(|g| g * 1024) }
    }

    #[test]
    fn automatic_workload_memory_is_a_quarter_of_the_pc_even_with_a_bigger_guest() {
        let b = budgets_of(&pc(16, Some(8), CapsLevel::Total));
        assert_eq!(b.containers, Budget { memory_mb: 4096, cpus: 4 });
        assert_eq!(b.clusters, Budget { memory_mb: 4096, cpus: 2 });
    }

    #[test]
    fn a_small_vm_lowers_the_cap_and_says_so() {
        let mut s = pc(32, Some(8), CapsLevel::Total);
        s.settings.containers = Setting { memory_gb: 12.0, cores: 6 };
        assert_eq!(budgets_of(&s).containers, Budget { memory_mb: 8192 - GUEST_RESERVE_MB, cpus: 6 });
        let report = capacity(&s);
        assert_eq!((report["configured"]["memory_mb"].as_u64(), report["vm"]["memory_mb"].as_u64()), (Some(12288), Some(8192)));
        assert_eq!((report["effective"]["memory_mb"].as_u64(), &report["restricted"]), (Some(7680), &json!(true)));
        assert!(report["why"].as_str().unwrap().contains("never raises"), "{report}");
    }

    #[test]
    fn a_two_gb_machine_caps_a_four_gb_budget_and_no_look_yet_leaves_it() {
        let mut s = pc(32, Some(2), CapsLevel::Total);
        s.settings.containers = Setting { memory_gb: 4.0, cores: 2 };
        s.settings.clusters = Setting { memory_gb: 4.0, cores: 2 };
        let capped = budgets_of(&s);
        assert_eq!(capped.containers, Budget { memory_mb: 2048 - GUEST_RESERVE_MB, cpus: 2 }, "the machine's 2 GB, less its own share");
        assert_eq!(capped.clusters.memory_mb, 2048 - GUEST_RESERVE_MB);
        s.vm_mb = None;
        assert_eq!(budgets_of(&s).containers, Budget { memory_mb: 4096, cpus: 2 }, "not looked at yet: the budget as set");
    }

    #[test]
    fn no_vm_baseline_shows_the_budget_as_set_with_a_note() {
        let report = capacity(&pc(16, None, CapsLevel::Watched));
        assert_eq!((&report["restricted"], report["effective"]["memory_mb"].as_u64()), (&json!(false), Some(4096)));
        assert!(report["note"].as_str().unwrap().contains("isn't known yet"));
        assert!(report.get("why").is_none());
        assert_eq!(report["caps"], "watched");
    }

    #[test]
    fn the_production_host_takes_the_apps_budget_from_the_setting() {
        let mut s = pc(16, None, CapsLevel::Total);
        s.settings.apps = Setting { memory_gb: 3.0, cores: 2 };
        assert_eq!(budgets_of(&s).apps, Budget { memory_mb: 3072, cpus: 2 });
        assert_eq!(budgets_of(&s).apps, programs::apps_budget(s.settings.apps));
        // Automatic follows the PC, never the VM.
        let auto = pc(16, Some(1), CapsLevel::Total);
        assert_eq!(budgets_of(&auto).apps, programs::apps_budget(AUTO));
    }

    #[test]
    fn a_project_budget_never_passes_the_total() {
        let mut s = pc(32, Some(8), CapsLevel::Total);
        s.settings.containers = Setting { memory_gb: 4.0, cores: 4 };
        s.settings.projects.insert("shop".into(), Setting { memory_gb: 2.0, cores: 0 });
        s.settings.projects.insert("big".into(), Setting { memory_gb: 32.0, cores: 16 });
        assert_eq!(project_budget(&s, "shop"), Some(Budget { memory_mb: 2048, cpus: 4 }), "no cores of its own: the total's");
        assert_eq!(project_budget(&s, "big"), Some(Budget { memory_mb: 4096, cpus: 4 }), "the total still wins");
        assert_eq!(project_budget(&s, "other"), None);
    }

    #[test]
    fn the_watchdog_gets_a_projects_running_containers_only() {
        let mut s = pc(16, Some(8), CapsLevel::Total);
        s.settings.projects.insert("shop".into(), Setting { memory_gb: 2.0, cores: 0 });
        s.settings.projects.insert("cores-only".into(), Setting { memory_gb: 0.0, cores: 2 });
        let of = |project: &str, row: &str, running: bool| Service { owner: "c1".into(), project: project.into(), row: row.into(), running, up_secs: 40, ..Service::default() };
        let services = [of("shop", "shop-web", true), of("shop", "shop-old", false), of("api", "api-web", true), of("", "lone", true)];
        let projects = projects_of(&s, &services);
        assert_eq!(projects.len(), 1, "a project without a memory budget has nothing to watch");
        assert_eq!((projects[0].name.as_str(), projects[0].memory_mb), ("shop", 2048));
        assert_eq!(projects[0].members.iter().map(|m| (m.row.target.name.as_str(), m.up_secs)).collect::<Vec<_>>(), [("shop-web", 40)]);
        assert_eq!(use_of(&services, |_| (0.0, 300)), std::collections::BTreeMap::from([("shop".to_string(), 300), ("api".to_string(), 300)]));
    }

    #[test]
    fn a_cap_that_takes_the_project_over_its_budget_is_refused() {
        let row = |name: &str, memory_mb: u64, cpus: f64, used_mb: u64| Row {
            name: format!("shop/{name}"),
            kind: RowKind::Service,
            memory_mb,
            cpus,
            used_mb,
            held_by: HeldBy::Os,
            container: Some(format!("shop-{name}")),
        };
        let (budget, total) = (Budget { memory_mb: 2048, cpus: 2 }, Budget { memory_mb: 8192, cpus: 8 });
        // `db` has a cap; `web` has none of its own (it shows the total) and uses 300 MB.
        let others = [row("db", 1024, 1.0, 200), row("web", 8192, 8.0, 300)];
        assert_eq!(project_refusal("shop", budget, total, &others, 700, 1.0), None);
        let out = project_refusal("shop", budget, total, &others, 1024, 0.0).expect("1024 + 1024 + 300 is over 2048");
        assert_eq!(out["code"], "over_budget");
        assert!(out["error"].as_str().unwrap().starts_with("shop's budget is 2048 MB and 2 cores"), "{out}");
        assert!(project_refusal("shop", budget, total, &others, 0, 1.5).is_some(), "cores are held too");
        let services = [Service { owner: "c1".into(), project: "store".into(), row: "shop-db".into(), ..Service::default() }];
        assert_eq!(project_of(&services, "c1", &others[0]).as_deref(), Some("store"), "as its service says");
        assert_eq!(project_of(&services, "c1", &others[1]).as_deref(), Some("shop"), "else by its name");
    }

    #[test]
    fn what_the_os_holds_follows_the_caps_level() {
        let all = HeldByOs { containers: true, clusters: true, apps: false };
        assert_eq!(held_by_os(CapsLevel::Total), all);
        assert_eq!(held_by_os(CapsLevel::Each), HeldByOs::default());
        assert_eq!(held_by_os(CapsLevel::Watched), HeldByOs::default());
    }

    fn row(name: &str, kind: Kind) -> Watched {
        let measure = if kind == Kind::Container { Measure::Containers(vec![name.into()]) } else { Measure::Tree(10) };
        Watched { target: Target { name: name.into(), kind: "x".into(), sandbox: "s1".into(), measure, limit_mb: None }, kind, cpus: None, held_by_os: false }
    }

    fn look(containers: bool, used: &[(&str, u64)]) -> Snapshot {
        let rows = used.iter().map(|(n, mb)| Used { name: (*n).into(), memory_mb: *mb, ..Used::default() }).collect();
        Snapshot { containers, rows, ..Snapshot::default() }
    }

    /// Each `decide` is one tick: the clock is the loop's count, nothing else.
    fn ticks(dog: &mut Watchdog, n: usize, snap: &Snapshot, rows: &[Watched], s: &State) -> Vec<Action> {
        (0..n).flat_map(|_| dog.decide(snap, rows, &budgets_of(s), held_by_os(s.level))).collect()
    }

    #[test]
    fn an_over_budget_run_is_stopped_where_the_os_does_not_hold_it() {
        let rows = [row("db", Kind::Container), row("api", Kind::Container)];
        let used = look(true, &[("db", 3000), ("api", 1500)]);
        // Windows and the Mac at `total`: the VM holds the 4 GB; Ducky leaves it.
        let held = pc(16, Some(8), CapsLevel::Total);
        assert!(ticks(&mut Watchdog::default(), 4, &used, &rows, &held).is_empty());
        // Linux at `each` and rootless cgroupfs at `watched`: Ducky stops the newest that is enough, once.
        for level in [CapsLevel::Each, CapsLevel::Watched] {
            let s = pc(16, Some(8), level);
            assert_eq!(ticks(&mut Watchdog::default(), 4, &used, &rows, &s), vec![Action::Stop { name: "api".into(), why: Ended::Budget { mb: 4096 } }]);
        }
        // Apps: the setting is the budget, on every OS.
        let mut s = pc(16, None, CapsLevel::Total);
        s.settings.apps = Setting { memory_gb: 2.0, cores: 0 };
        let apps = [row("s1/vite", Kind::App), row("s1/term", Kind::Terminal)];
        let used = look(false, &[("s1/vite", 1500), ("s1/term", 900)]);
        assert_eq!(ticks(&mut Watchdog::default(), 2, &used, &apps, &s), vec![Action::Stop { name: "s1/term".into(), why: Ended::Budget { mb: 2048 } }]);
    }

    #[test]
    fn a_stacks_service_is_found_by_the_name_other_tools_take() {
        let project = crate::sandbox::vm::stacks::project_name("chat-a", "shop");
        let service = |name: String, container: String| Row { name, kind: RowKind::Service, memory_mb: 0, cpus: 0.0, used_mb: 0, held_by: HeldBy::Os, container: Some(container) };
        let web = format!("{project}/web");
        let rows = [service(web.clone(), format!("{project}-web-1")), service("blog/web".into(), "blog-web-1".into())];
        for asked in ["shop/web", &web, &format!("{project}-web-1")] {
            assert_eq!(named_in(&rows, "chat-a", asked, &|_| None), web, "{asked}");
        }
        assert_eq!(named_in(&rows, "chat-a", "blog/web", &|_| None), "blog/web", "a row's own name comes first");
        // Another chat's `shop` has another name, and what is not there stays as it was asked.
        assert_eq!(named_in(&rows, "chat-b", "shop/web", &|_| None), "shop/web");
        assert_eq!(named_in(&rows, "chat-a", "shop/none", &|_| None), "shop/none");
        // A lone container, by the name it was given (seen live: `alone` found no row).
        let rows = [service("ducky-chat-a-mail-1".into(), "ducky-chat-a-mail-1".into())];
        let given = |container: &str| (container == "ducky-chat-a-mail-1").then(|| "mail".to_string());
        assert_eq!(named_in(&rows, "chat-a", "mail", &given), "ducky-chat-a-mail-1");
        assert_eq!(named_in(&rows, "chat-a", "post", &given), "post");
    }

    #[test]
    fn a_sleeping_engine_is_never_counted_or_stopped() {
        let rows = [row("db", Kind::Container)];
        let s = pc(16, Some(8), CapsLevel::Watched);
        // The machine sleeps: the look has no containers, however long it lasts.
        assert!(ticks(&mut Watchdog::default(), 10, &look(false, &[]), &rows, &s).is_empty());
        // No running VM: limits on a container are refused with a sentence, nothing started.
        let host = limits_host("sleeping-chat");
        assert!(host.podman(&["--ducky-no-such-flag".into()]).is_err());
        assert!(host.cgroup("-not-a-container").is_err());
    }

    /// The tests that write the kept settings run one at a time.
    static KEPT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn a_saved_budget_is_kept_at_once_and_a_refused_one_changes_nothing() {
        let _one = KEPT.lock().await;
        let dir = std::env::temp_dir().join(format!("ducky-budget-{}-{}", std::process::id(), crate::sandbox::paths::now() as u64));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let patch = serde_json::json!({"sandbox_memory_budget_gb": 7, "sandbox_cpu_budget": 7});
        let saved = settings::set_budget(&api, &patch).await.unwrap();
        assert!(saved.get("error").is_none(), "{saved}");
        // No restart, no second call: what `sandbox_limits` and the watchdog read is the saved row.
        assert_eq!(now().settings.containers, Setting { memory_gb: 7.0, cores: 7 });
        let refused = settings::set_budget(&api, &serde_json::json!({"sandbox_cpu_budget": 65})).await.unwrap();
        assert!(refused.get("error").is_some(), "{refused}");
        assert_eq!(now().settings.containers, Setting { memory_gb: 7.0, cores: 7 }, "a refused patch changes nothing that is kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_saved_page_counts_at_once_and_moves_the_generation() {
        use crate::sandbox::vm::idle;
        let _one = KEPT.lock().await;
        let dir = std::env::temp_dir().join(format!("ducky-page-save-{}-{}", std::process::id(), crate::sandbox::paths::now() as u64));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let held = settings::page(&api).await["generation"].clone();
        let patch = json!({"sandbox_idle_stop_minutes": 30, "sandbox_project_budgets": {"shop": {"memory_gb": 2, "cores": 0}}});
        let saved = settings::save_page(&api, &patch, &held).await;
        assert_eq!((&saved["ok"], &saved["settings"]["sandbox_idle_stop_minutes"]), (&json!(true), &json!(30)), "{saved}");
        assert_ne!(saved["generation"], held);
        assert_eq!(now().settings.projects["shop"], Setting { memory_gb: 2.0, cores: 0 });
        // The other window still holds the old generation.
        assert_eq!(settings::save_page(&api, &json!({"sandbox_idle_stop_minutes": 5}), &held).await["code"], "stale_generation");
        assert_eq!(now().settings.idle_stop, Duration::from_secs(30 * 60));
        idle::apply_setting(idle::IDLE_AFTER);
        apply(SandboxSettings::from_fields(|_| Value::Null));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_save_through_the_settings_tool_changes_the_idle_time() {
        use crate::sandbox::vm::idle;
        let _one = KEPT.lock().await;
        let dir = std::env::temp_dir().join(format!("ducky-idle-save-{}-{}", std::process::id(), crate::sandbox::paths::now() as u64));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        idle::apply_setting(idle::IDLE_AFTER);
        let mut after = serde_json::Map::new();
        after.insert("sandbox_idle_stop_minutes".into(), serde_json::json!(30));
        // The settings tool's own write, not `sandbox_set_budget`.
        crate::tools::panel::settings_schema::save(&api, &after).await.unwrap();
        assert_eq!(idle::setting(), Duration::from_secs(30 * 60), "the saved idle time counts without a restart");
        idle::apply_setting(idle::IDLE_AFTER);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn start_up_puts_the_saved_idle_time_to_work_in_one_place_only() {
        let source = include_str!("resource_control.rs");
        let body = &source[source.find("pub fn connect_monitor(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("apply(saved)"), "the watchdog gets the saved budgets");
        assert!(!body.contains("budget_changed(") && !body.contains("take_effect"), "only `apply_saved_budgets` writes the idle time at start-up, and it leaves a newer one");
    }

    #[test]
    fn concurrent_budget_changes_end_on_one_whole_setting() {
        let _one = KEPT.blocking_lock();
        let threads: Vec<_> = (1..=8u32)
            .map(|n| {
                std::thread::spawn(move || {
                    let mut s = now().settings;
                    s.apps = Setting { memory_gb: f64::from(n), cores: n };
                    apply(s);
                    budgets()
                })
            })
            .collect();
        for t in threads {
            let b = t.join().expect("no poisoned lock");
            assert_eq!(b.apps.memory_mb, u64::from(b.apps.cpus) * 1024, "a budget is never half of one change: {b:?}");
        }
        let last = now().settings.apps;
        assert_eq!(f64::from(last.cores), last.memory_gb);
    }

    static SET: LazyLock<Mutex<Vec<(String, String, i64, f64)>>> = LazyLock::new(Mutex::default);

    fn fake_apps(chat: &str) -> Vec<Row> {
        vec![Row { name: "vite".into(), kind: RowKind::App, memory_mb: 1024, cpus: 1.0, used_mb: 700, held_by: HeldBy::Os, container: None }]
            .into_iter()
            .filter(|_| chat != "empty")
            .collect()
    }

    fn fake_set(chat: &str, name: &str, mb: i64, cpus: f64) -> Option<bool> {
        SET.lock().unwrap().push((chat.into(), name.into(), mb, cpus));
        Some(true)
    }

    fn set_in(chat: &str) -> Vec<(String, i64, f64)> {
        SET.lock().unwrap().iter().filter(|c| c.0 == chat).map(|c| (c.1.clone(), c.2, c.3)).collect()
    }

    const BUDGETS: Budgets = Budgets {
        containers: Budget { memory_mb: 8192, cpus: 8 },
        clusters: Budget { memory_mb: 4096, cpus: 2 },
        apps: Budget { memory_mb: 4096, cpus: 4 },
    };

    #[test]
    fn an_app_rows_new_cap_reaches_the_program_at_once() {
        let host = ChatLimits { chat: "chat-a".into(), apps: fake_apps, set_caps: fake_set };
        let out = limits::sandbox_limits(&host, BUDGETS, CapsLevel::Total, &json!({"name": "vite", "memory_mb": 2048, "cpus": 1.5}));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(set_in("chat-a"), vec![("vite".to_string(), 2048, 1.5)]);
    }

    #[test]
    fn shrinking_below_use_is_refused_and_reaches_nothing() {
        let host = ChatLimits { chat: "chat-b".into(), apps: fake_apps, set_caps: fake_set };
        let out = limits::change(&host, BUDGETS, CapsLevel::Total, "vite", 512, 0.0, false);
        assert_eq!(out["code"], "below_use", "{out}");
        assert!(set_in("chat-b").is_empty());
        // Above the apps budget: refused too.
        assert_eq!(limits::change(&host, BUDGETS, CapsLevel::Total, "vite", 8192, 0.0, false)["code"], "over_budget");
        assert!(set_in("chat-b").is_empty());
        // Forced: it reaches the program.
        assert_eq!(limits::change(&host, BUDGETS, CapsLevel::Total, "vite", 512, 0.0, true)["ok"], true);
        assert_eq!(set_in("chat-b"), vec![("vite".to_string(), 512, 1.0)]);
    }

    #[test]
    fn a_stopped_app_or_an_unknown_row_is_not_kept_silently() {
        let gone = ChatLimits { chat: "chat-c".into(), apps: fake_apps, set_caps: |_, _, _, _| None };
        assert_eq!(gone.keep("vite", 1024, 1.0), Err("vite is no longer running.".into()));
        let none = ChatLimits { chat: "empty".into(), apps: fake_apps, set_caps: fake_set };
        assert!(none.keep("db", 1024, 1.0).unwrap_err().starts_with("not_found:"));
    }

    #[test]
    fn a_stop_counts_once_under_its_own_kind() {
        let said = |why: Ended| watchdog::sentence(&why);
        assert_eq!(cap_kind(&row("db", Kind::Container), &said(Ended::Cap { mb: 512 })), Some("container"));
        assert_eq!(cap_kind(&row("s1/vite", Kind::App), &said(Ended::Cap { mb: 512 })), Some("app"));
        assert_eq!(cap_kind(&row("s1/vite", Kind::App), &said(Ended::Budget { mb: 2048 })), Some("budget"));
        assert_eq!(cap_kind(&row("s1/loop", Kind::Terminal), &watchdog::socket_notice("loop", 2000)), None);
    }

    fn service(name: &str) -> Service {
        Service {
            owner: "chat-1".into(),
            project: "shop".into(),
            service: name.into(),
            row: format!("shop/{name}"),
            running: true,
            up_secs: 90,
            revision: "abc123".into(),
            image: "postgres:16".into(),
            memory_mb: 1024,
            cpus: 1.0,
            config: vec![("POSTGRES_PASSWORD".into(), "hunter2".into())],
            ports: vec![5432],
            seq: 7,
            ..Service::default()
        }
    }

    /// One look at `t`: (service, saved snapshot) for every save it made.
    fn pass_at(b: &mut Baselines, services: &[Service], used: &[(&str, u64)], t: Instant) -> Vec<(String, changes::Snapshot)> {
        let mut saved = Vec::new();
        let snap = Snapshot { rows: used.iter().map(|(n, mb)| Used { name: (*n).into(), memory_mb: *mb, cpu_percent: 12.5, ..Used::default() }).collect(), ..Snapshot::default() };
        b.pass(services, &snap, t, "2026-12-13T12:00:00Z", &mut |_, _, s, snap| saved.push((s.to_string(), snap)));
        saved
    }

    #[test]
    fn a_healthy_service_gets_a_baseline() {
        let t0 = Instant::now();
        let mut settling = service("cache");
        settling.up_secs = 30;
        let mut checked = service("api");
        (checked.up_secs, checked.healthy) = (5, Some(true));
        let unmeasured = service("worker");
        let all = [service("db"), settling, checked, unmeasured];
        let saved = pass_at(&mut Baselines::default(), &all, &[("shop/db", 300), ("shop/cache", 50), ("shop/api", 80)], t0);
        // db: no check, up 90 s; api: its check says healthy. cache is still settling; worker wasn't measured.
        assert_eq!(saved.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(), ["db", "api"]);
        let db = &saved[0].1;
        assert_eq!((db.revision.as_str(), db.spec.image.as_str(), db.spec.memory_mb, db.spec.cpus), ("abc123", "postgres:16", 1024, 1.0));
        assert_eq!((db.ports.clone(), db.health.as_str(), db.memory_used_mb, db.cpu_pct, db.seq), (vec![5432], "ok", 300, 12.5, 7));
        assert_eq!(db.at, "2026-12-13T12:00:00Z");
        // Config is kept as hashes only.
        assert_eq!(db.config, changes::fingerprints(&[("POSTGRES_PASSWORD", "hunter2")]));
        assert!(!serde_json::to_string(db).unwrap().contains("hunter2"));
    }

    #[test]
    fn a_failing_service_never_overwrites_its_baseline() {
        let (t0, mut b) = (Instant::now(), Baselines::default());
        let used = [("shop/db", 300)];
        assert_eq!(pass_at(&mut b, &[service("db")], &used, t0).len(), 1);
        let later = t0 + Duration::from_secs(300);
        let mut failing = service("db");
        failing.healthy = Some(false);
        let mut restarting = service("db");
        restarting.restarting = true;
        let mut stopped = service("db");
        stopped.running = false;
        for s in [failing, restarting, stopped] {
            assert!(pass_at(&mut b, &[s], &used, later).is_empty());
        }
        // Back to health: saved again.
        assert_eq!(pass_at(&mut b, &[service("db")], &used, later).len(), 1);
    }

    #[test]
    fn baselines_are_saved_at_most_once_a_minute() {
        let (t0, mut b) = (Instant::now(), Baselines::default());
        let (all, used) = ([service("db")], [("shop/db", 300)]);
        let at = |secs| pass_at(&mut Baselines::default(), &all, &used, t0 + Duration::from_secs(secs)).len();
        assert_eq!(at(0), 1, "a fresh store saves at once");
        let counts: Vec<usize> = [0, 5, 30, 59, 60, 61, 119, 120].into_iter().map(|s| pass_at(&mut b, &all, &used, t0 + Duration::from_secs(s)).len()).collect();
        assert_eq!(counts, [1, 0, 0, 0, 1, 0, 0, 1]);
        // A service that left is forgotten: back, it saves at once.
        assert!(pass_at(&mut b, &[], &used, t0 + Duration::from_secs(121)).is_empty());
        assert_eq!(pass_at(&mut b, &all, &used, t0 + Duration::from_secs(122)).len(), 1);
    }

    #[test]
    fn the_default_sources_are_all_real() {
        let d = DEFAULT_SOURCES;
        let podman: fn(&[String]) -> Result<(), String> = crate::sandbox::vm::podman_quiet_named;
        let cgroup: fn(&str) -> Result<(String, String), String> = crate::sandbox::vm::cgroup_caps;
        assert_eq!(d.podman as usize, podman as usize);
        assert_eq!(d.cgroup as usize, cgroup as usize);
        assert_eq!(d.watched as usize, (live_watched as fn() -> Vec<Watched>) as usize);
        assert_eq!(d.limit_rows as usize, (live_limit_rows as fn(&str) -> Vec<Row>) as usize);
        assert_eq!(d.keep as usize, (keep_cap as fn(&str, &str, u64, f64) -> Result<(), String>) as usize);
        assert_eq!(d.services as usize, (live_services as fn() -> Vec<Service>) as usize);
        // Nothing calls connect_sources in tests: the monitor reads the default.
        assert_eq!(sources().watched as usize, d.watched as usize);
        // Each reads the shared inventory (source check: no stub left).
        let src = include_str!("resource_control.rs");
        // (Split so these literals don't match themselves.)
        for read in ["watched()", "limit_rows(chat)", "services()"] {
            assert!(src.contains(&["super::inventory::", read].concat()), "{read}");
        }
        assert!(!["rows", "keep", "podman"].iter().any(|stub| src.contains(&["fn no_", stub].concat())));
        // A cold cache: no rows of that chat (another test's services may be in it now), nothing
        // probed; a cap for a row it doesn't know is refused.
        assert!((d.services)().iter().all(|s| s.owner != "cold-chat") && (d.limit_rows)("cold-chat").is_empty());
        assert!((d.keep)("cold-chat", "db", 512, 1.0).unwrap_err().starts_with("not_found:"));
    }

    #[test]
    fn a_service_row_carries_its_cap() {
        store_cap("svc-c1", "shop/web", Some("ducky-c1-web"), 512, 0.5);
        let s = Service { owner: "svc-c1".into(), project: "shop".into(), service: "web".into(), row: "ducky-c1-web".into(), running: true, up_secs: 90, ..Service::default() };
        let s = with_service_cap(s, kept);
        assert_eq!((s.memory_mb, s.cpus), (512, 0.5));
        // Its baseline saves the real cap.
        let saved = pass_at(&mut Baselines::default(), &[s], &[("ducky-c1-web", 200)], Instant::now());
        assert_eq!((saved[0].1.spec.memory_mb, saved[0].1.spec.cpus), (512, 0.5));
        // Found by its project/service name too; another chat's cap never applies.
        store_cap("svc-c1", "shop/api", None, 256, 1.0);
        let api = Service { owner: "svc-c1".into(), project: "shop".into(), service: "api".into(), row: "ducky-c1-api".into(), ..Service::default() };
        assert_eq!(with_service_cap(api.clone(), kept).memory_mb, 256);
        assert_eq!(with_service_cap(Service { owner: "svc-c2".into(), ..api }, kept).memory_mb, 0);
    }

    fn group(chat: &str, name: &str, containers: &[&str]) -> Watched {
        Watched {
            target: Target { name: name.into(), kind: "stack".into(), sandbox: chat.into(), measure: Measure::Containers(containers.iter().map(|c| c.to_string()).collect()), limit_mb: None },
            kind: Kind::Container,
            cpus: None,
            held_by_os: false,
        }
    }

    #[test]
    fn a_watched_row_carries_its_limit_and_holder() {
        store_cap("w-c1", "shop/web", Some("ducky-c1-web"), 512, 1.0);
        let web = with_limit(group("w-c1", "shop", &["ducky-c1-web"]), CapsLevel::Total, kept);
        assert_eq!((web.target.limit_mb, web.cpus, web.held_by_os), (Some(512), Some(1.0), true));
        // `each` holds every cap in the OS too; `watched` leaves them to Ducky.
        assert!(with_limit(group("w-c1", "shop", &["ducky-c1-web"]), CapsLevel::Each, kept).held_by_os);
        assert!(!with_limit(group("w-c1", "shop", &["ducky-c1-web"]), CapsLevel::Watched, kept).held_by_os);
        // A stack: the sum when each container has one, else no limit.
        store_cap("w-c1", "shop/db", Some("ducky-c1-db"), 256, 0.5);
        let both = with_limit(group("w-c1", "shop", &["ducky-c1-web", "ducky-c1-db"]), CapsLevel::Total, kept);
        assert_eq!((both.target.limit_mb, both.cpus), (Some(768), Some(1.5)));
        assert_eq!(with_limit(group("w-c1", "shop", &["ducky-c1-web", "ducky-c1-x"]), CapsLevel::Total, kept).target.limit_mb, None);
        // A terminal is a process tree, held by Ducky.
        let t = terminal_row("w-c1", "abc", 4242);
        assert_eq!((t.kind, &t.target.measure, t.target.name.as_str(), t.held_by_os), (Kind::Terminal, &Measure::Tree(4242), "w-c1/terminal-abc", false));
        // A limits row: kept cap first, else its cgroup, else its budget; use from the meter.
        let cached = |name: &str, container: &str| Row { name: name.into(), kind: RowKind::Service, memory_mb: 0, cpus: 0.0, used_mb: 0, held_by: HeldBy::Ducky, container: Some(container.into()) };
        let cgroup = |c: &str| if c == "ducky-c1-db2" { (Some(300), Some(0.75)) } else { (None, None) };
        let usage = |n: &str| if n == "ducky-c1-web" { (5.0, 120) } else { (0.0, 0) };
        let r = with_caps(cached("shop/web", "ducky-c1-web"), "w-c1", CapsLevel::Each, BUDGETS, kept, cgroup, usage);
        assert_eq!((r.memory_mb, r.cpus, r.used_mb, r.held_by), (512, 1.0, 120, HeldBy::Os));
        let r = with_caps(cached("shop/db2", "ducky-c1-db2"), "w-c1", CapsLevel::Watched, BUDGETS, kept, cgroup, usage);
        assert_eq!((r.memory_mb, r.cpus, r.held_by), (300, 0.75, HeldBy::Ducky));
        let r = with_caps(cached("shop/new", "ducky-c1-new"), "w-c1", CapsLevel::Total, BUDGETS, kept, cgroup, usage);
        assert_eq!((r.memory_mb, r.cpus), (8192, 8.0), "no cap of its own: the containers budget");
    }

    #[test]
    fn current_reads_the_same_snapshot_the_monitor_saves() {
        let all = [service("db"), service("api")];
        let saved = pass_at(&mut Baselines::default(), &all, &[("shop/db", 300)], Instant::now());
        let usage = |row: &str| if row == "shop/db" { (12.5, 300) } else { (0.0, 0) };
        let (owner, now) = current_in(&all, "shop", "db", usage, "2026-12-13T12:00:00Z").expect("a known service");
        assert_eq!(owner, "chat-1");
        assert_eq!(serde_json::to_value(&now).unwrap(), serde_json::to_value(&saved[0].1).unwrap());
        // A restarting service reads as such, with the same spec.
        let mut restarting = service("db");
        restarting.restarting = true;
        let (_, now) = current_in(&[restarting], "shop", "db", usage, "t").unwrap();
        assert_eq!((now.health.as_str(), now.spec.memory_mb), ("restarting", 1024));
    }

    #[test]
    fn an_unknown_service_has_no_current() {
        let all = [service("db")];
        let none = |_: &str| (0.0, 0);
        assert!(current_in(&all, "shop", "nope", none, "t").is_none());
        assert!(current_in(&all, "other", "db", none, "t").is_none());
        assert!(current_in(&[], "shop", "db", none, "t").is_none());
        // No health check: no probe (the panel says inconclusive); another chat: none either.
        assert!(probe_in(&all, "chat-1", "shop", "db", none).is_none());
        let mut checked = service("db");
        checked.healthy = Some(false);
        let probe = probe_in(std::slice::from_ref(&checked), "chat-1", "shop", "db", none).unwrap();
        assert_eq!((probe.workload.as_str(), probe.ok), ("shop/db", false));
        assert!(probe_in(&[checked], "chat-2", "shop", "db", none).is_none());
    }

    #[test]
    fn a_cap_that_does_not_fit_is_refused() {
        let spec = |memory_mb, cpus| changes::Spec { image: "postgres:16".into(), memory_mb, cpus };
        assert_eq!(fits_in(BUDGETS, &spec(512, 1.0)), Ok(()));
        assert_eq!(fits_in(BUDGETS, &spec(8192, 8.0)), Ok(()), "the whole budget fits");
        assert!(fits_in(BUDGETS, &spec(9000, 1.0)).unwrap_err().starts_with("over_budget:"));
        assert!(fits_in(BUDGETS, &spec(512, 9.0)).unwrap_err().starts_with("over_budget:"));
        assert!(fits_in(BUDGETS, &spec(32, 1.0)).unwrap_err().starts_with("bad_argument:"));
        // Nothing connected: a cap write is refused by the limits service, not run.
        let refused = write_now("chat-none", "shop", "db", "cap", &spec(512, 1.0)).unwrap_err();
        assert!(refused.starts_with("not_found:"), "{refused}");
        assert!(write_now("chat-none", "shop", "db", "env", &spec(512, 1.0)).unwrap_err().starts_with("bad_argument:"));
    }

    fn echo_budget(_: &[Target], _: bool, budget: Option<Budget>) -> Snapshot {
        let budget = budget.map(|b| VmBudget { memory_mb: b.memory_mb, cpus: b.cpus });
        Snapshot { vm: Some(Vm { memory_mb: 0, cpu_percent: 0.0, budget, label: String::new() }), ..Snapshot::default() }
    }

    #[test]
    fn the_snapshot_passes_its_budget_on() {
        let b = Mutex::default();
        let mut save = |_: &str, _: &str, _: &str, _: changes::Snapshot| panic!("no services: nothing saved");
        let given = Some(Budget { memory_mb: 4096, cpus: 4 });
        let snap = sample(echo_budget, &[], false, given, &[], &b, Instant::now(), &mut save);
        assert_eq!(snap.vm.and_then(|vm| vm.budget), Some(VmBudget { memory_mb: 4096, cpus: 4 }));
        let snap = sample(echo_budget, &[], false, None, &[], &b, Instant::now(), &mut save);
        assert_eq!(snap.vm.and_then(|vm| vm.budget), None);
    }
}
