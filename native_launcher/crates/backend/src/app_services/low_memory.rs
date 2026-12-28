//! Tell the person while Ducky runs that their PC is nearly out of memory, before Ducky
//! dies of it (`frontend/low_memory.py`'s while-running warnings; since 1.2.534 nothing
//! started them, so 16 GB PCs with UEFN open crashed with no warning).
//!
//! Every [`EVERY_S`] this reads what the PC has left and, only when it is about to warn,
//! the process list. Both come from the operating system: nothing here asks UEFN.
//! - a warning below [`WARN_GB`] free or [`WARN_SHARE`] of the PC's memory (whichever is
//!   higher), or when free memory fell by more than [`DROP_GB`] within [`DROP_WINDOW_S`]
//!   and is under [`DROP_UNDER_GB`], at most every [`WARN_EVERY_S`];
//! - a stronger alert below [`RUN_GB`], which never waits for the warning's quiet time and
//!   repeats at most every [`RUN_EVERY_S`].
//!
//! Each names the three programs using the most memory.
//!
//! What is left is the shorter of two ([`Left`]): free RAM, and what the system may still
//! promise to programs. Dec 28 2026: UEFN had 48 GB promised and 2 GB in RAM, so 26 GB of RAM
//! looked free while programs ended for lack of memory, with no warning.
//!
//! Graphics memory (`frontend/gpu_memory.py` and `check_gpu`): when the main card is
//! [`GPU_FULL_SHARE`] full, one calm alert per spell says who fills it (UEFN, usually) and
//! how little Ducky holds. A spell ends only after [`GPU_CALM_S`] under [`GPU_CALM_SHARE`],
//! and alerts are at least [`GPU_EVERY_S`] apart. Each spell counts `pc.gpu_full`, muted or
//! not. [`gpu_read`] is the one measurement: `busy_pc` reads the card with it too.
//!
//! Settings > General > PC memory warnings (`pc_memory_warnings`) turns both off; the quiet
//! times still run, so turning them back on doesn't release a backlog.
//!
//! Below the warning level Ducky first frees its own leftovers ([`Leftovers`]: once per low
//! spell, at most every [`FREE_EVERY_S`]; self-care's `free_ducky_memory`, never a running
//! turn or UEFN) and warns only when that wasn't enough, saying what it freed.
//!
//! ponytail: Python also added a "UEFN grew" line from the editor gateway; it would ask
//! UEFN, so it stays out. Linux reads only amdgpu's sysfs files (Python also asked NVIDIA's
//! NVML).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::reports::boot::window_of;
use crate::api::Api;
use crate::notify::{self, Alert};
use crate::proc::Table;
use crate::store::pyjson::truthy;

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
/// Promises are short under this share of their limit: Windows makes its own page file bigger
/// from there on, so what stays under it can't grow any more.
pub const PROMISE_SHARE: f64 = 0.10;
/// Linux: share of the last 10 s every task waited on memory (`/proc/pressure/memory`).
pub const PSI_FULL_PCT: f64 = 10.0;
pub const DUCKY_LABEL: &str = "UEFN Ducky + agents";
const UEFN_LABEL: &str = "UEFN";
/// The tab that holds the switch; a click on a warning opens it.
pub const WARNINGS_TAB: &str = "General";
pub const WHERE_TO_TURN_OFF: &str = "Turn these warnings off in Settings > General.";
/// Windows' own memory accounting, not programs the person can close.
const NOT_PROGRAMS: [&str; 6] = ["system", "registry", "memory compression", "secure system", "idle", "system idle process"];
/// The usage event's only detail: how much was free, never which programs.
const FREE_BUCKETS: [(f64, &str); 5] = [(0.5, "under_0_5gb"), (1.0, "under_1gb"), (1.5, "under_1_5gb"), (2.0, "under_2gb"), (4.0, "under_4gb")];
const GB: f64 = 1024.0 * 1024.0 * 1024.0;
/// Of the card's dedicated memory: full, and one alert per spell.
pub const GPU_FULL_SHARE: f64 = 0.90;
/// Nov 18 2026: a dip to 89% and back to 92% alerted again. The spell ends only after
/// GPU_CALM_S under GPU_CALM_SHARE.
pub const GPU_CALM_SHARE: f64 = 0.80;
pub const GPU_CALM_S: f64 = 300.0;
pub const GPU_EVERY_S: f64 = 1800.0;
pub const GPU_TITLE: &str = "UEFN is nearly out of graphics memory";
/// Ducky frees its own leftovers at most this often, and once per low spell.
pub const FREE_EVERY_S: f64 = 300.0;

/// When Ducky last freed its own leftovers, between readings (`_free_own_leftovers`).
#[derive(Default)]
pub struct Leftovers {
    last: Option<f64>,
    this_spell: bool,
}

impl Leftovers {
    /// True when this reading should free them: under the warning level, the first time in
    /// this low spell and [`FREE_EVERY_S`] after the last time. Back above it, the spell ends.
    pub fn due(&mut self, now: f64, free: f64, total: Option<f64>) -> bool {
        if free >= warn_below_gb(total) {
            self.this_spell = false;
            return false;
        }
        if self.this_spell || self.last.is_some_and(|at| now - at < FREE_EVERY_S) {
            return false;
        }
        self.this_spell = true;
        self.last = Some(now);
        true
    }
}

/// Self-care's answer freed something (`did` names a part, or memory came back).
pub fn freed_any(freed: &Value) -> bool {
    freed["did"].as_array().is_some_and(|did| !did.is_empty()) || freed["freed_mb"].as_f64().unwrap_or(0.0) > 0.0
}

/// `_freed_text`: "Ducky already freed 1.4 GB (2 leftover bridges, 3 idle terminals). ", or
/// "" when it freed nothing worth saying.
pub fn freed_text(freed: &Value) -> String {
    let did: Vec<String> = freed["did"].as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect();
    let mb = freed["freed_mb"].as_f64().unwrap_or(0.0);
    if did.is_empty() && mb < 50.0 {
        return String::new();
    }
    let amount = if mb >= 50.0 { format!(" {:.1} GB", mb / 1024.0) } else { String::new() };
    let parts = if did.is_empty() { String::new() } else { format!(" ({})", did.join(", ")) };
    format!("Ducky already freed{amount}{parts}. ")
}

/// Ducky's own leftovers freed (self-care's `free_ducky_memory`); its answer, `null` on a failure.
async fn free_leftovers(api: &Arc<Api>) -> Value {
    let args = Map::from_iter([("action".to_string(), json!("free_ducky_memory"))]);
    crate::api::health::ducky_self_care_run(Arc::clone(api), args).await.unwrap_or(Value::Null)
}

/// What one memory reading calls for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Warning {
    /// Under [`RUN_GB`]: the stronger alert.
    pub critical: bool,
    /// Fell fast (and isn't critical): the text says "and falling fast".
    pub falling: bool,
}

/// What the PC has left, in GB: RAM, and what the system may still promise to programs (RAM
/// and page file). A program takes its promise when it asks, used or not; without any left,
/// programs end while RAM still looks free.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Left {
    pub ram: f64,
    pub total: Option<f64>,
    /// `(left, limit)`; None where the system keeps no limit.
    pub promise: Option<(f64, f64)>,
}

impl Left {
    /// `(left, limit)` of the promises when the PC runs out of them before RAM.
    pub fn promised(&self) -> Option<(f64, f64)> {
        self.promise.filter(|(left, limit)| *left < self.ram && *left < limit * PROMISE_SHARE)
    }

    /// The shorter of the two.
    pub fn free(&self) -> f64 {
        self.promised().map_or(self.ram, |(left, _)| left)
    }
}

/// Promises count from the second short reading in a row, under [`RUN_GB`] at once: Windows
/// needs a moment to make its page file bigger.
#[derive(Default)]
pub struct Promises {
    short: bool,
}

impl Promises {
    /// `left` with its promises only when they count.
    pub fn settled(&mut self, left: Left) -> Left {
        let short = left.promised().map(|(free, _)| free).filter(|free| *free < warn_below_gb(left.total));
        let before = std::mem::replace(&mut self.short, short.is_some());
        let counts = short.is_some_and(|free| before || free < RUN_GB);
        Left { promise: left.promise.filter(|_| counts), ..left }
    }
}

/// The RAM rules' memory between readings. Times are seconds on one monotonic clock.
#[derive(Default)]
pub struct Ram {
    last_alert: Option<f64>,
    last_warn: Option<f64>,
    recent: VecDeque<(f64, f64)>,
}

impl Ram {
    /// One reading at `now`; `stalled` is Linux memory pressure. Only RAM falls fast.
    /// A warning starts its quiet time even when the person turned warnings off.
    pub fn check(&mut self, now: f64, left: &Left, stalled: bool) -> Option<Warning> {
        let dropped = self.fast_drop(now, left.ram) || stalled;
        let free = left.free();
        let critical = free < RUN_GB;
        let quiet = |last: Option<f64>, every: f64| last.is_some_and(|at| now - at < every);
        if critical {
            if quiet(self.last_alert, RUN_EVERY_S) {
                return None;
            }
            self.last_alert = Some(now);
        } else if free < warn_below_gb(left.total) || dropped {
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

/// The PC's `(free, total)` memory in GB from the OS; None when it can't be read.
pub fn ram_gb() -> Option<(f64, f64)> {
    match crate::proc::memory() {
        (0, _) => None,
        (total, free) => Some((free as f64 / GB, total as f64 / GB)),
    }
}

/// What the PC has left, from the OS; None when RAM can't be read. The one reading: a team
/// member's turn start (`api/health_admission.rs`) and the launcher's start use it too. Blocks.
pub fn left() -> Option<Left> {
    let (ram, total) = ram_gb()?;
    Some(Left { ram, total: Some(total), promise: crate::api::reports::boot::promise_left_gb() })
}

/// The usage event's bucket for `free` GB.
pub fn free_bucket(free: f64) -> &'static str {
    FREE_BUCKETS.iter().find(|(bound, _)| free < *bound).map_or("4gb_plus", |(_, label)| *label)
}

fn round_to(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round_ties_even() / scale
}

fn gb1(bytes: u64) -> f64 {
    round_to(bytes as f64 / GB, 1)
}

fn strip_exe(name: &str) -> &str {
    let cut = name.len().saturating_sub(4);
    if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".exe") {
        &name[..cut]
    } else {
        name
    }
}

/// A program's name as the person knows it: no ".exe", and UEFN for Unreal Editor for Fortnite.
fn program_name(name: &str) -> String {
    let bare = strip_exe(name);
    if bare.to_lowercase().starts_with("unrealeditorfortnite") {
        return UEFN_LABEL.into();
    }
    bare.to_string()
}

/// The `n` programs holding the most private memory, `(name, GB)`. Ducky and what runs for it
/// (the window, agent CLIs, the bridge) are one [`DUCKY_LABEL`] row; other programs are summed
/// by name, UEFN too when it was opened from Ducky.
pub fn biggest(procs: &Table, me: i64, n: usize) -> Vec<(String, f64)> {
    // The window, not the backend: its WebView2 is the backend's sibling.
    let root = window_of(procs, me).unwrap_or(me);
    let mine: HashSet<i64> = crate::proc::own_tree(procs, root).into_iter().collect();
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

/// "Programs have reserved almost all of this PC's memory: 4.1 GB of 84 GB left".
pub fn promise_text(left: f64, limit: f64) -> String {
    format!("Programs have reserved almost all of this PC's memory: {left:.1} GB of {limit:.0} GB left")
}

/// The cause in one paragraph, by what is short: "Low RAM: 1.1 GB of 16 GB free. Biggest
/// users: …."
pub fn describe(left: &Left, falling: bool, rows: &[(String, f64)]) -> String {
    let short = left.promised().map_or_else(|| ram_text(left.ram, left.total), |(free, limit)| promise_text(free, limit));
    let mut text = short + if falling { " and falling fast." } else { "." };
    if !rows.is_empty() {
        text += &format!(" Biggest users: {}.", names(rows));
    }
    text
}

/// The alert for `warning`: `freed` ([`freed_text`]), the cause, what to do, and the switch's
/// place at the end; a click opens its tab. UEFN gives a promise back only when it closes
/// (moving it out of RAM doesn't), so when it holds the most, the advice says so.
pub fn ram_alert(warning: Warning, left: &Left, rows: &[(String, f64)], freed: &str) -> Alert {
    let uefn = rows.first().is_some_and(|(name, _)| name == UEFN_LABEL);
    let (status, advice) = match (left.promised().is_some(), warning.critical) {
        (false, true) => ("Your PC is almost out of RAM.", "Save your work in UEFN now, and close a program you don't need, or Ducky may close by itself."),
        (false, false) => ("Your PC is running low on RAM.", "Save your work in UEFN, and close a program you don't need before RAM runs out."),
        (true, true) if uefn => ("Your PC is almost out of memory.", "Save your work in UEFN now, then close UEFN and open it again, or programs may close by themselves. Only that gives its memory back."),
        (true, false) if uefn => ("Your PC is running out of memory.", "Save your work in UEFN, then close UEFN and open it again. Only that gives its memory back."),
        (true, true) => ("Your PC is almost out of memory.", "Save your work now, and close a program you don't need, or programs may close by themselves."),
        (true, false) => ("Your PC is running out of memory.", "Save your work, and close a program you don't need before memory runs out."),
    };
    let cause = freed.to_string() + &describe(left, warning.falling, rows);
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

/// One spell of a full graphics card, between readings.
#[derive(Default)]
pub struct GpuSpell {
    warned: bool,
    calm_since: Option<f64>,
    last_alert: Option<f64>,
}

impl GpuSpell {
    /// One reading of how full the card is (`None`: unknown). True when a new spell began:
    /// count it, and alert when [`GpuSpell::may_alert`] says so.
    pub fn check(&mut self, now: f64, share: Option<f64>) -> bool {
        let Some(share) = share else { return false };
        if share < GPU_FULL_SHARE {
            if share < GPU_CALM_SHARE {
                let since = *self.calm_since.get_or_insert(now);
                if now - since >= GPU_CALM_S {
                    self.warned = false;
                }
            } else {
                self.calm_since = None;
            }
            return false;
        }
        self.calm_since = None;
        !std::mem::replace(&mut self.warned, true)
    }

    /// At most one alert every [`GPU_EVERY_S`]; true takes the slot.
    pub fn may_alert(&mut self, now: f64) -> bool {
        if self.last_alert.is_some_and(|at| now - at < GPU_EVERY_S) {
            return false;
        }
        self.last_alert = Some(now);
        true
    }
}

/// The main graphics card as the OS reports it: dedicated memory, the OS budget, what is in
/// use, and each program's share where the OS splits it (`(pid, bytes)`, first seen first).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuRaw {
    pub name: String,
    pub dedicated: u64,
    pub budget: u64,
    pub used: Option<u64>,
    pub per_pid: Vec<(i64, u64)>,
}

/// `gpu_memory.read`'s answer from a raw reading: `{adapter, total_gb, budget_gb, used_gb,
/// share, ducky_gb, top: [{name, gb}]}`; None when the card's use is unknown. Ducky's share
/// is its own tree's (another app's WebView2 is not Ducky).
pub fn gpu_info(raw: &GpuRaw, procs: &Table, me: i64, top: usize) -> Option<Value> {
    let summed: u64 = raw.per_pid.iter().map(|(_, size)| size).sum();
    let used = raw.used.filter(|used| *used > 0).or(Some(summed).filter(|sum| *sum > 0))?;
    if raw.dedicated == 0 {
        return None;
    }
    let mine: HashSet<i64> =
        if raw.per_pid.is_empty() { HashSet::new() } else { crate::proc::own_tree(procs, window_of(procs, me).unwrap_or(me)).into_iter().collect() };
    let ducky: u64 = raw.per_pid.iter().filter(|(pid, _)| mine.contains(pid)).map(|(_, size)| size).sum();
    let mut order: Vec<(String, u64)> = Vec::new();
    for (pid, size) in &raw.per_pid {
        let name = procs.get(pid).map(|proc| strip_exe(&proc.name).to_string()).filter(|name| !name.is_empty()).unwrap_or_else(|| format!("pid {pid}"));
        match order.iter_mut().find(|(have, _)| *have == name) {
            Some(row) => row.1 += size,
            None => order.push((name, *size)),
        }
    }
    order.sort_by(|a, b| b.1.cmp(&a.1));
    let rows: Vec<Value> = order.into_iter().take(top).map(|(name, size)| json!({"name": name, "gb": gb1(size)})).collect();
    Some(json!({
        "adapter": raw.name,
        "total_gb": gb1(raw.dedicated),
        "budget_gb": gb1(raw.budget),
        "used_gb": gb1(used),
        "share": round_to(used as f64 / raw.dedicated as f64, 3),
        "ducky_gb": round_to(ducky as f64 / GB, 2),
        "top": rows,
    }))
}

/// How full the card is (0..1) in a [`gpu_info`] answer.
pub fn gpu_share(info: &Value) -> Option<f64> {
    info.get("share").and_then(Value::as_f64)
}

/// (title, body), the body under 160 characters: "UEFN 7.1 of 8 GB dedicated (Ducky 0.1 GB).
/// Lower Engine Scalability or unload regions." (the top user first, UEFN by that name).
pub fn gpu_describe(info: &Value) -> (String, String) {
    let lead = info["top"].get(0).unwrap_or(&Value::Null);
    let name = lead["name"].as_str().unwrap_or_default();
    let uefn = name.to_lowercase().starts_with("unrealeditor");
    let who: String = if uefn { "UEFN".into() } else if name.is_empty() { "Graphics".into() } else { name.chars().take(30).collect() };
    let gb = lead["gb"].as_f64().filter(|gb| *gb != 0.0).or_else(|| info["used_gb"].as_f64()).unwrap_or(0.0);
    let total = info["total_gb"].as_f64().unwrap_or(0.0);
    let ducky = info["ducky_gb"].as_f64().unwrap_or(0.0);
    let fix = if uefn { "Lower Engine Scalability or unload regions." } else { "Close games, video or 3D browser tabs." };
    (GPU_TITLE.into(), format!("{who} {gb} of {total} GB dedicated (Ducky {ducky:.1} GB). {fix}"))
}

/// The calm graphics-memory alert (level info, never the red error).
pub fn gpu_alert(info: &Value) -> Alert {
    let (title, body) = gpu_describe(info);
    Alert {
        title,
        status: "Graphics memory is almost full.".into(),
        level: "info".into(),
        kind: "settings".into(),
        target_id: WARNINGS_TAB.into(),
        detail: format!("{body} Save in UEFN. {WHERE_TO_TURN_OFF}"),
    }
}

/// The main card read from the OS (DXGI and the GPU performance counters on Windows,
/// amdgpu's sysfs files on Linux). Never asks UEFN. Blocks.
#[cfg(windows)]
pub fn gpu_raw() -> Option<GpuRaw> {
    win::raw()
}

/// The main card read from the OS (amdgpu's sysfs files on Linux). Blocks.
#[cfg(not(windows))]
pub fn gpu_raw() -> Option<GpuRaw> {
    if cfg!(target_os = "linux") {
        amd_raw(std::path::Path::new("/sys/class/drm"))
    } else {
        None
    }
}

/// [`gpu_raw`] as [`gpu_info`] gives it, with the process list read only when the OS split
/// the card by program. The one graphics measurement (this file and `busy_pc`). Blocks.
pub fn gpu_read() -> Option<Value> {
    let raw = gpu_raw()?;
    let procs = if raw.per_pid.is_empty() { Table::new() } else { crate::proc::table() };
    gpu_info(&raw, &procs, i64::from(std::process::id()), 3)
}

/// The amdgpu card with the most VRAM under `drm` (`card*/device/mem_info_vram_{total,used}`);
/// no per-program split.
#[allow(clippy::disallowed_methods)]
#[cfg_attr(windows, allow(dead_code))]
fn amd_raw(drm: &std::path::Path) -> Option<GpuRaw> {
    let mut cards: Vec<std::path::PathBuf> = std::fs::read_dir(drm)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("card"))
        .map(|entry| entry.path())
        .collect();
    cards.sort();
    let number = |path: std::path::PathBuf| std::fs::read_to_string(path).ok()?.trim().parse::<u64>().ok();
    let mut best: Option<GpuRaw> = None;
    for card in cards {
        let device = card.join("device");
        let (Some(total), Some(used)) = (number(device.join("mem_info_vram_total")), number(device.join("mem_info_vram_used"))) else { continue };
        if total > 0 && best.as_ref().is_none_or(|best| total > best.dedicated) {
            let name = format!("AMD {}", card.file_name().unwrap_or_default().to_string_lossy());
            // The card's own total stands in for Windows' OS budget (Linux keeps none).
            best = Some(GpuRaw { name, dedicated: total, budget: total, used: Some(used), per_pid: Vec::new() });
        }
    }
    best
}

/// Windows' own numbers for the main card: DXGI names it (most dedicated memory, not a
/// software adapter) with its LUID and OS budget; the "GPU Adapter Memory" and "GPU Process
/// Memory" performance counters (Dedicated Usage) of that LUID give the PC-wide use and each
/// program's share. Plain FFI on dxgi.dll and pdh.dll, as `gpu_memory.py` called them.
#[cfg(windows)]
#[allow(dead_code, non_snake_case)]
mod win {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::LazyLock;

    use regex::Regex;

    use super::GpuRaw;

    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);
    const IID_FACTORY1: Guid = Guid(0x770a_ae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
    const IID_ADAPTER3: Guid = Guid(0x6459_67a4, 0x1392, 0x4310, [0xa7, 0x98, 0x80, 0x53, 0xce, 0x3e, 0x93, 0xfd]);
    const SOFTWARE_ADAPTER: u32 = 2;
    const PDH_FMT_LARGE: u32 = 0x400;

    /// `DXGI_ADAPTER_DESC1`.
    #[repr(C)]
    struct AdapterDesc1 {
        description: [u16; 128],
        vendor: u32,
        device: u32,
        subsys: u32,
        revision: u32,
        dedicated_video: usize,
        dedicated_system: usize,
        shared_system: usize,
        luid_low: u32,
        luid_high: i32,
        flags: u32,
    }

    /// `DXGI_QUERY_VIDEO_MEMORY_INFO`.
    #[repr(C)]
    #[derive(Default)]
    struct MemoryInfo {
        budget: u64,
        usage: u64,
        available: u64,
        reservation: u64,
    }

    /// `PDH_FMT_COUNTERVALUE_ITEM_W` read as a large value.
    #[repr(C)]
    struct FmtItem {
        name: *const u16,
        status: u32,
        large: i64,
    }

    #[link(name = "dxgi")]
    extern "system" {
        fn CreateDXGIFactory1(riid: *const Guid, factory: *mut *mut c_void) -> i32;
    }

    #[link(name = "pdh")]
    extern "system" {
        fn PdhOpenQueryW(source: *const u16, user: usize, query: *mut *mut c_void) -> u32;
        fn PdhAddEnglishCounterW(query: *mut c_void, path: *const u16, user: usize, counter: *mut *mut c_void) -> u32;
        fn PdhCollectQueryData(query: *mut c_void) -> u32;
        fn PdhGetFormattedCounterArrayW(counter: *mut c_void, format: u32, size: *mut u32, count: *mut u32, items: *mut FmtItem) -> u32;
        fn PdhCloseQuery(query: *mut c_void) -> u32;
    }

    type QueryFn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type EnumFn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
    type DescFn = unsafe extern "system" fn(*mut c_void, *mut AdapterDesc1) -> i32;
    type MemoryFn = unsafe extern "system" fn(*mut c_void, u32, i32, *mut MemoryInfo) -> i32;

    /// Slot `index` of a live COM object's vtable.
    unsafe fn slot(obj: *mut c_void, index: usize) -> *const c_void {
        let vtable = *(obj as *const *const *const c_void);
        *vtable.add(index)
    }

    unsafe fn release(obj: *mut c_void) {
        if !obj.is_null() {
            let release = std::mem::transmute::<*const c_void, ReleaseFn>(slot(obj, 2));
            release(obj);
        }
    }

    struct Adapter {
        name: String,
        dedicated: u64,
        budget: u64,
        luid: String,
    }

    /// The main hardware adapter: IDXGIFactory1::EnumAdapters1 (slot 12), GetDesc1 (10),
    /// IDXGIAdapter3::QueryVideoMemoryInfo (14, node 0, the local segment).
    fn adapter() -> Option<Adapter> {
        // SAFETY: each object is used only while its own reference is held, and released once.
        unsafe {
            let mut factory = null_mut();
            if CreateDXGIFactory1(&IID_FACTORY1, &mut factory) != 0 || factory.is_null() {
                return None;
            }
            let enum_adapters = std::mem::transmute::<*const c_void, EnumFn>(slot(factory, 12));
            let mut best: Option<Adapter> = None;
            for index in 0..8 {
                let mut adapter = null_mut();
                if enum_adapters(factory, index, &mut adapter) != 0 || adapter.is_null() {
                    break;
                }
                let mut desc: AdapterDesc1 = std::mem::zeroed();
                let get_desc = std::mem::transmute::<*const c_void, DescFn>(slot(adapter, 10));
                let bigger = |dedicated: u64| best.as_ref().is_none_or(|best| dedicated > best.dedicated);
                if get_desc(adapter, &mut desc) == 0 && desc.flags & SOFTWARE_ADAPTER == 0 && bigger(desc.dedicated_video as u64) {
                    let mut budget = 0;
                    let mut adapter3 = null_mut();
                    let query = std::mem::transmute::<*const c_void, QueryFn>(slot(adapter, 0));
                    if query(adapter, &IID_ADAPTER3, &mut adapter3) == 0 && !adapter3.is_null() {
                        let mut info = MemoryInfo::default();
                        let memory = std::mem::transmute::<*const c_void, MemoryFn>(slot(adapter3, 14));
                        if memory(adapter3, 0, 0, &mut info) == 0 {
                            budget = info.budget;
                        }
                        release(adapter3);
                    }
                    let len = desc.description.iter().position(|c| *c == 0).unwrap_or(desc.description.len());
                    best = Some(Adapter {
                        name: String::from_utf16_lossy(&desc.description[..len]),
                        dedicated: desc.dedicated_video as u64,
                        budget,
                        luid: format!("luid_0x{:08x}_0x{:08x}", desc.luid_high as u32, desc.luid_low),
                    });
                }
                release(adapter);
            }
            release(factory);
            best
        }
    }

    /// Each instance's value of one wildcard counter, in the order PDH lists them.
    fn counter_values(path: &str) -> Vec<(String, i64)> {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut out = Vec::new();
        // SAFETY: the query lives until PdhCloseQuery; the array buffer is 8-byte aligned and
        // as large as PDH asked for; names point into that buffer.
        unsafe {
            let mut query = null_mut();
            if PdhOpenQueryW(null(), 0, &mut query) != 0 {
                return out;
            }
            let mut counter = null_mut();
            if PdhAddEnglishCounterW(query, wide.as_ptr(), 0, &mut counter) == 0 && PdhCollectQueryData(query) == 0 {
                let (mut size, mut count) = (0u32, 0u32);
                PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, null_mut());
                if size > 0 {
                    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
                    let items = buf.as_mut_ptr().cast::<FmtItem>();
                    if PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, items) == 0 {
                        for index in 0..count as usize {
                            let item = &*items.add(index);
                            // PDH_CSTATUS_VALID_DATA, PDH_CSTATUS_NEW_DATA.
                            if !item.name.is_null() && item.status <= 1 {
                                let len = (0..).take_while(|at| *item.name.add(*at) != 0).count();
                                out.push((String::from_utf16_lossy(std::slice::from_raw_parts(item.name, len)), item.large));
                            }
                        }
                    }
                }
            }
            PdhCloseQuery(query);
        }
        out
    }

    static PROCESS_INSTANCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^pid_(\d+)_(luid_0x[0-9a-f]+_0x[0-9a-f]+)").expect("instance pattern"));

    /// (the adapter's dedicated use, each program's) on the adapter with this LUID.
    fn counters(luid: &str) -> (Option<u64>, Vec<(i64, u64)>) {
        let adapter: i64 = counter_values(r"\GPU Adapter Memory(*)\Dedicated Usage")
            .into_iter()
            .filter(|(name, _)| name.to_lowercase().starts_with(luid))
            .map(|(_, value)| value)
            .sum();
        let mut per_pid: Vec<(i64, u64)> = Vec::new();
        for (name, value) in counter_values(r"\GPU Process Memory(*)\Dedicated Usage") {
            let name = name.to_lowercase();
            let Some(hit) = PROCESS_INSTANCE.captures(&name) else { continue };
            let (Ok(pid), Ok(size)) = (hit[1].parse::<i64>(), u64::try_from(value)) else { continue };
            if &hit[2] != luid || size == 0 {
                continue;
            }
            match per_pid.iter_mut().find(|(have, _)| *have == pid) {
                Some(row) => row.1 += size,
                None => per_pid.push((pid, size)),
            }
        }
        (u64::try_from(adapter).ok().filter(|used| *used > 0), per_pid)
    }

    pub fn raw() -> Option<GpuRaw> {
        let adapter = adapter().filter(|adapter| adapter.dedicated > 0)?;
        let (used, per_pid) = counters(&adapter.luid);
        Some(GpuRaw { name: adapter.name, dedicated: adapter.dedicated, budget: adapter.budget, used, per_pid })
    }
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

/// One reading of what the PC has left and its memory pressure.
async fn read_left() -> Option<(Left, bool)> {
    tokio::task::spawn_blocking(|| Some((left()?, stalled()))).await.ok().flatten()
}

async fn biggest_now() -> Vec<(String, f64)> {
    let me = i64::from(std::process::id());
    tokio::task::spawn_blocking(move || biggest(&crate::proc::table(), me, 3)).await.unwrap_or_default()
}

/// Graphics memory first (as Python did): one count per spell, one calm alert when allowed.
async fn check_gpu(api: &Api, spell: &mut GpuSpell, now: f64) {
    let info = tokio::task::spawn_blocking(gpu_read).await.ok().flatten();
    let Some(info) = info.filter(|info| spell.check(now, gpu_share(info))) else { return };
    let on = warnings_on(api).await;
    crate::api::usage_events::gpu_full(api, &info, !on).await;
    if on && spell.may_alert(now) {
        notify::alert(api, gpu_alert(&info));
    }
}

/// The warnings' own loop, started once per app start; its own timer.
pub fn start(api: Arc<Api>) {
    tokio::spawn(async move {
        let clock = Instant::now();
        let (mut ram, mut promises, mut spell, mut leftovers) = (Ram::default(), Promises::default(), GpuSpell::default(), Leftovers::default());
        let mut tick = tokio::time::interval(Duration::from_secs_f64(EVERY_S));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            check_gpu(&api, &mut spell, clock.elapsed().as_secs_f64()).await;
            let Some((reading, stalled)) = read_left().await else { continue };
            let mut left = promises.settled(reading);
            let mut freed = Value::Null;
            if leftovers.due(clock.elapsed().as_secs_f64(), left.free(), left.total) {
                freed = free_leftovers(&api).await;
                if freed_any(&freed) {
                    if let Some((again, _)) = read_left().await {
                        left = Left { promise: again.promise.filter(|_| left.promise.is_some()), ..again };
                    }
                    if left.free() >= warn_below_gb(left.total) {
                        continue; // Ducky's own leftovers were enough: nothing to tell the person
                    }
                }
            }
            let Some(warning) = ram.check(clock.elapsed().as_secs_f64(), &left, stalled) else { continue };
            if !warnings_on(&api).await {
                continue;
            }
            notify::alert(&api, ram_alert(warning, &left, &biggest_now().await, &freed_text(&freed)));
            let props: Map<String, Value> = Map::from_iter([("free".to_string(), json!(free_bucket(left.free())))]);
            crate::api::usage::track(&api, "low_memory.warned", &props).await;
        }
    });
}

/// The launcher asks before a start when memory is short, and hands the answer to the run it
/// starts: the backend is the one that counts usage.
pub const START_ANSWER_ENV: &str = "DUCKY_LOW_MEMORY_START";
/// `cancel` starts no run, so no run ever carries it.
const START_ANSWERS: [&str; 3] = ["retry", "continue", "auto"];
static START_COUNTED: AtomicBool = AtomicBool::new(false);

/// This run's answer to the start's low-memory question as `pc.low_memory_start`, once per run.
pub async fn count_start_answer(api: &Api) {
    count_answer(api, std::env::var(START_ANSWER_ENV).ok().as_deref(), &START_COUNTED).await;
}

/// True when `said` was counted: a known answer, the first time.
async fn count_answer(api: &Api, said: Option<&str>, counted: &AtomicBool) -> bool {
    let Some(answer) = said.map(str::trim).filter(|said| START_ANSWERS.contains(said)) else { return false };
    if counted.swap(true, Ordering::SeqCst) {
        return false;
    }
    crate::api::usage_events::low_memory_start(api, answer).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::Proc;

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

    /// A 16 GB PC with `ram` GB free and no limit on promises.
    fn ram_left(ram: f64) -> Left {
        Left { ram, total: Some(16.0), promise: None }
    }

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
            let Some(warning) = self.ram.check(self.clock, &ram_left(free), false) else { return };
            if !self.on {
                return;
            }
            let rows = biggest(&pc_table(), ME, 3);
            self.shown.push(ram_alert(warning, &ram_left(free), &rows, ""));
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
    fn uefn_opened_from_ducky_is_named_itself_not_ducky() {
        let mut procs = pc_table();
        procs.get_mut(&20).unwrap().ppid = ME;
        assert!(crate::proc::tree(&procs, ME).contains(&20), "Ducky started it");
        assert_eq!(names(&biggest(&procs, ME, 3)), NAMES);
        // Its graphics memory too.
        let raw = GpuRaw { name: "GPU".into(), dedicated: (8.0 * GB) as u64, budget: (7.0 * GB) as u64, used: None, per_pid: vec![(20, (6.0 * GB) as u64), (9001, GB as u64)] };
        assert_eq!(gpu_info(&raw, &procs, ME, 3).unwrap()["ducky_gb"], json!(1.0));
    }

    #[test]
    fn the_window_and_backend_under_one_name_still_count_the_webview2() {
        // Since 1.2.54x the window and its backend are both `UEFN-Ducky.exe`.
        let mut procs = pc_table();
        procs.get_mut(&50).unwrap().name = "UEFN-Ducky.exe".into();
        procs.get_mut(&ME).unwrap().name = "UEFN-Ducky.exe".into();
        assert_eq!(biggest(&procs, ME, 3)[2], (DUCKY_LABEL.to_string(), 1.8));
    }

    /// The answers queued for the usage sender in the app's own store.
    async fn answers_queued(api: &Api) -> Vec<Value> {
        let rows = crate::store::events::oldest(api.repos.store().await.unwrap(), "usage_queue".into(), 50).await.unwrap();
        rows.iter().filter(|row| row["payload"]["name"] == "pc.low_memory_start").map(|row| row["payload"]["props"].clone()).collect()
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn the_start_answer_is_counted_once_and_an_unknown_word_never() {
        let dir = std::env::temp_dir().join(format!("ducky-low-memory-start-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let counted = AtomicBool::new(false);
        assert!(!count_answer(&api, None, &counted).await, "no question at this start");
        assert!(!count_answer(&api, Some("cancel"), &counted).await);
        assert!(!count_answer(&api, Some("C:/Users/x"), &counted).await);
        assert!(count_answer(&api, Some("continue"), &counted).await);
        assert!(!count_answer(&api, Some("continue"), &counted).await, "once per run");
        assert_eq!(answers_queued(&api).await, [json!({"answer": "continue"})]);
        let _ = std::fs::remove_dir_all(dir);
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
        assert_eq!(ram.check(0.0, &ram_left(3.0), true), Some(Warning { critical: false, falling: true }));
        assert_eq!(full_pressure("some avg10=30.00 avg60=1 avg300=0 total=1\nfull avg10=12.50 avg60=0 avg300=0 total=0\n"), 12.5);
        assert_eq!(full_pressure("some avg10=30.00 avg60=1 avg300=0 total=1\n"), 0.0);
    }

    #[test]
    fn ducky_frees_its_own_leftovers_once_per_low_spell_and_at_most_every_five_minutes() {
        let mut left = Leftovers::default();
        assert!(!left.due(0.0, 3.0, Some(16.0)), "plenty free: nothing to free");
        assert!(left.due(30.0, 1.1, Some(16.0)), "the first low reading frees");
        assert!(!left.due(60.0, 1.0, Some(16.0)), "once per spell");
        assert!(!left.due(90.0, 3.0, Some(16.0)), "back above the level: the spell ends");
        assert!(!left.due(120.0, 1.1, Some(16.0)), "a new spell, but within five minutes");
        assert!(left.due(30.0 + FREE_EVERY_S, 1.1, Some(16.0)), "five minutes on, still the spell's first");
    }

    #[test]
    fn a_warning_says_what_ducky_freed_first() {
        let freed = json!({"ok": true, "freed_mb": 1433.6, "did": ["2 leftover bridges", "3 idle terminals"]});
        assert!(freed_any(&freed));
        assert_eq!(freed_text(&freed), "Ducky already freed 1.4 GB (2 leftover bridges, 3 idle terminals). ");
        assert_eq!(freed_text(&json!({"freed_mb": 12.0, "did": []})), "", "too little to mention");
        assert_eq!(freed_text(&json!({"freed_mb": 0.0, "did": ["1 idle terminal"]})), "Ducky already freed (1 idle terminal). ");
        assert!(!freed_any(&Value::Null) && freed_text(&Value::Null).is_empty(), "self-care failed: the warning reads as before");
        let alert = ram_alert(Warning { critical: false, falling: false }, &ram_left(1.1), &[], &freed_text(&freed));
        assert!(alert.detail.starts_with("Ducky already freed 1.4 GB (2 leftover bridges, 3 idle terminals). Low RAM: 1.1 GB"), "{}", alert.detail);
    }

    /// Dec 28 2026, 18:39: a 64 GB PC with a 20 GB page file, UEFN holding 48 GB of promises.
    fn promised(ram: f64, left: f64) -> Left {
        Left { ram, total: Some(63.7), promise: Some((left, 84.3)) }
    }

    #[test]
    fn promises_running_out_warn_while_ram_looks_free_and_name_uefn() {
        let (mut ram, mut promises) = (Ram::default(), Promises::default());
        let first = promises.settled(promised(26.6, 4.1));
        assert_eq!((first.free(), ram.check(0.0, &first, false)), (26.6, None), "Windows may still make its page file bigger");
        let left = promises.settled(promised(26.6, 4.1));
        let warning = ram.check(EVERY_S, &left, false).expect("still short: a warning");
        assert_eq!(warning, Warning { critical: false, falling: false });
        let rows = [("UEFN".to_string(), 48.0), ("chrome".to_string(), 3.1)];
        let alert = ram_alert(warning, &left, &rows, "");
        assert_eq!(alert.status, "Your PC is running out of memory.");
        assert!(alert.detail.starts_with("Programs have reserved almost all of this PC's memory: 4.1 GB of 84 GB left. Biggest users: UEFN 48 GB, chrome 3.1 GB."), "{}", alert.detail);
        assert!(alert.detail.contains("close UEFN and open it again. Only that gives its memory back."), "{}", alert.detail);
        // Another program holds the most: nothing about reopening UEFN.
        let other = ram_alert(warning, &left, &rows[1..], "");
        assert!(other.detail.contains("close a program you don't need") && !other.detail.contains("open it again"), "{}", other.detail);
    }

    #[test]
    fn the_last_promises_are_critical_at_once() {
        let left = Promises::default().settled(promised(26.6, 0.4));
        let warning = Ram::default().check(0.0, &left, false).expect("an alert");
        assert!(warning.critical);
        let alert = ram_alert(warning, &left, &[("UEFN".to_string(), 48.0)], "");
        assert_eq!(alert.status, "Your PC is almost out of memory.");
        assert!(alert.detail.contains("Save your work in UEFN now"), "{}", alert.detail);
    }

    #[test]
    fn promises_with_room_or_unknown_or_longer_than_ram_change_nothing() {
        for left in [promised(26.6, 20.0), promised(26.6, 8.4), Left { promise: None, ..promised(26.6, 0.0) }] {
            let mut promises = Promises::default();
            promises.settled(left);
            assert_eq!(promises.settled(left).free(), 26.6, "{left:?}");
        }
        // RAM is the shorter one: today's words.
        let both = promised(1.1, 4.1);
        assert_eq!((both.promised(), both.free()), (None, 1.1));
        assert_eq!(describe(&both, false, &[]), "Low RAM: 1.1 GB of 64 GB free.");
        // One short reading between two good ones: Windows made room.
        let mut promises = Promises::default();
        for left in [4.1, 20.0, 4.1] {
            assert_eq!(promises.settled(promised(26.6, left)).free(), 26.6);
        }
    }

    #[test]
    fn this_pc_answers_a_reading() {
        let left = left().expect("the OS answers");
        assert!(left.ram > 0.0 && left.total.is_some_and(|total| total >= left.ram) && left.free() <= left.ram, "{left:?}");
    }

    #[test]
    fn the_text_leaves_out_what_it_does_not_know() {
        assert_eq!(ram_text(0.34, None), "Low RAM: 0.3 GB free");
        assert_eq!(describe(&ram_left(1.2), false, &[]), "Low RAM: 1.2 GB of 16 GB free.");
    }

    #[test]
    fn the_usage_event_carries_only_the_free_memory_bucket() {
        assert_eq!(free_bucket(0.3), "under_0_5gb");
        assert_eq!(free_bucket(1.1), "under_1_5gb");
        assert_eq!(free_bucket(3.9), "under_4gb");
        assert_eq!(free_bucket(12.0), "4gb_plus");
    }

    /// A fake 8 GB card at 95%: UEFN 7.1 GB, another app's WebView2 0.2 GB, Ducky's own 0.1 GB.
    fn card(used_gb: f64) -> GpuRaw {
        let bytes = |gb: f64| (gb * GB) as u64;
        GpuRaw {
            name: "NVIDIA GeForce RTX 3070 Ti".into(),
            dedicated: bytes(8.0),
            budget: bytes(7.4),
            used: Some(bytes(used_gb)),
            per_pid: vec![(20, bytes(7.1)), (9001, bytes(0.2)), (9002, bytes(0.1))],
        }
    }

    fn gpu_table() -> Table {
        [
            proc(50, 1, "Ducky-Launcher.exe", 0.1),
            proc(ME, 50, "Ducky-Backend.exe", 0.5),
            proc(9002, 50, "msedgewebview2.exe", 0.5),
            proc(9001, 1, "msedgewebview2.exe", 0.5),
            proc(20, 1, "UnrealEditorFortnite.exe", 9.0),
        ]
        .into_iter()
        .map(|p| (p.pid, p))
        .collect()
    }

    fn info(used_gb: f64) -> Value {
        gpu_info(&card(used_gb), &gpu_table(), ME, 3).expect("a reading")
    }

    #[test]
    fn read_names_the_card_and_what_fills_it() {
        let info = info(7.6);
        assert_eq!(info["total_gb"].as_f64(), Some(8.0));
        assert_eq!(info["used_gb"].as_f64(), Some(7.6));
        assert_eq!(info["share"].as_f64(), Some(0.95));
        // 9002 is Ducky's own WebView2; 9001 belongs to another app and never counts as Ducky.
        assert_eq!(info["ducky_gb"].as_f64(), Some(0.1));
        assert_eq!(info["top"], json!([{"name": "UnrealEditorFortnite", "gb": 7.1}, {"name": "msedgewebview2", "gb": 0.3}]));
        assert!(gpu_share(&info).unwrap() >= GPU_FULL_SHARE);
    }

    #[test]
    fn an_unknown_use_or_card_gives_nothing() {
        let mut raw = card(7.6);
        raw.used = None;
        assert_eq!(gpu_info(&raw, &gpu_table(), ME, 3).and_then(|info| info["used_gb"].as_f64()), Some(7.4), "summed from the programs");
        raw.per_pid.clear();
        assert_eq!(gpu_info(&raw, &gpu_table(), ME, 3), None);
        let mut spell = GpuSpell::default();
        assert!(!spell.check(0.0, None));
    }

    #[test]
    fn a_card_with_room_gives_nothing() {
        let info = info(3.0);
        assert!(gpu_share(&info).unwrap() < GPU_FULL_SHARE);
        assert!(!GpuSpell::default().check(0.0, gpu_share(&info)));
    }

    #[test]
    fn describe_is_short_and_names_dedicated_and_ducky() {
        let base = |top: Value| json!({"total_gb": 8.0, "used_gb": 7.6, "ducky_gb": 0.1, "top": [top]});
        for top in [json!({"name": "UnrealEditorFortnite-Win64-Shipping", "gb": 6.3}), json!({"name": "x".repeat(200), "gb": 5.0})] {
            let (title, body) = gpu_describe(&base(top));
            assert_eq!(title, "UEFN is nearly out of graphics memory");
            assert!(body.chars().count() < 160 && body.contains("dedicated") && body.contains("Ducky"), "{body}");
        }
        assert_eq!(
            gpu_describe(&base(json!({"name": "UnrealEditorFortnite", "gb": 6.3}))).1,
            "UEFN 6.3 of 8 GB dedicated (Ducky 0.1 GB). Lower Engine Scalability or unload regions."
        );
        assert_eq!(gpu_describe(&base(json!({"name": "chrome", "gb": 5.0}))).1, "chrome 5 of 8 GB dedicated (Ducky 0.1 GB). Close games, video or 3D browser tabs.");
    }

    #[test]
    fn one_calm_alert_per_spell_naming_uefn() {
        let mut spell = GpuSpell::default();
        let (mut clock, mut alerts, mut counted) = (1000.0, Vec::<Alert>::new(), 0);
        let mut check = |used_gb: f64, after_s: f64| {
            clock += after_s;
            let info = info(used_gb);
            if spell.check(clock, gpu_share(&info)) {
                counted += 1; // pc.gpu_full once per spell, the quiet one too
                if spell.may_alert(clock) {
                    alerts.push(gpu_alert(&info));
                }
            }
            alerts.len()
        };
        check(7.6, 30.0);
        assert_eq!(check(7.6, 30.0), 1);
        check(7.1, 30.0); // 0.89: not a new spell
        assert_eq!(check(7.4, 30.0), 1); // 0.92
        check(4.0, 30.0); // under 0.80, but not for 5 minutes yet
        assert_eq!(check(7.6, 60.0), 1);
        check(4.0, 30.0);
        check(4.0, GPU_CALM_S); // the spell ended
        assert_eq!(check(7.6, 30.0), 1); // but the last alert was under 30 minutes ago
        check(4.0, GPU_EVERY_S);
        check(4.0, GPU_CALM_S);
        assert_eq!(check(7.6, 30.0), 2);
        assert_eq!(counted, 3);
        let alert = &alerts[0];
        assert_eq!((alert.title.as_str(), alert.status.as_str()), (GPU_TITLE, "Graphics memory is almost full."));
        assert_ne!(alert.level, "error");
        assert!(alert.detail.starts_with("UEFN 7.1 of 8 GB dedicated (Ducky 0.1 GB)."), "{}", alert.detail);
        assert!(alert.detail.ends_with(WHERE_TO_TURN_OFF));
        assert_eq!((alert.kind.as_str(), alert.target_id.as_str()), ("settings", "General"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn linux_reads_the_amd_card_with_the_most_vram() {
        let drm = std::env::temp_dir().join(format!("ducky-drm-test-{}", std::process::id()));
        for (card, total, used) in [("card0", "4294967296", "1073741824"), ("card1", "8589934592", "8160437862")] {
            let device = drm.join(card).join("device");
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("mem_info_vram_total"), total).unwrap();
            std::fs::write(device.join("mem_info_vram_used"), format!("{used}\n")).unwrap();
        }
        std::fs::create_dir_all(drm.join("renderD128")).unwrap();
        let raw = amd_raw(&drm);
        std::fs::remove_dir_all(&drm).unwrap();
        let raw = raw.expect("a card");
        assert_eq!((raw.name.as_str(), raw.dedicated, raw.used), ("AMD card1", 8_589_934_592, Some(8_160_437_862)));
        assert!(raw.per_pid.is_empty());
        assert_eq!(gpu_info(&raw, &Table::new(), ME, 3).and_then(|info| info["share"].as_f64()), Some(0.95));
    }
}
