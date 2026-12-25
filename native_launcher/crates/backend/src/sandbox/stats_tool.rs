//! The meter's figures as JSON (S8.24, S8.25), and the file its history is kept in.
//!
//! [`figures`] feeds `sandbox_overview`: one snapshot with containers, plus `history` for the
//! row named in `history_for` over `range` (`10m`, `1h`, `24h` or `7d`; S8.33).
//!
//! [`tab`] serves `sandbox_usage`: everything together, against the budgets, then each row.
//!
//! [`Log`] is the history's file in Ducky's own data folder: one line a minute while anything
//! runs, 7 days at most, lines older than a day thinned to one of each ten minutes.
//!
//! [`sandbox_stats`] is the agents' read-only tool: what this chat's sandbox costs, the other
//! sandboxes as one number (their row names never leave), the VM, the budget, the caps and
//! the PC, and a `hint` when something is near its limit. `seconds` (at most 30) samples that
//! long and answers the average and the peak. Network and disk are bytes a second; a figure
//! nobody measures (a walled program's) reads "not known".
//!
//! The rows (`targets`), the budget and the caps (S6.14) come from their owners; this only
//! measures. Read-only: Ask and Plan mode may call it.

#![allow(clippy::disallowed_methods)] // sync code only (`tab` does its work in spawn_blocking): async callers wrap it

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::stats::{self, Io, Mark, Meter, Point, Range, Snapshot, Source, Target, COARSE_MS, DAY, REUSE, WEEK};
use super::vm::limits::Budgets;
use super::vm::Budget;
use crate::api::Api;

pub const MAX_SECONDS: u64 = 30;
/// The history's file, in Ducky's data folder (the walls deny it to every sandbox).
pub const FILE: &str = "sandbox-usage.jsonl";
pub const RANGES: &str = "range is 10m, 1h, 24h or 7d";
pub const HISTORY_NOTE: &str = "kept for 7 days, also when Ducky restarts; older than a day: the highest of each 10 minutes";
/// Lines between two thinnings: a day of them.
const THIN_EVERY: u32 = 1440;
const NEAR: f64 = 0.9;
const LOW_PC_MB: u64 = 1024;

// ── the history's file ───────────────────────────────────────────────────────

/// One key's figures in a line: CPU %, MB, then [`Io`]'s four. An array: names would be most of the file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Cell(f64, u64, Option<u64>, Option<u64>, Option<u64>, Option<u64>);

impl Cell {
    pub fn of(p: &Point) -> Cell {
        Cell(p.cpu_percent, p.memory_mb, p.io.net_in, p.io.net_out, p.io.disk_read, p.io.disk_write)
    }

    pub fn point(&self, at_ms: u64) -> Point {
        Point { at_ms, cpu_percent: self.0, memory_mb: self.1, io: Io { net_in: self.2, net_out: self.3, disk_read: self.4, disk_write: self.5 } }
    }
}

/// One minute: the figures by sandbox (`""`: the VM and its budget) and name, and what happened.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub at: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rows: BTreeMap<String, BTreeMap<String, Cell>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<Mark>,
}

/// Lines of the last 7 days, oldest first; those older than a day as one of each ten minutes,
/// each figure its highest there.
fn thinned(mut lines: Vec<Line>, now_ms: u64) -> Vec<Line> {
    let age = |at: u64| now_ms.saturating_sub(at);
    lines.retain(|l| age(l.at) < WEEK.as_millis() as u64);
    lines.sort_by_key(|l| l.at);
    let mut out: Vec<Line> = Vec::new();
    for line in lines {
        let old = age(line.at) >= DAY.as_millis() as u64;
        let Some(last) = out.last_mut().filter(|last| old && last.at / COARSE_MS == line.at / COARSE_MS) else {
            out.push(line);
            continue;
        };
        for (owner, rows) in line.rows {
            let kept = last.rows.entry(owner).or_default();
            for (name, cell) in rows {
                let higher = kept.get(&name).map_or_else(|| cell.clone(), |k| Cell::of(&k.point(0).highest(&cell.point(0))));
                kept.insert(name, higher);
            }
        }
        last.marks.extend(line.marks);
    }
    out
}

/// The file behind [`stats::meter`]'s history. A failed write loses those points, never the look.
pub struct Log {
    path: PathBuf,
    /// Lines added since the last thinning.
    added: u32,
}

impl Log {
    /// The log, and what it holds: thinned, without a line a crash cut short.
    pub fn open(path: PathBuf, now_ms: u64) -> (Log, Vec<Line>) {
        let mut log = Log { path, added: 0 };
        let (lines, whole) = log.read();
        let count = lines.len();
        let lines = thinned(lines, now_ms);
        if !whole || lines.len() != count {
            log.rewrite(&lines);
        }
        (log, lines)
    }

    /// Every line that reads, and whether all of the file did.
    fn read(&self) -> (Vec<Line>, bool) {
        let Ok(bytes) = std::fs::read(&self.path) else { return (Vec::new(), true) };
        let text = String::from_utf8_lossy(&bytes);
        let mut whole = text.is_empty() || text.ends_with('\n');
        let mut lines = Vec::new();
        for line in text.lines() {
            match serde_json::from_str(line) {
                Ok(line) => lines.push(line),
                Err(_) => whole = false,
            }
        }
        (lines, whole)
    }

    fn rewrite(&mut self, lines: &[Line]) {
        self.added = 0;
        let text: String = lines.iter().filter_map(|l| serde_json::to_string(l).ok()).map(|l| l + "\n").collect();
        let fresh = self.path.with_extension("tmp");
        if let Err(error) = std::fs::write(&fresh, text).and_then(|()| std::fs::rename(&fresh, &self.path)) {
            tracing::warn!("sandbox usage history not saved: {error}");
        }
    }

    pub fn append(&mut self, line: &Line) {
        if self.added >= THIN_EVERY {
            let lines = thinned(self.read().0, line.at);
            self.rewrite(&lines);
        }
        self.added += 1;
        let Ok(text) = serde_json::to_string(line) else { return };
        let wrote = std::fs::OpenOptions::new().append(true).create(true).open(&self.path).and_then(|mut file| file.write_all((text + "\n").as_bytes()));
        if let Err(error) = wrote {
            tracing::warn!("sandbox usage history not saved: {error}");
        }
    }

    /// The file without `sandbox`'s figures and marks.
    pub fn forget(&mut self, sandbox: &str, now_ms: u64) {
        let mut lines = self.read().0;
        for line in &mut lines {
            line.rows.remove(sandbox);
            line.marks.retain(|m| m.sandbox != sandbox);
        }
        lines.retain(|l| !l.rows.is_empty() || !l.marks.is_empty());
        self.rewrite(&thinned(lines, now_ms));
    }
}

/// A sandbox was cleared: its history goes too. Blocks.
pub fn forget_sandbox(sandbox: &str) {
    stats::meter().forget(sandbox);
}

// ── the tab's figures ────────────────────────────────────────────────────────

/// How a range is drawn: the milliseconds of one step, and how many steps a line's last point
/// stands for while no new one came.
fn step(range: Range) -> (u64, u64) {
    match range {
        Range::TenMinutes => (5_000, 12),
        Range::Hour => (60_000, 2),
        Range::Day => (300_000, 1),
        Range::Week => (1_800_000, 1),
    }
}

fn with_io(mut out: Value, io: Io) -> Value {
    for (name, figure) in [("net_in", io.net_in), ("net_out", io.net_out), ("disk_read", io.disk_read), ("disk_write", io.disk_write)] {
        out[name] = json!(figure);
    }
    out
}

fn chart_point(at_ms: u64, p: &Point) -> Value {
    with_io(json!({"at": at_ms / 1000, "cpu_percent": round1(p.cpu_percent), "memory_mb": p.memory_mb}), p.io)
}

/// The sum of `names`' lines over `range` as the tab draws it: `at` in seconds, network and
/// disk in bytes a second (null: not known). Lines are measured at their own moments, so they
/// are summed step by step, each step its highest.
pub fn series(meter: &Meter, names: &[String], range: Range, now: Instant) -> Vec<Value> {
    let (step, hold) = step(range);
    let mut sums: BTreeMap<u64, Point> = BTreeMap::new();
    let lines: Vec<BTreeMap<u64, Point>> = names
        .iter()
        .map(|name| {
            let mut steps: BTreeMap<u64, Point> = BTreeMap::new();
            for p in meter.history_range(name, range, now) {
                let at = p.at_ms / step;
                let highest = steps.get(&at).map_or_else(|| p.clone(), |had| had.highest(&p));
                steps.insert(at, highest);
            }
            steps
        })
        .collect();
    let moments: std::collections::BTreeSet<u64> = lines.iter().flat_map(|l| l.keys().copied()).collect();
    for at in moments {
        for (_, p) in lines.iter().filter_map(|l| l.range(at.saturating_sub(hold)..=at).next_back()) {
            let sum = sums.entry(at).or_default();
            sum.cpu_percent += p.cpu_percent;
            sum.memory_mb += p.memory_mb;
            sum.io = if sum.at_ms == 0 { p.io } else { sum.io.plus(p.io) };
            sum.at_ms = sum.at_ms.max(p.at_ms);
        }
    }
    sums.values().map(|p| chart_point(p.at_ms, p)).collect()
}

/// `sandbox`'s marks that belong to a row (`name`) or its containers, `at` in seconds.
pub fn row_marks(marks: &[Mark], sandbox: &str, name: &str, containers: &[String]) -> Vec<Value> {
    marks
        .iter()
        .filter(|m| m.sandbox == sandbox && (m.name == name || containers.contains(&m.name) || name.strip_prefix(sandbox).and_then(|rest| rest.strip_prefix('/')) == Some(m.name.as_str())))
        .map(|m| json!({"at": m.at_ms / 1000, "name": m.name, "what": m.what}))
        .collect()
}

/// The budget a row counts in.
fn budget_of(kind: &str) -> &'static str {
    match kind {
        "container" | "stack" => "containers",
        "cluster" => "clusters",
        _ => "apps",
    }
}

/// `sandbox_usage(range)`: `total` against `budgets`, each row with its line and its marks,
/// heaviest first, and everything's own line. `total` is the sum of `rows`.
pub fn usage(meter: &Meter, src: &dyn Source, targets: &[Target], budgets: &Budgets, range: Range, now: Instant) -> Value {
    let snap = meter.snapshot(src, targets, None, true, now);
    let marks: Vec<Mark> = meter.sandboxes().iter().flat_map(|sandbox| meter.marks(src, sandbox, range)).collect();
    let mut used: BTreeMap<&str, u64> = BTreeMap::new();
    let (mut cpu, mut memory, mut pids, mut io) = (0.0, 0, 0, Io::default());
    let mut rows: Vec<Value> = Vec::new();
    for (r, one) in snap.rows.iter().zip(&snap.row_io) {
        cpu += r.cpu_percent;
        memory += r.memory_mb;
        pids += r.pids;
        io = io.plus(*one);
        *used.entry(budget_of(&r.kind)).or_default() += r.memory_mb;
        let containers: &[String] = match targets.iter().find(|t| t.name == r.name && t.sandbox == r.sandbox).map(|t| &t.measure) {
            Some(stats::Measure::Containers(names)) => names,
            _ => &[],
        };
        let mut row = with_io(serde_json::to_value(r).unwrap_or_else(|_| json!({})), *one);
        row["budget"] = json!(budget_of(&r.kind));
        row["series"] = json!(series(meter, std::slice::from_ref(&r.name), range, now));
        row["marks"] = json!(row_marks(&marks, &r.sandbox, &r.name, containers));
        rows.push(row);
    }
    rows.sort_by(|a, b| b["memory_mb"].as_u64().cmp(&a["memory_mb"].as_u64()).then_with(|| a["name"].as_str().cmp(&b["name"].as_str())));
    let budget = |name: &str, b: Budget| json!({"kind": name, "memory_mb": b.memory_mb, "cpus": b.cpus, "used_mb": used.get(name).copied().unwrap_or(0)});
    json!({
        "ok": true,
        "range": range.word(),
        "at_ms": snap.at_ms,
        "containers": snap.containers,
        "total": with_io(json!({"cpu_percent": round1(cpu), "memory_mb": memory, "pids": pids}), io),
        "budgets": [budget("containers", budgets.containers), budget("clusters", budgets.clusters), budget("apps", budgets.apps)],
        "rows": rows,
        "series": series(meter, &meter.sandboxes(), range, now),
        "vm": snap.vm,
        "pc": snap.pc,
        "history_note": HISTORY_NOTE,
    })
}

/// The tab's calls: `sandbox_usage`, with every row on the PC.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Map<String, Value>) -> Value {
    let word = args.get("range").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let Some(range) = Range::parse(if word.is_empty() { "10m" } else { &word }) else { return refusal("invalid", RANGES.into(), None) };
    tokio::task::spawn_blocking(move || {
        let mut seen = HashSet::new();
        let targets: Vec<Target> = super::watchdog::rows_now()
            .into_iter()
            // The inventory's cache too, for a host that lists no containers.
            .chain(super::inventory::watched())
            .map(|w| w.target)
            .filter(|t| seen.insert((t.sandbox.clone(), t.name.clone())))
            .collect();
        usage(stats::meter(), &stats::Live, &targets, &super::resource_control::budgets(), range, Instant::now())
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

pub fn figures(meter: &Meter, src: &dyn Source, targets: &[Target], budget: Option<Budget>, args: &Value) -> Value {
    let now = Instant::now();
    let snap = meter.snapshot(src, targets, budget, true, now);
    let mut out = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    if let Some(name) = args["history_for"].as_str() {
        let Some(range) = Range::parse(args["range"].as_str().unwrap_or("10m")) else {
            return json!({"ok": false, "error": RANGES});
        };
        out["history"] = json!(meter.history_range(name, range, now));
        out["range"] = json!(range.word());
        out["history_note"] = json!(HISTORY_NOTE);
    }
    out
}

/// A figure nobody measured, in words an agent reads right.
fn or_unknown(figure: Option<u64>) -> Value {
    figure.map_or_else(|| json!("not known"), |n| json!(n))
}

/// `io` in an agent's answer, bytes a second.
fn say_io(mut out: Value, io: Io) -> Value {
    for (name, figure) in [("net_in", io.net_in), ("net_out", io.net_out), ("disk_read", io.disk_read), ("disk_write", io.disk_write)] {
        out[format!("{name}_bytes_s")] = or_unknown(figure);
    }
    out
}

/// The average of what is known in `all`.
fn average(all: &[Io]) -> Io {
    let mean = |pick: fn(&Io) -> Option<u64>| {
        let known: Vec<u64> = all.iter().filter_map(pick).collect();
        (!known.is_empty()).then(|| known.iter().sum::<u64>() / known.len() as u64)
    };
    Io { net_in: mean(|i| i.net_in), net_out: mean(|i| i.net_out), disk_read: mean(|i| i.disk_read), disk_write: mean(|i| i.disk_write) }
}

/// The average and the peak over `points`.
fn over(points: &[Point], range: Range) -> Value {
    let n = points.len().max(1) as f64;
    let io: Vec<Io> = points.iter().map(|p| p.io).collect();
    let out = json!({
        "range": range.word(),
        "points": points.len(),
        "cpu_percent": round1(points.iter().map(|p| p.cpu_percent).sum::<f64>() / n),
        "cpu_peak": points.iter().map(|p| p.cpu_percent).fold(0.0, f64::max),
        "memory_mb": (points.iter().map(|p| p.memory_mb).sum::<u64>() as f64 / n) as u64,
        "peak_mb": points.iter().map(|p| p.memory_mb).max().unwrap_or(0),
    });
    say_io(out, average(&io))
}

/// What `sandbox_stats` is asked about.
pub struct Ask<'a> {
    /// This chat's sandbox.
    pub sandbox: &'a str,
    /// Every row on the PC (the other sandboxes are summed, never named).
    pub targets: &'a [Target],
    pub budget: Option<Budget>,
    /// The caps each row runs under (S6.14), passed through.
    pub caps: Value,
    /// Also answer the average and the peak over this range (S8.33).
    pub range: Option<Range>,
}

/// Sleep, then say what time it is (a fake clock in tests).
pub type Wait<'a> = &'a mut dyn FnMut(Duration) -> Instant;

/// Production clock for [`sandbox_stats`].
pub fn real_wait(d: Duration) -> Instant {
    std::thread::sleep(d);
    Instant::now()
}

fn pct(used: u64, of: u64) -> u64 {
    (used as f64 / of.max(1) as f64 * 100.0).round() as u64
}

/// The first that holds: a row near its cap, the budget near full, the PC nearly out.
fn hint(last: &Snapshot, sandbox: &str, budget: Option<Budget>) -> String {
    for r in last.rows.iter().filter(|r| r.sandbox == sandbox) {
        if let Some(cap) = r.limit_mb.filter(|cap| r.memory_mb as f64 >= *cap as f64 * NEAR) {
            return format!("{} is at {}% of its {cap} MB cap", r.name, pct(r.memory_mb, cap));
        }
    }
    if let (Some(vm), Some(b)) = (&last.vm, budget) {
        if vm.memory_mb as f64 >= b.memory_mb as f64 * NEAR {
            return format!("the containers budget is at {}% of its {} MB", pct(vm.memory_mb, b.memory_mb), b.memory_mb);
        }
    }
    if last.pc.free_mb < LOW_PC_MB {
        return format!("the PC has only {} MB free", last.pc.free_mb);
    }
    String::new()
}

pub fn sandbox_stats(meter: &Meter, src: &dyn Source, ask: &Ask, seconds: u64, wait: Wait) -> Value {
    let seconds = seconds.min(MAX_SECONDS);
    let start = wait(Duration::ZERO);
    let mut snaps = vec![meter.snapshot(src, ask.targets, ask.budget, true, start)];
    let mut now = start;
    while now.duration_since(start) < Duration::from_secs(seconds) {
        now = wait(REUSE);
        snaps.push(meter.snapshot(src, ask.targets, ask.budget, true, now));
    }
    let last = snaps.last().cloned().unwrap_or_default();
    // The first sample has no CPU baseline when the meter was cold: average the rest.
    let cpu_snaps = if snaps.len() > 1 { &snaps[1..] } else { &snaps[..] };
    let n = snaps.len() as f64;

    let rows: Vec<Value> = last
        .rows
        .iter()
        .filter(|r| r.sandbox == ask.sandbox)
        .map(|r| {
            let seen = |s: &Snapshot| s.rows.iter().find(|x| x.name == r.name && x.sandbox == r.sandbox).cloned();
            let mem: Vec<u64> = snaps.iter().filter_map(|s| seen(s).map(|x| x.memory_mb)).collect();
            let cpu: Vec<f64> = cpu_snaps.iter().filter_map(|s| seen(s).map(|x| x.cpu_percent)).collect();
            let io: Vec<Io> = cpu_snaps
                .iter()
                .filter_map(|s| s.rows.iter().position(|x| x.name == r.name && x.sandbox == r.sandbox).and_then(|i| s.row_io.get(i)).copied())
                .collect();
            let row = json!({
                "name": r.name,
                "kind": r.kind,
                "cpu_percent": round1(cpu.iter().sum::<f64>() / cpu.len().max(1) as f64),
                "cpu_peak": cpu.iter().copied().fold(0.0, f64::max),
                "memory_mb": mem.iter().sum::<u64>() / mem.len().max(1) as u64,
                "limit_mb": r.limit_mb,
                "peak_mb": r.peak_mb.max(mem.iter().copied().max().unwrap_or(0)),
                "pids": r.pids,
            });
            say_io(row, average(&io))
        })
        .collect();

    let sums = |s: &Snapshot| s.sandboxes.get(ask.sandbox).cloned().unwrap_or_default();
    let sandbox = json!({
        "cpu_percent": round1(cpu_snaps.iter().map(|s| sums(s).cpu_percent).sum::<f64>() / cpu_snaps.len() as f64),
        "memory_mb": (snaps.iter().map(|s| sums(s).memory_mb).sum::<u64>() as f64 / n) as u64,
        "peak_mb": snaps.iter().map(|s| sums(s).memory_mb).max().unwrap_or(0),
        "pids": sums(&last).pids,
    });
    let sandbox = say_io(sandbox, average(&cpu_snaps.iter().map(|s| s.io.get(ask.sandbox).copied().unwrap_or_default()).collect::<Vec<_>>()));
    let others_mb: u64 = last.sandboxes.iter().filter(|(name, _)| name.as_str() != ask.sandbox).map(|(_, s)| s.memory_mb).sum();
    let mut vm = serde_json::to_value(&last.vm).unwrap_or(Value::Null);
    let state = if last.containers { "running" } else { "stopped: container rows are absent" };
    match vm.as_object_mut() {
        Some(obj) => {
            obj.insert("state".into(), json!(state));
        }
        None => vm = json!({ "state": state }),
    }

    let over_range = ask.range.map(|range| {
        let mut rows = serde_json::Map::new();
        for r in last.rows.iter().filter(|r| r.sandbox == ask.sandbox) {
            rows.insert(r.name.clone(), over(&meter.history_range(&r.name, range, now), range));
        }
        let marks: Vec<Value> = meter.marks(src, ask.sandbox, range).iter().map(|m| json!({"at_ms": m.at_ms, "name": m.name, "what": m.what})).collect();
        json!({"sandbox": over(&meter.history_range(ask.sandbox, range, now), range), "rows": rows, "marks": marks})
    });

    json!({
        "ok": true,
        "seconds": seconds,
        "over": over_range,
        "samples": snaps.len(),
        "rows": rows,
        "sandbox": sandbox,
        "others_mb": others_mb,
        "vm": vm,
        "budget": ask.budget.map(|b| json!({"memory_mb": b.memory_mb, "cpus": b.cpus})),
        "caps": ask.caps,
        "pc": last.pc,
        "hint": hint(&last, ask.sandbox, ask.budget),
    })
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::stats::tests::{containers, counted, p, set, Fake};
    use crate::sandbox::stats::{Measure, KILLED, MINUTE};

    fn wall() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    /// A file of its own, gone with the test.
    struct Kept(PathBuf);
    impl Kept {
        fn new(tag: &str) -> Kept {
            Kept(std::env::temp_dir().join(format!("ducky-usage-{tag}-{}.jsonl", crate::api::uuid4())))
        }
        fn lines(&self) -> usize {
            std::fs::read_to_string(&self.0).unwrap_or_default().lines().count()
        }
    }
    impl Drop for Kept {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn kill(sandbox: &str, name: &str) -> Mark {
        Mark { at_ms: wall(), sandbox: sandbox.into(), name: name.into(), what: KILLED.into() }
    }

    #[test]
    fn history_is_back_after_a_restart() {
        let (fake, file, t0) = (Fake::default(), Kept::new("back"), Instant::now());
        fake.ready.set(true);
        let targets = [containers("web", "s1", &["web"]), row("dev", "s2", 10, None)];
        set(&fake, &[p(10, 1, "node", 70, 0.0)]);
        let meter = Meter::with_log(file.0.clone());
        for i in 0..3u32 {
            let n = u64::from(i) * 6000;
            *fake.podman.borrow_mut() = counted("web", 0, 300, [n, n, n, n]);
            meter.snapshot(&fake, &targets, None, true, t0 + MINUTE * i);
        }
        fake.kills.borrow_mut().push(kill("s1", "web"));
        meter.snapshot(&fake, &targets, None, true, t0 + MINUTE * 3);
        drop(meter);
        // A crash cut the last line short.
        std::fs::OpenOptions::new().append(true).open(&file.0).unwrap().write_all(b"{\"at\":17").unwrap();

        let back = Meter::with_log(file.0.clone());
        let web = back.history_range("web", Range::Day, t0);
        assert_eq!((web.len(), web[0].memory_mb), (4, 300));
        assert_eq!((web[0].io, web[2].io.net_in), (Io::default(), Some(100)));
        assert_eq!(back.history_range("dev", Range::Week, t0).len(), 4);
        assert_eq!(back.sandboxes(), ["s1", "s2"]);
        assert_eq!(back.marks(&Fake::default(), "s1", Range::Day).iter().filter(|m| m.what == KILLED).count(), 1);
        assert_eq!(file.lines(), 4, "the cut line is gone");
        // Cleared: gone from the file too, the other sandbox stays.
        back.forget("s1");
        let again = Meter::with_log(file.0.clone());
        assert!(again.history_range("web", Range::Week, t0).is_empty() && again.marks(&Fake::default(), "s1", Range::Week).is_empty());
        assert_eq!(again.history_range("dev", Range::Week, t0).len(), 4);
        assert!(!std::fs::read_to_string(&file.0).unwrap().contains("web"));
    }

    #[test]
    fn seven_days_stay_small() {
        let now = 2_000_000_000_000u64;
        let minute = MINUTE.as_millis() as u64;
        // Nine days, a line a minute, ten rows; one peak six days ago.
        let peak = now - 6 * DAY.as_millis() as u64;
        let lines: Vec<Line> = (0..9 * 1440u64)
            .map(|i| {
                let at = now - i * minute;
                let mb = if at == peak { 7000 } else { 400 };
                let cells = (0..10).map(|r| (format!("shop-service-{r}"), Cell(12.5, mb, Some(210_000), Some(31_000), Some(0), Some(4096)))).collect();
                Line { at, rows: BTreeMap::from([("0a1b2c3d-chat".to_string(), cells)]), marks: Vec::new() }
            })
            .collect();
        let kept = thinned(lines, now);
        assert!(kept.len() <= 1440 + 6 * 144 + 1, "{}", kept.len());
        assert!(kept.iter().all(|l| now - l.at < WEEK.as_millis() as u64));
        assert!(kept.windows(2).all(|w| w[0].at < w[1].at));
        assert_eq!(kept.iter().flat_map(|l| l.rows["0a1b2c3d-chat"].values()).map(|c| c.1).max(), Some(7000), "a thinned peak is still there");
        let bytes: usize = kept.iter().map(|l| serde_json::to_string(l).unwrap().len() + 1).sum();
        assert!(bytes < 2 * 1024 * 1024, "{bytes}");
        assert_eq!(thinned(kept.clone(), now), kept, "thinning twice changes nothing");
    }

    #[test]
    fn nothing_is_written_when_idle() {
        let (fake, file, t0) = (Fake::default(), Kept::new("idle"), Instant::now());
        let meter = Meter::with_log(file.0.clone());
        for i in 0..30u32 {
            meter.tick(&fake, &[], Some(Budget { memory_mb: 8192, cpus: 4 }), t0 + MINUTE * i);
        }
        assert!(!file.0.exists());
        // Ten looks in one minute: one line.
        set(&fake, &[p(10, 1, "node", 70, 0.0)]);
        let start = t0 + MINUTE * 40;
        for i in 0..10u32 {
            meter.tick(&fake, &[row("dev", "s1", 10, None)], None, start + Duration::from_secs(5) * i);
        }
        assert_eq!(file.lines(), 1);
        for i in 1..30u32 {
            meter.tick(&fake, &[], None, start + MINUTE * i);
        }
        assert_eq!(file.lines(), 1, "it stopped: nothing more");
    }

    #[test]
    fn the_total_is_the_sum_of_the_rows() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        set(&fake, &[p(10, 1, "node", 900, 0.0)]);
        let targets = [row("s2/blog", "s2", 10, None), containers("shop", "s1", &["shop-web", "shop-db"]), containers("db", "s2", &["db"])];
        let budgets = Budgets { containers: Budget { memory_mb: 4096, cpus: 4 }, clusters: Budget { memory_mb: 2048, cpus: 2 }, apps: Budget { memory_mb: 2048, cpus: 4 } };
        let look = |n: u64, at: Instant| {
            *fake.podman.borrow_mut() = [counted("shop-web", 0, 2000, [n; 4]), counted("shop-db", 0, 100, [n; 4]), counted("db", 0, 400, [n; 4])].join("\n");
            usage(&meter, &fake, &targets, &budgets, Range::TenMinutes, at)
        };
        look(0, t0);
        fake.kills.borrow_mut().push(kill("s2", "blog"));
        let out = look(4000, t0 + Duration::from_secs(4));
        let rows = out["rows"].as_array().unwrap();
        assert_eq!(rows.iter().map(|r| r["name"].as_str().unwrap()).collect::<Vec<_>>(), ["shop", "s2/blog", "db"], "heaviest first");
        assert_eq!(out["total"]["memory_mb"], 3400);
        assert_eq!(out["total"]["memory_mb"].as_u64().unwrap(), rows.iter().map(|r| r["memory_mb"].as_u64().unwrap()).sum::<u64>());
        assert_eq!((&out["total"]["net_in"], &rows[0]["net_in"], &rows[1]["net_in"]), (&json!(3000), &json!(2000), &Value::Null));
        assert_eq!(out["budgets"][0], json!({"kind": "containers", "memory_mb": 4096, "cpus": 4, "used_mb": 2500}));
        assert_eq!(out["budgets"][2]["used_mb"], 900);
        assert_eq!(rows[1]["marks"][0]["what"], KILLED);
        assert_eq!(out["series"].as_array().unwrap().last().unwrap()["memory_mb"], 3400, "everything's line ends at the total");
        assert_eq!(rows[0]["series"].as_array().unwrap().last().unwrap()["memory_mb"], 2100);
    }

    #[test]
    fn an_agent_reads_rates_and_not_known() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        fake.ready.set(true);
        set(&fake, &[p(10, 1, "node", 70, 0.0)]);
        let targets = [containers("web", "mine", &["web"]), row("dev", "mine", 10, None)];
        *fake.podman.borrow_mut() = counted("web", 0, 300, [0; 4]);
        meter.snapshot(&fake, &targets, None, true, t0);
        *fake.podman.borrow_mut() = counted("web", 0, 300, [8000, 400, 0, 40]);
        let out = sandbox_stats(&meter, &fake, &ask(&targets), 0, &mut |_| t0 + REUSE);
        assert_eq!((&out["rows"][0]["net_in_bytes_s"], &out["rows"][0]["net_out_bytes_s"]), (&json!(2000), &json!(100)));
        assert_eq!((&out["rows"][0]["pids"], &out["rows"][1]["disk_write_bytes_s"]), (&json!(3), &json!("not known")));
        assert_eq!(out["sandbox"]["net_in_bytes_s"], 2000);
    }

    fn row(name: &str, sandbox: &str, root: i64, limit_mb: Option<u64>) -> Target {
        Target { name: name.into(), kind: "app".into(), sandbox: sandbox.into(), measure: Measure::Tree(root), limit_mb }
    }

    fn ask<'a>(targets: &'a [Target]) -> Ask<'a> {
        Ask { sandbox: "mine", targets, budget: Some(Budget { memory_mb: 8192, cpus: 4 }), caps: json!({"level": "watched"}), range: None }
    }

    #[test]
    fn history_only_for_the_named_row() {
        let (fake, meter) = (Fake::default(), Meter::default());
        set(&fake, &[p(10, 1, "node", 612, 0.0)]);
        let shop = [row("shop", "s1", 10, None)];
        let out = figures(&meter, &fake, &shop, None, &json!({}));
        assert_eq!(out["rows"][0]["memory_mb"], 612);
        assert_eq!(out["pc"]["free_mb"], 9216);
        assert!(out.get("history").is_none());
        let out = figures(&meter, &fake, &shop, None, &json!({"history_for": "shop"}));
        assert_eq!(out["history"][0]["memory_mb"], 612);
        assert_eq!(out["range"], "10m");
        let out = figures(&meter, &fake, &shop, None, &json!({"history_for": "shop", "range": "24h"}));
        assert_eq!(out["history"].as_array().unwrap().len(), 1);
        assert!(out["history_note"].as_str().unwrap().contains("7 days"));
        assert_eq!(figures(&meter, &fake, &shop, None, &json!({"history_for": "shop", "range": "1w"}))["ok"], false);
    }

    #[test]
    fn a_range_answers_the_average_and_the_peak_over_it() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        let targets = [row("shop", "mine", 10, None)];
        for (i, mb) in [600u64, 2100, 600, 600].into_iter().enumerate() {
            set(&fake, &[p(10, 1, "node", mb, 0.0)]);
            meter.snapshot(&fake, &targets, None, false, t0 + crate::sandbox::stats::MINUTE * i as u32);
        }
        let now = t0 + crate::sandbox::stats::MINUTE * 3;
        let mut a = ask(&targets);
        a.range = Some(Range::Day);
        let out = sandbox_stats(&meter, &fake, &a, 0, &mut |_| now);
        assert_eq!(out["over"]["sandbox"]["peak_mb"], 2100);
        assert_eq!(out["over"]["rows"]["shop"]["memory_mb"], 975);
        assert_eq!(out["over"]["rows"]["shop"]["range"], "24h");
        assert!(sandbox_stats(&meter, &fake, &ask(&targets), 0, &mut |_| now)["over"].is_null());
    }

    #[test]
    fn stats_list_this_chats_rows_and_one_number_for_the_rest() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(10, 1, "node", 300, 0.0), p(20, 1, "secret-app", 700, 0.0), p(30, 1, "other", 100, 0.0)]);
        let targets = [row("shop", "mine", 10, None), row("secret-app", "theirs", 20, None), row("x", "third", 30, None)];
        let out = sandbox_stats(&meter, &fake, &ask(&targets), 0, &mut |_| t0);
        assert_eq!(out["rows"].as_array().unwrap().len(), 1);
        assert_eq!((out["rows"][0]["name"].as_str(), out["rows"][0]["kind"].as_str()), (Some("shop"), Some("app")));
        assert_eq!(out["sandbox"]["memory_mb"], 300);
        assert_eq!(out["others_mb"], 800);
        assert!(!out.to_string().contains("secret-app") && !out.to_string().contains("theirs"));
        assert_eq!(out["vm"]["state"], "stopped: container rows are absent");
        assert_eq!(out["budget"]["memory_mb"], 8192);
        assert_eq!(out["caps"]["level"], "watched");
        assert_eq!(out["hint"], "");
        assert_eq!(fake.podman_calls.get(), 0);
    }

    #[test]
    fn the_hint_names_the_row_near_its_cap() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        set(&fake, &[p(10, 1, "api", 471, 0.0), p(11, 1, "web", 100, 0.0)]);
        let targets = [row("shop/web", "mine", 11, Some(512)), row("shop/api", "mine", 10, Some(512))];
        let out = sandbox_stats(&meter, &fake, &ask(&targets), 0, &mut |_| t0);
        assert_eq!(out["hint"], "shop/api is at 92% of its 512 MB cap");
        // No row near its cap, the VM near its budget.
        set(&fake, &[p(10, 1, "api", 100, 0.0), p(77, 4, "vmmemWSL", 7600, 0.0)]);
        let out = sandbox_stats(&meter, &fake, &ask(&targets), 0, &mut |_| t0 + Duration::from_secs(10));
        assert_eq!(out["hint"], "the containers budget is at 93% of its 8192 MB");
    }

    #[test]
    fn a_wait_answers_the_average_and_the_peak() {
        let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
        let targets = [row("tests", "mine", 10, None)];
        // Each 4 s step: memory 100, 300, 200, 200 MB; CPU 1 s, 3 s, 0 s per step (25, 75, 0 %).
        let steps = [(100, 0.0), (300, 1.0), (200, 4.0), (200, 4.0)];
        let mut i = 0;
        set(&fake, &[p(10, 1, "cargo", steps[0].0, steps[0].1)]);
        let mut clock = |d: Duration| {
            if !d.is_zero() {
                i += 1;
                set(&fake, &[p(10, 1, "cargo", steps[i].0, steps[i].1)]);
            }
            t0 + REUSE * i as u32
        };
        let out = sandbox_stats(&meter, &fake, &ask(&targets), 12, &mut clock);
        assert_eq!(out["samples"], 4);
        let r = &out["rows"][0];
        assert_eq!((r["memory_mb"].as_u64(), r["peak_mb"].as_u64()), (Some(200), Some(300)));
        assert_eq!((r["cpu_percent"].as_f64(), r["cpu_peak"].as_f64()), (Some(33.3), Some(75.0)));
        assert_eq!(out["sandbox"]["peak_mb"], 300);
        // At most 30 s.
        let out = sandbox_stats(&Meter::default(), &fake, &ask(&targets), 600, &mut |d| { t0 + d * 100 });
        assert_eq!(out["seconds"], 30);
    }
}
