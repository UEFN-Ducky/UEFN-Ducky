//! Tell the person while Ducky runs that their PC is nearly out of memory, before Ducky
//! dies of it (`frontend/low_memory.py`'s while-running warnings; since 1.2.534 nothing
//! started them, so 16 GB PCs with UEFN open crashed with no warning).
//!
//! Every [`EVERY_S`] this reads the PC's free memory and, only when it is about to warn,
//! the process list. Both come from the operating system: nothing here asks UEFN.
//! - a warning below [`WARN_GB`] free or [`WARN_SHARE`] of the PC's memory (whichever is
//!   higher), or when free memory fell by more than [`DROP_GB`] within [`DROP_WINDOW_S`]
//!   and is under [`DROP_UNDER_GB`], at most every [`WARN_EVERY_S`];
//! - a stronger alert below [`RUN_GB`], which never waits for the warning's quiet time and
//!   repeats at most every [`RUN_EVERY_S`].
//!
//! Each names the three programs using the most memory. Settings > General > PC memory
//! warnings (`pc_memory_warnings`) turns them off; the quiet times still run, so turning
//! them back on doesn't release a backlog.
//!
//! ponytail: Python also freed Ducky's own leftovers first and added a "UEFN grew" line
//! from the editor gateway; neither has a Rust port, and the second would ask UEFN.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::notify::{self, Alert};
use crate::proc::{Proc, Table};
use crate::store::pyjson::{float, truthy};

/// How often the PC's memory is read.
pub const EVERY_S: f64 = 30.0;
/// Critical: the stronger alert.
pub const RUN_GB: f64 = 0.7;
pub const RUN_EVERY_S: f64 = 1800.0;
pub const WARN_GB: f64 = 1.5;
/// Of the PC's total memory.
pub const WARN_SHARE: f64 = 0.10;
pub const WARN_EVERY_S: f64 = 600.0;
pub const DROP_GB: f64 = 2.0;
pub const DROP_WINDOW_S: f64 = 60.0;
pub const DROP_UNDER_GB: f64 = 4.0;
/// Linux: share of the last 10 s every task waited on memory (`/proc/pressure/memory`).
pub const PSI_FULL_PCT: f64 = 10.0;
pub const DUCKY_LABEL: &str = "UEFN Ducky + agents";
/// The tab that holds the switch; a click on a warning opens it.
pub const WARNINGS_TAB: &str = "General";
pub const WHERE_TO_TURN_OFF: &str = "Turn these warnings off in Settings > General.";
/// Windows' own memory accounting, not programs the person can close.
const NOT_PROGRAMS: [&str; 6] = ["system", "registry", "memory compression", "secure system", "idle", "system idle process"];
/// The usage event's only detail: how much was free, never which programs.
const FREE_BUCKETS: [(f64, &str); 5] = [(0.5, "under_0_5gb"), (1.0, "under_1gb"), (1.5, "under_1_5gb"), (2.0, "under_2gb"), (4.0, "under_4gb")];
const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// What one memory reading calls for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Warning {
    /// Under [`RUN_GB`]: the stronger alert.
    pub critical: bool,
    /// Fell fast (and isn't critical): the text says "and falling fast".
    pub falling: bool,
}

/// The RAM rules' memory between readings. Times are seconds on one monotonic clock.
#[derive(Default)]
pub struct Ram {
    last_alert: Option<f64>,
    last_warn: Option<f64>,
    recent: VecDeque<(f64, f64)>,
}

impl Ram {
    /// One reading: `free` and `total` GB at `now`; `stalled` is Linux memory pressure.
    /// A warning starts its quiet time even when the person turned warnings off.
    pub fn check(&mut self, now: f64, free: f64, total: Option<f64>, stalled: bool) -> Option<Warning> {
        let dropped = self.fast_drop(now, free) || stalled;
        let critical = free < RUN_GB;
        let quiet = |last: Option<f64>, every: f64| last.is_some_and(|at| now - at < every);
        if critical {
            if quiet(self.last_alert, RUN_EVERY_S) {
                return None;
            }
            self.last_alert = Some(now);
        } else if free < warn_below_gb(total) || dropped {
            if quiet(self.last_warn, WARN_EVERY_S) {
                return None;
            }
        } else {
            return None;
        }
        self.last_warn = Some(now);
        Some(Warning { critical, falling: dropped && !critical })
    }

    /// Free memory fell by more than [`DROP_GB`] within [`DROP_WINDOW_S`] and is under [`DROP_UNDER_GB`].
    fn fast_drop(&mut self, now: f64, free: f64) -> bool {
        while self.recent.front().is_some_and(|(at, _)| now - at > DROP_WINDOW_S) {
            self.recent.pop_front();
        }
        let peak = self.recent.iter().map(|(_, gb)| *gb).fold(free, f64::max);
        self.recent.push_back((now, free));
        free < DROP_UNDER_GB && peak - free > DROP_GB
    }
}

/// The warning level: [`WARN_GB`], or [`WARN_SHARE`] of the PC's memory when that is higher.
pub fn warn_below_gb(total: Option<f64>) -> f64 {
    WARN_GB.max(total.unwrap_or(0.0) * WARN_SHARE)
}

/// The usage event's bucket for `free` GB.
pub fn free_bucket(free: f64) -> &'static str {
    FREE_BUCKETS.iter().find(|(bound, _)| free < *bound).map_or("4gb_plus", |(_, label)| *label)
}

fn gb1(bytes: u64) -> f64 {
    (bytes as f64 / GB * 10.0).round_ties_even() / 10.0
}

/// A program's name as the person knows it: no ".exe", and UEFN for Unreal Editor for Fortnite.
fn program_name(name: &str) -> String {
    let cut = name.len().saturating_sub(4);
    let bare = if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".exe") { &name[..cut] } else { name };
    if bare.to_lowercase().starts_with("unrealeditorfortnite") {
        return "UEFN".into();
    }
    bare.to_string()
}

/// The nearest `Ducky-Launcher.exe` above `pid`: the window's WebView2 is its child, the
/// backend's sibling.
fn launcher_of(procs: &Table, pid: i64) -> Option<i64> {
    let mut at = procs.get(&pid)?.ppid;
    for _ in 0..16 {
        let proc: &Proc = procs.get(&at)?;
        if proc.name.eq_ignore_ascii_case("Ducky-Launcher.exe") {
            return Some(at);
        }
        if proc.ppid == at {
            return None;
        }
        at = proc.ppid;
    }
    None
}

/// The `n` programs holding the most private memory, `(name, GB)`. Ducky and everything it
/// started (the window, agent CLIs, the bridge) are one [`DUCKY_LABEL`] row; other programs
/// are summed by name.
pub fn biggest(procs: &Table, me: i64, n: usize) -> Vec<(String, f64)> {
    let root = launcher_of(procs, me).unwrap_or(me);
    let mine: HashSet<i64> = crate::proc::tree(procs, root).into_iter().collect();
    let mut order: Vec<(String, u64)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut add = |name: String, size: u64| match at.get(&name) {
        Some(&slot) => order[slot].1 += size,
        None => {
            at.insert(name.clone(), order.len());
            order.push((name, size));
        }
    };
    let mut ducky = 0u64;
    for (pid, proc) in procs {
        if mine.contains(pid) {
            ducky += proc.private;
        } else if !proc.name.is_empty() && !NOT_PROGRAMS.contains(&proc.name.to_lowercase().as_str()) {
            add(program_name(&proc.name), proc.private);
        }
    }
    if ducky > 0 {
        add(DUCKY_LABEL.into(), ducky);
    }
    // Stable: equal sizes keep their first-seen order.
    order.sort_by(|a, b| b.1.cmp(&a.1));
    order.into_iter().take(n).map(|(name, size)| (name, gb1(size))).collect()
}

/// "chrome 6.2 GB, UEFN 5.1 GB, UEFN Ducky + agents 1.8 GB".
pub fn names(rows: &[(String, f64)]) -> String {
    rows.iter().map(|(name, gb)| format!("{name} {gb} GB")).collect::<Vec<_>>().join(", ")
}

/// "Low RAM: 0.3 GB of 16 GB free" (the total left out when unknown).
pub fn ram_text(free: f64, total: Option<f64>) -> String {
    match total.filter(|total| *total > 0.0) {
        Some(total) => format!("Low RAM: {free:.1} GB of {total:.0} GB free"),
        None => format!("Low RAM: {free:.1} GB free"),
    }
}

/// The cause in one paragraph: "Low RAM: 1.1 GB of 16 GB free. Biggest users: …."
pub fn describe(free: f64, total: Option<f64>, falling: bool, rows: &[(String, f64)]) -> String {
    let mut text = ram_text(free, total) + if falling { " and falling fast." } else { "." };
    if !rows.is_empty() {
        text += &format!(" Biggest users: {}.", names(rows));
    }
    text
}

/// The alert for `warning`, with the switch's place at the end and a click opening its tab.
pub fn ram_alert(warning: Warning, cause: &str) -> Alert {
    let (status, advice) = if warning.critical {
        ("Your PC is almost out of RAM.", "Save your work in UEFN now, and close a program you don't need, or Ducky may close by itself.")
    } else {
        ("Your PC is running low on RAM.", "Save your work in UEFN, and close a program you don't need before RAM runs out.")
    };
    Alert {
        title: "UEFN Ducky".into(),
        status: status.into(),
        level: "error".into(),
        kind: "settings".into(),
        target_id: WARNINGS_TAB.into(),
        detail: format!("{cause} {advice} {WHERE_TO_TURN_OFF}"),
    }
}

/// Linux PSI: the PC spends [`PSI_FULL_PCT`] or more of its time with every task waiting on
/// memory. Always false elsewhere. Blocks (a file read).
#[allow(clippy::disallowed_methods)]
fn stalled() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    std::fs::read_to_string("/proc/pressure/memory").is_ok_and(|text| full_pressure(&text) >= PSI_FULL_PCT)
}

/// The `full avg10` percentage of a `/proc/pressure/memory` text, 0 when it has none.
fn full_pressure(text: &str) -> f64 {
    text.lines()
        .filter(|line| line.split_whitespace().next() == Some("full"))
        .flat_map(|line| line.split_whitespace())
        .find_map(|field| field.strip_prefix("avg10=")?.parse().ok())
        .unwrap_or(0.0)
}

/// The `pc_memory_warnings` setting; on unless the person turned it off (or it can't be read).
pub async fn warnings_on(api: &Api) -> bool {
    match crate::api::settings::load(api).await {
        Ok(settings) => {
            let on = settings.get("pc_memory_warnings");
            on.is_null() || truthy(on)
        }
        Err(_) => true,
    }
}

/// One reading of the PC's free and total memory (GB) and its memory pressure.
async fn read_ram() -> Option<(f64, Option<f64>, bool)> {
    tokio::task::spawn_blocking(|| {
        let beat = crate::api::reports::boot::memory_sample(None);
        let free = beat.get("free_gb").and_then(float)?;
        Some((free, beat.get("total_gb").and_then(float), stalled()))
    })
    .await
    .ok()
    .flatten()
}

async fn biggest_now() -> Vec<(String, f64)> {
    let me = i64::from(std::process::id());
    tokio::task::spawn_blocking(move || biggest(&crate::proc::table(), me, 3)).await.unwrap_or_default()
}

/// The warnings' own loop, started once per app start; its own timer.
pub fn start(api: Arc<Api>) {
    tokio::spawn(async move {
        let clock = Instant::now();
        let mut ram = Ram::default();
        let mut tick = tokio::time::interval(Duration::from_secs_f64(EVERY_S));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some((free, total, stalled)) = read_ram().await else { continue };
            let Some(warning) = ram.check(clock.elapsed().as_secs_f64(), free, total, stalled) else { continue };
            if !warnings_on(&api).await {
                continue;
            }
            let cause = describe(free, total, warning.falling, &biggest_now().await);
            notify::alert(&api, ram_alert(warning, &cause));
            let props: Map<String, Value> = Map::from_iter([("free".to_string(), json!(free_bucket(free)))]);
            crate::api::usage::track(&api, "low_memory.warned", &props).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: i64 = 51;

    fn proc(pid: i64, ppid: i64, name: &str, gb: f64) -> Proc {
        // Ducky started before everything it started.
        let started = if pid == 50 || pid == ME { 100.0 } else { 200.0 };
        Proc { pid, ppid, name: name.into(), private: (gb * GB) as u64, started, ..Default::default() }
    }

    fn pc_table() -> Table {
        [
            proc(50, 1, "Ducky-Launcher.exe", 0.1),
            proc(ME, 50, "Ducky-Backend.exe", 0.5),
            proc(9001, 50, "msedgewebview2.exe", 0.5),
            proc(9002, ME, "claude.exe", 0.4),
            proc(9003, 9002, "node.exe", 0.3),
            proc(5, 1, "Memory Compression", 9.0),
            proc(10, 1, "chrome.exe", 4.0),
            proc(11, 1, "chrome.exe", 2.2),
            proc(20, 1, "UnrealEditorFortnite-Win64-Shipping.EXE", 5.1),
            proc(30, 1, "Discord.exe", 0.9),
            proc(40, 1, "node.exe", 0.2),
        ]
        .into_iter()
        .map(|p| (p.pid, p))
        .collect()
    }

    const NAMES: &str = "chrome 6.2 GB, UEFN 5.1 GB, UEFN Ducky + agents 1.8 GB";

    /// The beats a test sends, 30 s apart unless it says otherwise; each returns what showed.
    struct Pc {
        ram: Ram,
        clock: f64,
        on: bool,
        shown: Vec<Alert>,
        counted: Vec<&'static str>,
    }

    impl Pc {
        fn new() -> Self {
            Pc { ram: Ram::default(), clock: 1000.0, on: true, shown: Vec::new(), counted: Vec::new() }
        }

        fn beat_after(&mut self, free: f64, after_s: f64) {
            self.clock += after_s;
            let Some(warning) = self.ram.check(self.clock, free, Some(16.0), false) else { return };
            if !self.on {
                return;
            }
            let rows = biggest(&pc_table(), ME, 3);
            self.shown.push(ram_alert(warning, &describe(free, Some(16.0), warning.falling, &rows)));
            self.counted.push(free_bucket(free));
        }

        fn beat(&mut self, free: f64) {
            self.beat_after(free, 30.0);
        }
    }

    #[test]
    fn ducky_and_everything_it_started_count_as_one_program() {
        // Launcher 0.1 + backend 0.5 + WebView2 0.5 + claude 0.4 + its node 0.3; the other node.exe stays apart.
        let rows = biggest(&pc_table(), ME, 5);
        assert_eq!(names(&rows), format!("{NAMES}, Discord 0.9 GB, node 0.2 GB"));
    }

    #[test]
    fn without_a_launcher_the_backend_itself_is_the_root() {
        let mut procs = pc_table();
        procs.remove(&50);
        procs.remove(&9001);
        // Backend 0.5 + claude 0.4 + node 0.3.
        assert_eq!(biggest(&procs, ME, 3)[2], (DUCKY_LABEL.to_string(), 1.2));
    }

    #[test]
    fn the_warning_level_is_1_5_gb_or_a_tenth_of_the_pc_whichever_is_higher() {
        assert_eq!(warn_below_gb(Some(16.0)), 1.6);
        assert_eq!(warn_below_gb(Some(8.0)), 1.5);
        assert_eq!(warn_below_gb(None), 1.5);
    }

    #[test]
    fn one_point_one_gb_free_on_16_gb_warns_and_says_to_save_in_uefn() {
        let mut pc = Pc::new();
        pc.beat(1.1);
        assert_eq!(pc.shown.len(), 1);
        let alert = &pc.shown[0];
        assert_eq!(alert.status, "Your PC is running low on RAM.");
        assert!(alert.detail.starts_with(&format!("Low RAM: 1.1 GB of 16 GB free. Biggest users: {NAMES}.")), "{}", alert.detail);
        assert!(alert.detail.contains("Save your work in UEFN"));
        assert_eq!(alert.level, "error");
        assert_eq!(pc.counted, ["under_1_5gb"]);
    }

    #[test]
    fn three_gb_free_does_not_warn() {
        let mut pc = Pc::new();
        pc.beat(3.0);
        pc.beat(3.0);
        assert!(pc.shown.is_empty() && pc.counted.is_empty());
    }

    #[test]
    fn a_fast_drop_from_6_to_3_5_gb_within_a_minute_warns() {
        let mut pc = Pc::new();
        pc.beat(6.0);
        pc.beat_after(3.5, 55.0);
        assert_eq!(pc.shown.len(), 1);
        assert!(pc.shown[0].detail.contains("falling fast"));
    }

    #[test]
    fn a_slow_drop_or_one_that_stays_above_4_gb_does_not_warn() {
        let mut pc = Pc::new();
        pc.beat(6.0);
        pc.beat_after(3.5, 90.0); // the 6 GB reading is older than DROP_WINDOW_S
        pc.beat(9.0);
        pc.beat(6.5); // fell 2.5 GB but is still over DROP_UNDER_GB
        assert!(pc.shown.is_empty());
    }

    #[test]
    fn a_repeat_warning_within_ten_minutes_stays_quiet() {
        let mut pc = Pc::new();
        pc.beat(1.1);
        pc.beat_after(1.0, 60.0);
        pc.beat_after(1.2, WARN_EVERY_S - 120.0);
        assert_eq!(pc.shown.len(), 1);
        pc.beat_after(1.2, 120.0);
        assert_eq!(pc.shown.len(), 2);
    }

    #[test]
    fn critical_still_fires_inside_the_ten_minutes() {
        let mut pc = Pc::new();
        pc.beat(1.1);
        pc.beat_after(0.5, 60.0);
        assert_eq!(pc.shown.len(), 2);
        assert_eq!(pc.shown[1].status, "Your PC is almost out of RAM.");
        assert!(pc.shown[1].detail.contains("Save your work in UEFN now"));
        assert_eq!(pc.counted.last(), Some(&"under_1gb"));
    }

    #[test]
    fn a_running_ducky_raises_one_critical_alert_per_half_hour_while_the_pc_is_full() {
        let mut pc = Pc::new();
        pc.beat(2.5);
        pc.beat(0.4);
        pc.beat_after(0.3, 60.0);
        assert_eq!(pc.shown.len(), 1);
        assert_eq!(pc.shown[0].status, "Your PC is almost out of RAM.");
        assert!(pc.shown[0].detail.contains("chrome 6.2 GB"));
        assert!(!pc.shown[0].detail.contains("falling fast"), "critical never says falling");
        pc.beat_after(0.3, RUN_EVERY_S);
        assert_eq!(pc.shown.len(), 2);
    }

    #[test]
    fn a_warning_says_where_to_turn_it_off_and_a_click_opens_that_tab() {
        // Nov 11 2026 feedback: PC resource notifications with no visible way to stop them.
        let mut pc = Pc::new();
        pc.beat(1.1);
        let alert = &pc.shown[0];
        assert!(alert.detail.ends_with("Turn these warnings off in Settings > General."));
        assert_eq!((alert.kind.as_str(), alert.target_id.as_str()), ("settings", "General"));
    }

    #[test]
    fn with_the_switch_off_no_warning_shows_and_no_backlog_follows() {
        let mut pc = Pc::new();
        pc.on = false;
        pc.beat(1.1);
        pc.beat_after(0.4, 60.0); // not even the critical one
        assert!(pc.shown.is_empty() && pc.counted.is_empty());
        pc.on = true; // back on: the quiet times kept running while it was off
        pc.beat(0.4);
        assert!(pc.shown.is_empty());
        pc.beat_after(0.4, RUN_EVERY_S);
        assert_eq!(pc.shown.last().map(|a| a.status.as_str()), Some("Your PC is almost out of RAM."));
    }

    #[test]
    fn memory_pressure_warns_like_a_fast_drop() {
        let mut ram = Ram::default();
        assert_eq!(ram.check(0.0, 3.0, Some(16.0), true), Some(Warning { critical: false, falling: true }));
        assert_eq!(full_pressure("some avg10=30.00 avg60=1 avg300=0 total=1\nfull avg10=12.50 avg60=0 avg300=0 total=0\n"), 12.5);
        assert_eq!(full_pressure("some avg10=30.00 avg60=1 avg300=0 total=1\n"), 0.0);
    }

    #[test]
    fn the_text_leaves_out_what_it_does_not_know() {
        assert_eq!(ram_text(0.34, None), "Low RAM: 0.3 GB free");
        assert_eq!(describe(1.2, Some(16.0), false, &[]), "Low RAM: 1.2 GB of 16 GB free.");
    }

    #[test]
    fn the_usage_event_carries_only_the_free_memory_bucket() {
        assert_eq!(free_bucket(0.3), "under_0_5gb");
        assert_eq!(free_bucket(1.1), "under_1_5gb");
        assert_eq!(free_bucket(3.9), "under_4gb");
        assert_eq!(free_bucket(12.0), "4gb_plus");
    }
}
