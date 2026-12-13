//! The meter's figures as JSON (S8.24, S8.25).
//!
//! [`figures`] feeds `sandbox_overview`: one snapshot with containers, plus `history` for the
//! row named in `history_for` over `range` (`10m`, `1h` or `24h`; S8.33).
//!
//! [`sandbox_stats`] is the agents' read-only tool: what this chat's sandbox costs, the other
//! sandboxes as one number (their row names never leave), the VM, the budget, the caps and
//! the PC, and a `hint` when something is near its limit. `seconds` (at most 30) samples that
//! long and answers the average and the peak.
//!
//! The rows (`targets`), the budget and the caps (S6.14) come from their owners; this only
//! measures. Read-only: Ask and Plan mode may call it.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::stats::{Meter, Point, Range, Snapshot, Source, Target, REUSE};
use super::vm::Budget;

pub const MAX_SECONDS: u64 = 30;
const NEAR: f64 = 0.9;
const LOW_PC_MB: u64 = 1024;

pub fn figures(meter: &Meter, src: &dyn Source, targets: &[Target], budget: Option<Budget>, args: &Value) -> Value {
    let now = Instant::now();
    let snap = meter.snapshot(src, targets, budget, true, now);
    let mut out = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    if let Some(name) = args["history_for"].as_str() {
        let Some(range) = Range::parse(args["range"].as_str().unwrap_or("10m")) else {
            return json!({"ok": false, "error": "range is 10m, 1h or 24h"});
        };
        out["history"] = json!(meter.history_range(name, range, now));
        out["range"] = json!(range.word());
        // ponytail: in memory only; persist when people ask for more than since-start.
        out["history_note"] = json!("kept in memory: it starts again when Ducky restarts");
    }
    out
}

/// The average and the peak over `points`.
fn over(points: &[Point], range: Range) -> Value {
    let n = points.len().max(1) as f64;
    json!({
        "range": range.word(),
        "points": points.len(),
        "cpu_percent": round1(points.iter().map(|p| p.cpu_percent).sum::<f64>() / n),
        "cpu_peak": points.iter().map(|p| p.cpu_percent).fold(0.0, f64::max),
        "memory_mb": (points.iter().map(|p| p.memory_mb).sum::<u64>() as f64 / n) as u64,
        "peak_mb": points.iter().map(|p| p.memory_mb).max().unwrap_or(0),
    })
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
            json!({
                "name": r.name,
                "kind": r.kind,
                "cpu_percent": round1(cpu.iter().sum::<f64>() / cpu.len().max(1) as f64),
                "cpu_peak": cpu.iter().copied().fold(0.0, f64::max),
                "memory_mb": mem.iter().sum::<u64>() / mem.len().max(1) as u64,
                "limit_mb": r.limit_mb,
                "peak_mb": r.peak_mb.max(mem.iter().copied().max().unwrap_or(0)),
            })
        })
        .collect();

    let sums = |s: &Snapshot| s.sandboxes.get(ask.sandbox).cloned().unwrap_or_default();
    let sandbox = json!({
        "cpu_percent": round1(cpu_snaps.iter().map(|s| sums(s).cpu_percent).sum::<f64>() / cpu_snaps.len() as f64),
        "memory_mb": (snaps.iter().map(|s| sums(s).memory_mb).sum::<u64>() as f64 / n) as u64,
        "peak_mb": snaps.iter().map(|s| sums(s).memory_mb).max().unwrap_or(0),
        "pids": sums(&last).pids,
    });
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
        json!({"sandbox": over(&meter.history_range(ask.sandbox, range, now), range), "rows": rows})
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
    use crate::sandbox::stats::tests::{p, set, Fake};
    use crate::sandbox::stats::Measure;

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
        assert!(out["history_note"].as_str().unwrap().contains("restarts"));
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
