//! Live memory, CPU, network and disk per row, sandbox, VM and PC (S8.24).
//!
//! No timer of its own: the tab, a tool or the watchdog (S8.31) asks. A snapshot is reused
//! for four seconds. CPU % is the change since the previous snapshot (what `proc::sample`
//! does, without its sleep). Containers come from ONE `podman stats` for all of them, only
//! while the machine is already `Ready`; measuring never starts it. The watchdog asks
//! without containers.
//!
//! Network and disk ([`Io`]) are counters in that same `podman stats` answer, turned into
//! bytes a second like the CPU. A walled program has none: the process table doesn't carry
//! them, so its figures are `None` ("not known"), never 0.
//!
//! History: the last 120 fresh snapshots in memory (ten minutes at 5 s), and (S8.33) one
//! point a minute per row, sandbox, `vm` and `budget` for 24 hours while anything sandboxed
//! runs; older points stay for 7 days as the highest of each ten minutes. [`meter`] saves
//! them ([`Log`]), so they are back after a restart. The watchdog's [`Meter::tick`] measures
//! containers once a minute, the only cost while nobody watches.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::proc::{self, Table};

use super::stats_tool::{Cell as Saved, Line, Log};
use super::vm::pod_stats::{self, Sample};
use super::vm::Budget;

pub const REUSE: Duration = Duration::from_secs(4);
pub const HISTORY: usize = 120;
pub const MINUTE: Duration = Duration::from_secs(60);
pub const DAY: Duration = Duration::from_secs(24 * 3600);
pub const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);
/// A point older than a day stands for this long.
pub const COARSE_MS: u64 = 600_000;
/// Marks kept; the oldest go first.
const MARKS: usize = 2000;
const MB: u64 = 1024 * 1024;

/// What a row is made of.
#[derive(Clone, Debug, PartialEq)]
pub enum Measure {
    /// An app, background run or sandbox terminal: this process and everything it started.
    Tree(i64),
    /// Container names: a stack is all its services, a cluster its node container.
    Containers(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub name: String,
    /// `app`, `run`, `terminal`, `container`, `stack` or `cluster`.
    pub kind: String,
    pub sandbox: String,
    pub measure: Measure,
    /// The row's cap, when it has one.
    pub limit_mb: Option<u64>,
}

/// Where the numbers come from (the PC, or a fixture in tests).
pub trait Source {
    fn table(&self) -> Table;
    /// Total and available bytes.
    fn memory(&self) -> (u64, u64);
    fn machine_ready(&self) -> bool;
    fn podman_stats(&self) -> Option<String>;
    /// The VM's host process names, and its label.
    fn vm_processes(&self) -> (&'static [&'static str], &'static str);
    /// What ended on its memory cap since Ducky started.
    fn memory_kills(&self) -> Vec<Mark> {
        Vec::new()
    }
}

/// The real PC.
pub struct Live;

impl Source for Live {
    fn table(&self) -> Table {
        proc::table()
    }
    fn memory(&self) -> (u64, u64) {
        proc::memory()
    }
    fn machine_ready(&self) -> bool {
        pod_stats::machine_ready()
    }
    fn podman_stats(&self) -> Option<String> {
        pod_stats::read()
    }
    fn vm_processes(&self) -> (&'static [&'static str], &'static str) {
        pod_stats::vm_processes(super::vm::engine::Os::current())
    }
    fn memory_kills(&self) -> Vec<Mark> {
        super::events::store()
            .agent_events()
            .into_iter()
            .filter(|e| killed_by_memory(&e.kind, &e.message))
            .map(|e| Mark { at_ms: e.at_ms, sandbox: e.owner_chat, name: e.name, what: KILLED.into() })
            .collect()
    }
}

/// The watchdog's stop, or an end the engine confirmed as out of memory.
fn killed_by_memory(kind: &str, message: &str) -> bool {
    kind == "stopped_memory" || message.contains("stopped by its memory cap") || message.contains("(out of memory)")
}

/// Network and disk: bytes so far (Podman's counters) or bytes a second. `None`: not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Io {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_out: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_write: Option<u64>,
}

impl Io {
    fn each(self, other: Io, f: impl Fn(Option<u64>, Option<u64>) -> Option<u64>) -> Io {
        Io {
            net_in: f(self.net_in, other.net_in),
            net_out: f(self.net_out, other.net_out),
            disk_read: f(self.disk_read, other.disk_read),
            disk_write: f(self.disk_write, other.disk_write),
        }
    }

    /// The sum of what is known; a figure neither knows stays unknown.
    #[must_use]
    pub fn plus(self, other: Io) -> Io {
        self.each(other, |a, b| if a.is_none() && b.is_none() { None } else { Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))) })
    }

    #[must_use]
    pub fn highest(self, other: Io) -> Io {
        self.each(other, Ord::max)
    }

    /// Counters `self` after `old`, `span` apart, as bytes a second. A counter that fell
    /// belongs to a restarted container: it began again at 0.
    fn rate_since(self, old: Io, span: Duration) -> Io {
        let secs = span.as_secs_f64().max(1e-3);
        self.each(old, |now, old| {
            let (now, old) = (now?, old?);
            Some((if now >= old { now - old } else { now } as f64 / secs).round() as u64)
        })
    }
}

/// The counters of one line of `podman stats --format '{{json .}}'`.
#[derive(Deserialize)]
struct Counted {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Network", default)]
    network: Option<HashMap<String, Nic>>,
    #[serde(rename = "BlockInput", default)]
    read: Option<u64>,
    #[serde(rename = "BlockOutput", default)]
    write: Option<u64>,
}

#[derive(Deserialize)]
struct Nic {
    #[serde(rename = "RxBytes", default)]
    rx: u64,
    #[serde(rename = "TxBytes", default)]
    tx: u64,
}

/// Each container's network and disk counters, from the text [`pod_stats::parse`] reads too.
// ponytail: containers of one pod share a network, and each reports all of it: a pod's
// network sum is too high. Needs the pod's infra id in the inventory to count it once.
fn counters(text: &str) -> Vec<(String, Io)> {
    let text = text.trim();
    let read: Vec<Counted> = if text.starts_with('[') {
        serde_json::from_str(text).unwrap_or_default()
    } else {
        text.lines().filter_map(|line| serde_json::from_str(line.trim()).ok()).collect()
    };
    read.into_iter()
        .map(|c| {
            let nics = c.network.filter(|n| !n.is_empty());
            let io = Io {
                net_in: nics.as_ref().map(|n| n.values().map(|x| x.rx).sum()),
                net_out: nics.as_ref().map(|n| n.values().map(|x| x.tx).sum()),
                disk_read: c.read,
                disk_write: c.write,
            };
            (c.name, io)
        })
        .collect()
}

pub const STARTED: &str = "start";
pub const RESTARTED: &str = "restart";
pub const STOPPED: &str = "stop";
pub const KILLED: &str = "killed";

/// Something that happened to a container, for the chart's line. A stop is stamped with the
/// last look that still saw it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub at_ms: u64,
    pub sandbox: String,
    pub name: String,
    /// [`STARTED`], [`RESTARTED`], [`STOPPED`] or [`KILLED`] (by its memory cap).
    pub what: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Row {
    pub name: String,
    pub kind: String,
    pub sandbox: String,
    pub cpu_percent: f64,
    pub memory_mb: u64,
    pub limit_mb: Option<u64>,
    /// Highest `memory_mb` this meter has seen for the row.
    pub peak_mb: u64,
    pub pids: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Sums {
    pub cpu_percent: f64,
    pub memory_mb: u64,
    pub pids: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct VmBudget {
    pub memory_mb: u64,
    pub cpus: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Vm {
    pub memory_mb: u64,
    pub cpu_percent: f64,
    pub budget: Option<VmBudget>,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Pc {
    pub total_mb: u64,
    pub free_mb: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Snapshot {
    pub at_ms: u64,
    /// Whether containers were measured (false: container rows are left out).
    pub containers: bool,
    pub rows: Vec<Row>,
    pub sandboxes: BTreeMap<String, Sums>,
    pub vm: Option<Vm>,
    pub pc: Pc,
    /// Each measured container's own `(cpu_percent, memory_mb)` by container name, for the
    /// tab's per-row charts ([`Meter::history`]). Never sent: a caller sees only its rows.
    #[serde(skip)]
    pub parts: BTreeMap<String, (f64, u64)>,
    /// Network and disk of `rows`, in their order. Never sent as it is, like `parts`.
    #[serde(skip)]
    pub row_io: Vec<Io>,
    /// Network and disk by row, sandbox and container name.
    #[serde(skip)]
    pub io: BTreeMap<String, Io>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Point {
    pub at_ms: u64,
    pub cpu_percent: f64,
    pub memory_mb: u64,
    /// Bytes a second.
    #[serde(flatten)]
    pub io: Io,
}

impl Point {
    /// Both as one point, each figure its highest: a peak survives.
    #[must_use]
    pub fn highest(&self, other: &Point) -> Point {
        Point {
            at_ms: self.at_ms,
            cpu_percent: self.cpu_percent.max(other.cpu_percent),
            memory_mb: self.memory_mb.max(other.memory_mb),
            io: self.io.highest(other.io),
        }
    }
}

/// How far back a chart or `sandbox_stats` looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    /// The 5 s ring.
    TenMinutes,
    /// Minute points.
    Hour,
    Day,
    /// Minute points of the last day, ten-minute ones before it.
    Week,
}

impl Range {
    pub fn parse(word: &str) -> Option<Range> {
        match word {
            "10m" => Some(Range::TenMinutes),
            "1h" => Some(Range::Hour),
            "24h" => Some(Range::Day),
            "7d" => Some(Range::Week),
            _ => None,
        }
    }
    pub fn word(self) -> &'static str {
        match self {
            Range::TenMinutes => "10m",
            Range::Hour => "1h",
            Range::Day => "24h",
            Range::Week => "7d",
        }
    }
    pub fn span(self) -> Duration {
        match self {
            Range::TenMinutes => Duration::from_secs(600),
            Range::Hour => Duration::from_secs(3600),
            Range::Day => DAY,
            Range::Week => WEEK,
        }
    }
}

#[derive(Default)]
struct State {
    /// Minute points by row, sandbox, `vm` and `budget`.
    minutes: HashMap<String, VecDeque<(Instant, Point)>>,
    /// This run's points older than a day, the highest of each ten minutes.
    older: HashMap<String, VecDeque<(Instant, Point)>>,
    /// Points of earlier runs, by the clock: an `Instant` can't name a time before a restart.
    restored: HashMap<String, Vec<Point>>,
    /// Each key's sandbox (a sandbox is its own). Names no target ever had are in no file.
    owners: HashMap<String, String>,
    marks: Vec<Mark>,
    /// Containers of the last look that measured them, and when.
    seen: Option<(u64, BTreeSet<String>)>,
    kills_at: Option<Instant>,
    /// Sandboxes cleared this run, and when: their kills don't come back.
    cleared: HashMap<String, u64>,
    log: Option<Log>,
    logged_at: Option<Instant>,
    /// Not in the file yet.
    unsaved: BTreeMap<String, Point>,
    unsaved_marks: Vec<Mark>,
    counted: HashMap<String, (Instant, Io)>,
    /// When containers were last measured.
    containers_at: Option<Instant>,
    procs: Option<(Instant, Table)>,
    nanos: HashMap<String, (Instant, u64)>,
    last: Option<(Instant, Snapshot)>,
    history: VecDeque<Snapshot>,
    peaks: HashMap<String, u64>,
}

#[derive(Default)]
pub struct Meter {
    state: Mutex<State>,
}

/// The one meter this Ducky keeps; the first call reads the saved history (blocks).
pub fn meter() -> &'static Meter {
    static METER: OnceLock<Meter> = OnceLock::new();
    METER.get_or_init(|| if cfg!(test) { Meter::default() } else { Meter::with_log(crate::app_data_dir().join(super::stats_tool::FILE)) })
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Each process's CPU % since `prev` (100 = one full core); new processes have none yet.
fn proc_cpu(prev: Option<&(Instant, Table)>, table: &Table, now: Instant) -> HashMap<i64, f64> {
    let Some((then, old)) = prev else { return HashMap::new() };
    let span = now.duration_since(*then).as_secs_f64().max(1e-3);
    table
        .iter()
        .filter_map(|(pid, p)| {
            // The same process, not a new one that got its pid.
            let o = old.get(pid).filter(|o| (o.started - p.started).abs() < 1.5)?;
            Some((*pid, (p.cpu_s - o.cpu_s).max(0.0) / span * 100.0))
        })
        .collect()
}

impl Meter {
    /// A meter that saves its history in `path` and starts with what is there.
    pub fn with_log(path: PathBuf) -> Meter {
        let (log, lines) = Log::open(path, now_ms());
        let mut s = State { log: Some(log), ..State::default() };
        for line in lines {
            for (owner, rows) in line.rows {
                for (key, cell) in rows {
                    if !owner.is_empty() {
                        s.owners.insert(key.clone(), owner.clone());
                    }
                    s.restored.entry(key).or_default().push(cell.point(line.at));
                }
            }
            s.marks.extend(line.marks);
        }
        Meter { state: Mutex::new(s) }
    }

    /// The numbers now, or the last snapshot when it is under four seconds old (and has
    /// containers, if asked for them).
    pub fn snapshot(
        &self,
        src: &dyn Source,
        targets: &[Target],
        budget: Option<Budget>,
        with_containers: bool,
        now: Instant,
    ) -> Snapshot {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, snap)) = &s.last {
            if now.duration_since(*at) < REUSE && (snap.containers || !with_containers) {
                return snap.clone();
            }
        }
        let table = src.table();
        let cpu = proc_cpu(s.procs.as_ref(), &table, now);
        let measured = with_containers && src.machine_ready();
        // None: not asked, or Podman didn't answer (which says nothing about what runs).
        let answer = if measured { src.podman_stats() } else { None };
        let text = answer.as_deref().unwrap_or_default();
        let samples: HashMap<String, Sample> = pod_stats::parse(text).into_iter().map(|c| (c.name.clone(), c)).collect();
        let mut io: BTreeMap<String, Io> = BTreeMap::new();
        for (name, total) in counters(text) {
            let rate = s.counted.get(&name).map_or(Io::default(), |(then, old)| total.rate_since(*old, now.duration_since(*then)));
            s.counted.insert(name.clone(), (now, total));
            io.insert(name, rate);
        }
        let mut container_cpu = HashMap::new();
        let mut restarted: Vec<String> = Vec::new();
        for (name, c) in &samples {
            if let Some((then, old)) = s.nanos.get(name) {
                if c.cpu_nano < *old {
                    restarted.push(name.clone());
                }
                let span = now.duration_since(*then).as_nanos().max(1) as f64;
                container_cpu.insert(name.clone(), c.cpu_nano.saturating_sub(*old) as f64 / span * 100.0);
            }
            s.nanos.insert(name.clone(), (now, c.cpu_nano));
        }

        for t in targets {
            s.owners.insert(t.sandbox.clone(), t.sandbox.clone());
            s.owners.insert(t.name.clone(), t.sandbox.clone());
            if let Measure::Containers(names) = &t.measure {
                s.owners.extend(names.iter().map(|n| (n.clone(), t.sandbox.clone())));
            }
        }

        let mut rows = Vec::new();
        let mut row_io = Vec::new();
        for t in targets {
            let (cpu_percent, bytes, pids) = match &t.measure {
                Measure::Tree(root) => {
                    let tree = proc::tree(&table, *root);
                    // ponytail: working set, as the health report and S1.10 count it.
                    let bytes = tree.iter().map(|pid| table[pid].rss).sum::<u64>();
                    (tree.iter().filter_map(|pid| cpu.get(pid)).sum::<f64>(), bytes, tree.len() as u64)
                }
                Measure::Containers(_) if !measured => continue,
                Measure::Containers(names) => names.iter().filter_map(|n| samples.get(n)).fold((0.0, 0, 0), |a, c| {
                    (a.0 + container_cpu.get(&c.name).copied().unwrap_or(0.0), a.1 + c.mem, a.2 + c.pids)
                }),
            };
            row_io.push(match &t.measure {
                Measure::Tree(_) => Io::default(),
                Measure::Containers(names) => names.iter().filter_map(|n| io.get(n)).fold(Io::default(), |a, b| a.plus(*b)),
            });
            let memory_mb = bytes / MB;
            let peak = s.peaks.entry(t.name.clone()).or_default();
            *peak = (*peak).max(memory_mb);
            rows.push(Row {
                name: t.name.clone(),
                kind: t.kind.clone(),
                sandbox: t.sandbox.clone(),
                cpu_percent: round1(cpu_percent),
                memory_mb,
                limit_mb: t.limit_mb,
                peak_mb: *peak,
                pids,
            });
        }

        let mut sandboxes: BTreeMap<String, Sums> = BTreeMap::new();
        let mut sandbox_io: BTreeMap<String, Io> = BTreeMap::new();
        for (r, one) in rows.iter().zip(&row_io) {
            let all = sandbox_io.entry(r.sandbox.clone()).or_default();
            *all = all.plus(*one);
            let sum = sandboxes.entry(r.sandbox.clone()).or_default();
            sum.cpu_percent = round1(sum.cpu_percent + r.cpu_percent);
            sum.memory_mb += r.memory_mb;
            sum.pids += r.pids;
        }

        // A row's name wins over a container's or a sandbox's, as in `history`.
        io.extend(sandbox_io);
        io.extend(rows.iter().zip(&row_io).map(|(r, one)| (r.name.clone(), *one)));

        let (names, label) = src.vm_processes();
        crate::api::usage_events::sandbox_seen(names, measured.then_some(samples.len()));
        let vm_pids: Vec<i64> = table
            .values()
            .filter(|p| names.iter().any(|n| p.name.trim_end_matches(".exe").eq_ignore_ascii_case(n)))
            .map(|p| p.pid)
            .collect();
        let vm = (!vm_pids.is_empty()).then(|| Vm {
            memory_mb: vm_pids.iter().map(|pid| table[pid].rss).sum::<u64>() / MB,
            cpu_percent: round1(vm_pids.iter().filter_map(|pid| cpu.get(pid)).sum()),
            budget: budget.map(|b| VmBudget { memory_mb: b.memory_mb, cpus: b.cpus }),
            label: label.into(),
        });

        let parts = samples.iter().map(|(n, c)| (n.clone(), (round1(container_cpu.get(n).copied().unwrap_or(0.0)), c.mem / MB))).collect();
        let (total, free) = src.memory();
        let snap = Snapshot {
            at_ms: now_ms(),
            containers: measured,
            rows,
            sandboxes,
            vm,
            pc: Pc { total_mb: total / MB, free_mb: free / MB },
            parts,
            row_io,
            io,
        };
        s.procs = Some((now, table));
        if answer.is_some() {
            s.mark_changes(&snap, restarted);
        }
        if s.kills_at.is_none_or(|at| now.duration_since(at) >= MINUTE) {
            s.kills_at = Some(now);
            s.note_kills(src.memory_kills());
        }
        if measured {
            s.containers_at = Some(now);
        }
        s.keep_minutes(&snap, budget, now);
        s.last = Some((now, snap.clone()));
        s.history.push_back(snap.clone());
        while s.history.len() > HISTORY {
            s.history.pop_front();
        }
        snap
    }

    /// The watchdog's tick: processes every time, containers once a minute (only while the
    /// machine is `Ready`).
    pub fn tick(&self, src: &dyn Source, targets: &[Target], budget: Option<Budget>, now: Instant) -> Snapshot {
        let due = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.containers_at.is_none_or(|at| now.duration_since(at) >= MINUTE)
        };
        self.snapshot(src, targets, budget, due, now)
    }

    /// `name`'s points over `range`, oldest first: the ring for ten minutes, else the minute
    /// points.
    pub fn history_range(&self, name: &str, range: Range, now: Instant) -> Vec<Point> {
        if range == Range::TenMinutes {
            return self.history(name);
        }
        let (span, wall) = (range.span(), now_ms());
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let earlier = s.restored.get(name).into_iter().flatten().filter(|p| wall.saturating_sub(p.at_ms) < span.as_millis() as u64);
        // `older` begins where a day ends.
        let older = s.older.get(name).filter(|_| range == Range::Week);
        let recent = older.into_iter().flatten().chain(s.minutes.get(name).into_iter().flatten()).filter(|(at, _)| now.duration_since(*at) < span);
        earlier.chain(recent.map(|(_, point)| point)).cloned().collect()
    }

    /// Every sandbox with a history.
    pub fn sandboxes(&self) -> Vec<String> {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<String> = s.owners.iter().filter(|(key, owner)| key == owner).map(|(key, _)| key.clone()).collect();
        out.sort();
        out
    }

    /// `sandbox`'s starts, stops and memory kills over `range`, oldest first. A stop that was
    /// a memory kill is only the kill.
    pub fn marks(&self, src: &dyn Source, sandbox: &str, range: Range) -> Vec<Mark> {
        let kills = src.memory_kills();
        let (span, wall) = (range.span().as_millis() as u64, now_ms());
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.note_kills(kills);
        let mut out: Vec<Mark> = s.marks.iter().filter(|m| m.sandbox == sandbox && wall.saturating_sub(m.at_ms) < span).cloned().collect();
        out.sort_by_key(|m| m.at_ms);
        let killed: Vec<Mark> = out.iter().filter(|m| m.what == KILLED).cloned().collect();
        out.retain(|m| m.what != STOPPED || !killed.iter().any(|k| k.name == m.name && k.at_ms.abs_diff(m.at_ms) < 2 * MINUTE.as_millis() as u64));
        out
    }

    /// A cleared sandbox takes its history with it, in memory and in the file.
    pub fn forget(&self, sandbox: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let s = &mut *guard;
        let mine: BTreeSet<String> = s.owners.iter().filter(|(_, owner)| *owner == sandbox).map(|(key, _)| key.clone()).collect();
        for key in &mine {
            s.owners.remove(key);
            s.minutes.remove(key);
            s.older.remove(key);
            s.restored.remove(key);
            s.unsaved.remove(key);
            s.peaks.remove(key);
            s.counted.remove(key);
            s.nanos.remove(key);
        }
        s.last = None;
        for snap in &mut s.history {
            snap.rows.retain(|r| r.sandbox != sandbox);
            snap.sandboxes.remove(sandbox);
            snap.parts.retain(|key, _| !mine.contains(key));
            snap.io.retain(|key, _| !mine.contains(key));
        }
        if let Some((_, seen)) = &mut s.seen {
            seen.retain(|name| !mine.contains(name));
        }
        s.marks.retain(|m| m.sandbox != sandbox);
        s.unsaved_marks.retain(|m| m.sandbox != sandbox);
        s.cleared.insert(sandbox.to_string(), now_ms());
        if let Some(log) = &mut s.log {
            log.forget(sandbox, now_ms());
        }
    }

    /// One row's, sandbox's, `vm`'s or `pc`'s figures over the kept snapshots, oldest first.
    pub fn history(&self, name: &str) -> Vec<Point> {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.history
            .iter()
            .filter_map(|snap| {
                let (cpu_percent, memory_mb) = if let Some(r) = snap.rows.iter().find(|r| r.name == name) {
                    (r.cpu_percent, r.memory_mb)
                } else if let Some(sum) = snap.sandboxes.get(name) {
                    (sum.cpu_percent, sum.memory_mb)
                } else if let Some(part) = snap.parts.get(name) {
                    *part
                } else if name == "vm" {
                    snap.vm.as_ref().map(|vm| (vm.cpu_percent, vm.memory_mb))?
                } else if name == "pc" {
                    (0.0, snap.pc.total_mb - snap.pc.free_mb.min(snap.pc.total_mb))
                } else {
                    return None;
                };
                Some(Point { at_ms: snap.at_ms, cpu_percent, memory_mb, io: snap.io.get(name).copied().unwrap_or_default() })
            })
            .collect()
    }
}

impl State {
    /// A point per key when its last one is a minute old; points older than a day become one
    /// of each ten minutes, and go after a week.
    fn keep_minutes(&mut self, snap: &Snapshot, budget: Option<Budget>, now: Instant) {
        for (key, points) in &mut self.minutes {
            while points.front().is_some_and(|(at, _)| now.duration_since(*at) >= DAY) {
                let Some((at, p)) = points.pop_front() else { break };
                let older = self.older.entry(key.clone()).or_default();
                match older.back_mut().filter(|(_, last)| last.at_ms / COARSE_MS == p.at_ms / COARSE_MS) {
                    Some((_, last)) => *last = last.highest(&p),
                    None => older.push_back((at, p)),
                }
            }
        }
        for points in self.older.values_mut() {
            while points.front().is_some_and(|(at, _)| now.duration_since(*at) >= WEEK) {
                points.pop_front();
            }
        }
        self.minutes.retain(|_, points| !points.is_empty());
        self.older.retain(|_, points| !points.is_empty());
        // Only while anything sandboxed runs.
        if snap.rows.is_empty() {
            self.save(snap.at_ms, now);
            return;
        }
        let point = |key: &str, cpu_percent, memory_mb| {
            (key.to_string(), Point { at_ms: snap.at_ms, cpu_percent, memory_mb, io: snap.io.get(key).copied().unwrap_or_default() })
        };
        let mut fresh: Vec<(String, Point)> = Vec::new();
        fresh.extend(snap.rows.iter().map(|r| point(&r.name, r.cpu_percent, r.memory_mb)));
        fresh.extend(snap.sandboxes.iter().map(|(name, s)| point(name, s.cpu_percent, s.memory_mb)));
        fresh.extend(snap.parts.iter().map(|(name, (cpu, mb))| point(name, *cpu, *mb)));
        fresh.extend(snap.vm.as_ref().map(|vm| point("vm", vm.cpu_percent, vm.memory_mb)));
        fresh.extend(budget.map(|b| point("budget", 0.0, b.memory_mb)));
        for (key, p) in fresh {
            let points = self.minutes.entry(key.clone()).or_default();
            if points.back().is_none_or(|(at, _)| now.duration_since(*at) >= MINUTE) {
                if self.log.is_some() {
                    self.unsaved.insert(key, p.clone());
                }
                points.push_back((now, p));
            }
        }
        self.save(snap.at_ms, now);
    }

    /// What is new goes in the file as one line, at most once a minute. Nothing new: no write.
    // ponytail: a row measured between two lines is saved under the line's time, under a
    // minute off.
    fn save(&mut self, at_ms: u64, now: Instant) {
        let Some(log) = &mut self.log else { return };
        if self.logged_at.is_some_and(|at| now.duration_since(at) < MINUTE) {
            return;
        }
        let mut line = Line { at: at_ms, rows: BTreeMap::new(), marks: std::mem::take(&mut self.unsaved_marks) };
        for (key, p) in std::mem::take(&mut self.unsaved) {
            let owner = match self.owners.get(&key) {
                Some(owner) => owner.clone(),
                None if key == "vm" || key == "budget" => String::new(),
                None => continue,
            };
            line.rows.entry(owner).or_default().insert(key, Saved::of(&p));
        }
        if line.rows.is_empty() && line.marks.is_empty() {
            return;
        }
        log.append(&line);
        self.logged_at = Some(now);
    }

    /// Containers that came, went or started over since the last look that measured them.
    fn mark_changes(&mut self, snap: &Snapshot, restarted: Vec<String>) {
        let here: BTreeSet<String> = snap.parts.keys().filter(|name| self.owners.contains_key(*name)).cloned().collect();
        // The first look has nothing to compare with.
        if let Some((then, before)) = self.seen.take() {
            let mut fresh: Vec<(u64, String, &str)> = Vec::new();
            fresh.extend(before.difference(&here).map(|n| (then, n.clone(), STOPPED)));
            fresh.extend(here.difference(&before).map(|n| (snap.at_ms, n.clone(), STARTED)));
            fresh.extend(restarted.into_iter().filter(|n| before.contains(n) && here.contains(n)).map(|n| (snap.at_ms, n, RESTARTED)));
            for (at_ms, name, what) in fresh {
                let sandbox = self.owners.get(&name).cloned().unwrap_or_default();
                self.mark(Mark { at_ms, sandbox, name, what: what.into() });
            }
        }
        self.seen = Some((snap.at_ms, here));
    }

    fn note_kills(&mut self, kills: Vec<Mark>) {
        for kill in kills {
            let cleared = self.cleared.get(&kill.sandbox).is_some_and(|at| kill.at_ms <= *at);
            if !cleared && !self.marks.contains(&kill) {
                self.mark(kill);
            }
        }
    }

    fn mark(&mut self, mark: Mark) {
        if self.log.is_some() {
            self.unsaved_marks.push(mark.clone());
        }
        self.marks.push(mark);
        if self.marks.len() > MARKS {
            self.marks.remove(0);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::proc::Proc;
    use std::cell::{Cell, RefCell};

    /// A fixture PC: set the table and Podman's answer, count the calls.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub table: RefCell<Table>,
        pub ready: Cell<bool>,
        pub podman: RefCell<String>,
        pub tables: Cell<u32>,
        pub podman_calls: Cell<u32>,
        pub kills: RefCell<Vec<Mark>>,
    }

    impl Source for Fake {
        fn table(&self) -> Table {
            self.tables.set(self.tables.get() + 1);
            self.table.borrow().clone()
        }
        fn memory(&self) -> (u64, u64) {
            (16 * 1024 * MB, 9 * 1024 * MB)
        }
        fn machine_ready(&self) -> bool {
            self.ready.get()
        }
        fn podman_stats(&self) -> Option<String> {
            self.podman_calls.set(self.podman_calls.get() + 1);
            Some(self.podman.borrow().clone())
        }
        fn vm_processes(&self) -> (&'static [&'static str], &'static str) {
            (&["vmmemWSL"], "WSL's VM, shared with your own WSL distros")
        }
        fn memory_kills(&self) -> Vec<Mark> {
            self.kills.borrow().clone()
        }
    }

    /// One container's line with its network and disk counters.
    pub(crate) fn counted(name: &str, cpu_nano: u64, mem_mb: u64, io: [u64; 4]) -> String {
        let [rx, tx, read, write] = io;
        format!(
            r#"{{"Name":"{name}","CPUNano":{cpu_nano},"MemUsage":{},"PIDs":3,"Network":{{"eth0":{{"RxBytes":{rx},"TxBytes":{tx}}}}},"BlockInput":{read},"BlockOutput":{write}}}"#,
            mem_mb * MB
        )
    }

    pub(crate) fn containers(name: &str, sandbox: &str, names: &[&str]) -> Target {
        Target {
            name: name.into(),
            kind: if names == [name] { "container" } else { "stack" }.into(),
            sandbox: sandbox.into(),
            measure: Measure::Containers(names.iter().map(|n| (*n).to_string()).collect()),
            limit_mb: None,
        }
    }

    fn io(net_in: u64, net_out: u64, disk_read: u64, disk_write: u64) -> Io {
        Io { net_in: Some(net_in), net_out: Some(net_out), disk_read: Some(disk_read), disk_write: Some(disk_write) }
    }

    pub(crate) fn p(pid: i64, ppid: i64, name: &str, rss_mb: u64, cpu_s: f64) -> Proc {
        Proc { pid, ppid, name: name.into(), rss: rss_mb * MB, cpu_s, started: 100.0, ..Proc::default() }
    }

    pub(crate) fn set(fake: &Fake, procs: &[Proc]) {
        *fake.table.borrow_mut() = procs.iter().map(|p| (p.pid, p.clone())).collect();
    }

    fn container(name: &str, cpu_nano: u64, mem_mb: u64, pids: u64) -> String {
        format!(r#"{{"Name":"{name}","CPUNano":{cpu_nano},"MemUsage":{},"MemLimit":{},"PIDs":{pids}}}"#, mem_mb * MB, 8192 * MB)
    }

    fn app(name: &str, root: i64) -> Target {
        Target { name: name.into(), kind: "app".into(), sandbox: "s1".into(), measure: Measure::Tree(root), limit_mb: Some(1024) }
    }

    #[test]
    fn cpu_is_the_change_between_two_samples() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        let targets = [app("shop", 10)];
        set(&fake, &[p(10, 1, "node.exe", 400, 10.0), p(11, 10, "sh", 212, 1.0), p(1, 1, "init", 5, 0.0)]);
        let first = meter.snapshot(&fake, &targets, None, false, t0);
        assert_eq!(first.rows[0].cpu_percent, 0.0, "no baseline yet");
        assert_eq!((first.rows[0].memory_mb, first.rows[0].pids), (612, 2));
        // 0.56 s of CPU in 4 s across the tree = 14 %.
        set(&fake, &[p(10, 1, "node.exe", 400, 10.4), p(11, 10, "sh", 212, 1.16), p(1, 1, "init", 5, 9.0)]);
        let second = meter.snapshot(&fake, &targets, None, false, t0 + Duration::from_secs(4));
        assert_eq!(second.rows[0].cpu_percent, 14.0);
        assert_eq!(second.sandboxes["s1"], Sums { cpu_percent: 14.0, memory_mb: 612, pids: 2 });
        assert_eq!(second.pc, Pc { total_mb: 16384, free_mb: 9216 });
    }

    #[test]
    fn a_stack_is_the_sum_of_its_services() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        let stack = Target {
            name: "shop".into(),
            kind: "stack".into(),
            sandbox: "s1".into(),
            measure: Measure::Containers(vec!["shop-web".into(), "shop-db".into()]),
            limit_mb: None,
        };
        let lines = |a, b| format!("{}\n{}\n{}", container("shop-web", a, 300, 4), container("shop-db", b, 200, 6), container("other", 0, 999, 1));
        *fake.podman.borrow_mut() = lines(1_000_000_000, 0);
        meter.snapshot(&fake, std::slice::from_ref(&stack), None, true, t0);
        *fake.podman.borrow_mut() = lines(1_200_000_000, 200_000_000);
        let snap = meter.snapshot(&fake, &[stack], None, true, t0 + Duration::from_secs(4));
        let row = &snap.rows[0];
        assert_eq!((row.memory_mb, row.pids, row.cpu_percent), (500, 10, 10.0));
    }

    #[test]
    fn a_rate_survives_a_restart_of_the_container() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        let web = [containers("web", "s1", &["web"])];
        let look = |line: String, after: u64| {
            *fake.podman.borrow_mut() = line;
            meter.snapshot(&fake, &web, None, true, t0 + Duration::from_secs(after)).row_io[0]
        };
        assert_eq!(look(counted("web", 9_000, 100, [1000, 400, 0, 80]), 0), Io::default(), "no baseline yet: not known, never 0");
        assert_eq!(look(counted("web", 9_900, 100, [9000, 800, 0, 480]), 4), io(2000, 100, 0, 100));
        // It restarted: the counters begin at 0 again.
        assert_eq!(look(counted("web", 50, 100, [800, 40, 4, 0]), 8), io(200, 10, 1, 0));
        assert_eq!(meter.marks(&fake, "s1", Range::TenMinutes).iter().map(|m| m.what.as_str()).collect::<Vec<_>>(), [RESTARTED]);
        assert_eq!(meter.history("web").last().unwrap().io, io(200, 10, 1, 0));
    }

    #[test]
    fn a_stack_is_the_sum() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        set(&fake, &[p(10, 1, "node", 100, 0.0)]);
        let targets = [containers("shop", "s1", &["shop-web", "shop-db"]), app("dev", 10)];
        let lines = |a: u64, b: u64| format!("{}\n{}", counted("shop-web", 0, 300, [a, a, a, a]), counted("shop-db", 0, 200, [b, b, b, b]));
        *fake.podman.borrow_mut() = lines(0, 0);
        meter.snapshot(&fake, &targets, None, true, t0);
        *fake.podman.borrow_mut() = lines(4000, 400);
        let snap = meter.snapshot(&fake, &targets, None, true, t0 + Duration::from_secs(4));
        assert_eq!(snap.row_io[0], io(1100, 1100, 1100, 1100));
        assert_eq!(snap.row_io[1], Io::default(), "a walled program's network and disk are not known");
        assert_eq!(snap.io["s1"], io(1100, 1100, 1100, 1100));
        assert_eq!(snap.io["shop-db"], io(100, 100, 100, 100));
        assert_eq!(fake.podman_calls.get(), 2, "no extra engine call");
    }

    #[test]
    fn a_line_without_counters_is_not_known() {
        let read = counters(r#"[{"Name":"a","Network":null},{"Name":"b","BlockInput":7}]"#);
        assert_eq!(read, [("a".to_string(), Io::default()), ("b".to_string(), Io { disk_read: Some(7), ..Io::default() })]);
        assert!(counters("Error: no container").is_empty());
    }

    #[test]
    fn starts_stops_and_memory_kills_are_marked() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        let targets = [containers("web", "s1", &["web"]), containers("db", "s1", &["db"])];
        let look = |lines: &[&str], after: u64| {
            *fake.podman.borrow_mut() = lines.iter().map(|n| counted(n, 0, 10, [0; 4])).collect::<Vec<_>>().join("\n");
            meter.snapshot(&fake, &targets, None, true, t0 + Duration::from_secs(after));
        };
        let said = |range| meter.marks(&fake, "s1", range).into_iter().map(|m| (m.name, m.what)).collect::<Vec<_>>();
        look(&["web"], 0);
        assert!(said(Range::Hour).is_empty(), "what ran before the first look didn't start now");
        look(&["web", "db"], 5);
        look(&["db"], 10);
        assert_eq!(said(Range::Hour), [("db".to_string(), STARTED.to_string()), ("web".to_string(), STOPPED.to_string())]);
        // The stop was a memory kill: only the kill stays, once.
        fake.kills.borrow_mut().push(Mark { at_ms: now_ms(), sandbox: "s1".into(), name: "web".into(), what: KILLED.into() });
        assert_eq!(said(Range::Hour), [("db".to_string(), STARTED.to_string()), ("web".to_string(), KILLED.to_string())]);
        assert_eq!(said(Range::Hour).len(), 2);
        assert!(meter.marks(&fake, "s2", Range::Hour).is_empty());
        assert!(killed_by_memory("exit", "It was stopped by its memory cap (512 MB)."));
        assert!(!killed_by_memory("limit", "memory cap 512 MB"));
    }

    #[test]
    fn a_cleared_sandbox_takes_its_history_with_it() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(10, 1, "node", 600, 0.0), p(20, 1, "other", 50, 0.0)]);
        let mut other = app("tests", 20);
        other.sandbox = "s2".into();
        meter.tick(&fake, &[app("shop", 10), other], None, t0);
        assert_eq!(meter.sandboxes(), ["s1", "s2"]);
        meter.forget("s1");
        assert!(meter.history("shop").is_empty() && meter.history_range("s1", Range::Week, t0).is_empty());
        assert_eq!(meter.history_range("tests", Range::Week, t0).len(), 1);
        assert_eq!(meter.sandboxes(), ["s2"]);
    }

    #[test]
    fn the_sample_from_the_spike_parses_to_numbers() {
        // S1.10 §3, `--format '{{json .}}'`.
        let line = r#"{"ContainerID":"4f1c","Name":"busy","CPU":108.6,"AvgCPU":97.1,"CPUNano":77269942000,"CPUSystemNano":1200,"SystemNano":99,"MemUsage":53358592,"MemLimit":12543315968,"MemPerc":0.42,"PIDs":15,"Network":{"eth0":{"RxBytes":10}}}"#;
        let want = Sample { name: "busy".into(), id: "4f1c".into(), cpu_nano: 77_269_942_000, mem: 53_358_592, limit: 12_543_315_968, pids: 15 };
        assert_eq!(pod_stats::parse(line), vec![want.clone()]);
        assert_eq!(pod_stats::parse(&format!("[{line}]")), vec![want]);
        assert!(pod_stats::parse("Error: no container").is_empty());
    }

    #[test]
    fn a_snapshot_is_reused_for_four_seconds() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        set(&fake, &[p(10, 1, "node", 100, 1.0)]);
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0);
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0 + Duration::from_millis(3900));
        meter.snapshot(&fake, &[app("a", 10)], None, false, t0 + Duration::from_secs(1));
        assert_eq!((fake.tables.get(), fake.podman_calls.get()), (1, 1));
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0 + Duration::from_secs(4));
        assert_eq!((fake.tables.get(), fake.podman_calls.get()), (2, 2));
        // A snapshot without containers doesn't answer one that wants them.
        meter.snapshot(&fake, &[app("a", 10)], None, false, t0 + Duration::from_secs(9));
        meter.snapshot(&fake, &[app("a", 10)], None, true, t0 + Duration::from_secs(10));
        assert_eq!((fake.tables.get(), fake.podman_calls.get()), (4, 3));
    }

    #[test]
    fn history_keeps_120() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        for i in 0..130u64 {
            set(&fake, &[p(10, 1, "node", i, 0.0), p(77, 4, "vmmemWSL", 1900, 0.0)]);
            meter.snapshot(&fake, &[app("shop", 10)], None, false, t0 + Duration::from_secs(5 * i));
        }
        let shop = meter.history("shop");
        assert_eq!(shop.len(), HISTORY);
        assert_eq!((shop[0].memory_mb, shop[119].memory_mb), (10, 129));
        assert_eq!(meter.history("s1").len(), HISTORY);
        assert_eq!(meter.history("vm")[0].memory_mb, 1900);
        assert!(meter.history("nobody").is_empty());
        // Peak survives the row shrinking.
        set(&fake, &[p(10, 1, "node", 3, 0.0)]);
        let snap = meter.snapshot(&fake, &[app("shop", 10)], None, false, t0 + Duration::from_secs(5000));
        assert_eq!((snap.rows[0].memory_mb, snap.rows[0].peak_mb), (3, 129));
    }

    #[test]
    fn minute_points_are_kept_for_a_day_and_no_longer() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(10, 1, "node", 600, 0.0), p(77, 4, "vmmemWSL", 1900, 0.0)]);
        let budget = Some(Budget { memory_mb: 8192, cpus: 4 });
        // A watchdog tick every 20 s for 25 hours.
        let mut now = t0;
        for _ in 0..(25 * 180) {
            meter.tick(&fake, &[app("shop", 10)], budget, now);
            now += Duration::from_secs(20);
        }
        let last = now - Duration::from_secs(20);
        assert_eq!(meter.history_range("shop", Range::Day, last).len(), 1440);
        assert_eq!(meter.history_range("s1", Range::Day, last).len(), 1440);
        assert_eq!(meter.history_range("vm", Range::Hour, last).len(), 60);
        assert_eq!(meter.history_range("budget", Range::Hour, last)[0].memory_mb, 8192);
        // Nothing older than a day is kept, even unasked.
        let s = meter.state.lock().unwrap();
        assert!(s.minutes.values().all(|points| points.len() <= 1440));
    }

    #[test]
    fn a_stopped_row_keeps_its_points() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(10, 1, "node", 600, 0.0), p(20, 1, "other", 50, 0.0)]);
        meter.tick(&fake, &[app("shop", 10), app("tests", 20)], None, t0);
        // `shop` stopped; `tests` keeps running.
        for i in 1..=120u64 {
            meter.tick(&fake, &[app("tests", 20)], None, t0 + MINUTE * i as u32);
        }
        let two_hours = t0 + MINUTE * 120;
        assert_eq!(meter.history_range("shop", Range::Day, two_hours).len(), 1);
        assert_eq!(meter.history_range("shop", Range::Day, two_hours)[0].memory_mb, 600);
        assert!(meter.history_range("shop", Range::Hour, two_hours).is_empty());
        // A day later the point is gone.
        meter.tick(&fake, &[app("tests", 20)], None, t0 + DAY);
        assert!(meter.history_range("shop", Range::Day, t0 + DAY).is_empty());
    }

    #[test]
    fn the_range_picks_the_ring_or_the_minute_points() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(10, 1, "node", 600, 0.0)]);
        for i in 0..24u32 {
            meter.snapshot(&fake, &[app("shop", 10)], None, false, t0 + Duration::from_secs(5) * i);
        }
        let now = t0 + Duration::from_secs(115);
        assert_eq!(meter.history_range("shop", Range::TenMinutes, now).len(), 24);
        assert_eq!(meter.history_range("shop", Range::Hour, now).len(), 2);
        assert_eq!(Range::parse("10m"), Some(Range::TenMinutes));
        assert_eq!(Range::parse("1h"), Some(Range::Hour));
        assert_eq!(Range::parse("24h").map(Range::word), Some("24h"));
        assert_eq!(Range::parse("7d").map(Range::word), Some("7d"));
        assert_eq!(Range::parse("1w"), None);
    }

    #[test]
    fn the_watchdog_measures_containers_once_a_minute() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        for i in 0..12u32 {
            meter.tick(&fake, &[app("a", 10)], None, t0 + Duration::from_secs(10) * i);
        }
        assert_eq!(fake.podman_calls.get(), 2);
    }

    #[test]
    fn pod_figures_are_read_from_a_sample_summary() {
        let summary = r#"{"node":{"nodeName":"ducky-x-control-plane"},"pods":[
            {"podRef":{"name":"coredns-1","namespace":"kube-system"},"cpu":{"usageNanoCores":2500000},"memory":{"workingSetBytes":15728640}},
            {"podRef":{"name":"api-7f","namespace":"shop"},"cpu":{"usageNanoCores":140000000},"memory":{"workingSetBytes":641728512}},
            {"podRef":{"name":"idle","namespace":"shop"}}]}"#;
        let pods = pod_stats::parse_summary(summary);
        let names: Vec<&str> = pods.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["api-7f", "coredns-1", "idle"]);
        assert_eq!((pods[0].namespace.as_str(), pods[0].cpu_percent, pods[0].memory_mb), ("shop", 14.0, 612));
        assert_eq!((pods[1].cpu_percent, pods[1].memory_mb), (0.3, 15));
        assert!(pod_stats::parse_summary("Error from server").is_empty());
        let args = pod_stats::summary_args(&pod_stats::node_of("ducky-x"), std::path::Path::new("k.yaml"));
        assert_eq!(args[2], "/api/v1/nodes/ducky-x-control-plane/proxy/stats/summary");
        assert_eq!(&args[3..], ["--kubeconfig", "k.yaml"]);
    }

    #[test]
    fn no_podman_call_while_the_machine_is_stopped() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(77, 4, "vmmemWSL", 1945, 0.0)]);
        let node = Target { name: "kind".into(), kind: "cluster".into(), sandbox: "s1".into(), measure: Measure::Containers(vec!["kind-node".into()]), limit_mb: None };
        let budget = Budget { memory_mb: 8192, cpus: 4 };
        let snap = meter.snapshot(&fake, &[node], Some(budget), true, t0);
        assert_eq!(fake.podman_calls.get(), 0);
        assert!(!snap.containers && snap.rows.is_empty());
        let vm = snap.vm.unwrap();
        assert_eq!((vm.memory_mb, vm.budget), (1945, Some(VmBudget { memory_mb: 8192, cpus: 4 })));
        assert!(vm.label.contains("WSL distros"));
    }
}
