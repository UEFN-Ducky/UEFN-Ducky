//! Team member turns and memory (`frontend/ui_web/admission.py`): every turn starts at
//! once; low memory only warns.
//!
//! A sub-lead's or member's agent-started turn holds a slot until it ends (`release`): the
//! seat queue counts running member turns from it. When free RAM is under the warning line
//! (`agent_min_free_ram_gb`, default 15% of the PC's RAM kept between 1.5 and 6 GB; env
//! `UEFN_DUCKY_AGENT_MIN_FREE_RAM_GB` wins), one warning naming the biggest memory users
//! goes out; the next only after memory recovered above the line and dropped again.
//!
//! ponytail: the warning leaves out `low_memory.uefn_growth_line` (UEFN's growth since its
//! island loaded): the editor gateway that measures it is not here yet.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::Api;
use crate::proc;

pub const START_FREE_GB: f64 = 6.0;
pub const MIN_START_FREE_GB: f64 = 1.5;
pub const START_FREE_SHARE: f64 = 0.15;
const FLOOR_EVERY: Duration = Duration::from_secs(10);
const ROLE_TTL: Duration = Duration::from_secs(10);
const GB: f64 = 1024.0 * 1024.0 * 1024.0;
pub const DUCKY_LABEL: &str = "UEFN Ducky + agents";
/// Windows' own memory accounting, not programs the person can close.
const NOT_PROGRAMS: [&str; 6] = ["system", "registry", "memory compression", "secure system", "idle", "system idle process"];

static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
static ROLES: LazyLock<Mutex<HashMap<String, (Instant, &'static str)>>> = LazyLock::new(Mutex::default);
static FLOOR: Mutex<Option<(Instant, f64)>> = Mutex::new(None);
/// A warning went out and memory has not recovered since.
static WARNED: AtomicBool = AtomicBool::new(false);

fn running() -> std::sync::MutexGuard<'static, HashSet<String>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

/// Physical memory free now, in GB; infinite when it can't be read (never warn on a guess).
pub fn free_memory_gb() -> f64 {
    match proc::memory() {
        (0, _) => f64::INFINITY,
        (_, free) => free as f64 / GB,
    }
}

/// ponytail: the PC's usable RAM (GlobalMemoryStatusEx), a little under Python's
/// installed RAM (GetPhysicallyInstalledSystemMemory); the default line moves by a few MB.
fn total_memory_gb() -> f64 {
    proc::memory().0 as f64 / GB
}

/// 15% of the PC's RAM, at least 1.5 GB and at most 6 GB (8 GB → 1.5, 16 → 2.4, 32 → 4.8).
pub fn default_min_free_gb(total_gb: f64) -> f64 {
    round(START_FREE_GB.min(MIN_START_FREE_GB.max(START_FREE_SHARE * total_gb)), 2)
}

/// The warning line: the env var, else the setting, else the default; read every 10 s.
pub async fn min_free_gb(api: &Api) -> f64 {
    if let Some((at, gb)) = *FLOOR.lock().unwrap_or_else(|e| e.into_inner()) {
        if at.elapsed() < FLOOR_EVERY {
            return gb;
        }
    }
    let mut gb = default_min_free_gb(total_memory_gb());
    match std::env::var("UEFN_DUCKY_AGENT_MIN_FREE_RAM_GB").ok().filter(|raw| !raw.is_empty()) {
        Some(raw) => gb = raw.trim().parse().unwrap_or(gb),
        None => {
            if let Ok(loaded) = crate::api::settings::load(api).await {
                let value = loaded.fields.get("agent_min_free_ram_gb").and_then(Value::as_f64).filter(|v| *v != 0.0);
                gb = value.unwrap_or(gb);
            }
        }
    }
    *FLOOR.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), gb));
    gb
}

/// The chat's team role, kept 10 s: the group scan reads every chat, too slow per turn start.
async fn role(api: &Api, conv_id: &str) -> &'static str {
    if let Some((at, role)) = ROLES.lock().unwrap_or_else(|e| e.into_inner()).get(conv_id) {
        if at.elapsed() < ROLE_TTL {
            return role;
        }
    }
    let role = crate::agent::teams::orchestrator::load(api).await.team_role(conv_id);
    ROLES.lock().unwrap_or_else(|e| e.into_inner()).insert(conv_id.to_string(), (Instant::now(), role));
    role
}

/// A member's or sub-lead's agent-started turn takes a slot; a person's send, Stop, an
/// answer, a top lead and a solo chat take none.
async fn counts(api: &Api, conv_id: &str, source: &str) -> bool {
    !matches!(source, "person" | "stop" | "answer") && matches!(role(api, conv_id).await, "sub_lead" | "member")
}

/// Always true: the turn starts now. A member turn takes a slot (`release` frees it), and
/// under the warning line one warning goes to `push`.
pub async fn may_start(api: &Api, conv_id: &str, source: &str, push: Option<&(dyn Fn(Value) + Sync)>) -> bool {
    if !counts(api, conv_id, source).await {
        return true;
    }
    running().insert(conv_id.to_string());
    if let Some(push) = push {
        let (free, floor) = (free_memory_gb(), min_free_gb(api).await);
        if let Some(warning) = warning(conv_id, free, floor, total_memory_gb(), || biggest(5)) {
            push(warning);
        }
    }
    true
}

/// The chat holds a member slot (it must `release` it when its turn ends).
pub fn holds(conv_id: &str) -> bool {
    running().contains(conv_id)
}

/// The chat's turn ended (or never started): free its slot.
pub fn release(conv_id: &str) {
    running().remove(conv_id);
}

/// For the tray and health: `{running, waiting: [], free_gb}` (nothing ever waits).
pub fn snapshot() -> Value {
    json!({"running": running().len(), "waiting": [], "free_gb": round(free_memory_gb(), 2)})
}

/// `low_memory.biggest`: the `n` programs holding the most private memory (`[{name, gb}]`);
/// Ducky's whole process tree is one row, other programs are summed by name without ".exe".
pub fn biggest(n: usize) -> Vec<Value> {
    let procs = proc::table();
    let mine: HashSet<i64> = proc::tree(&procs, i64::from(std::process::id())).into_iter().collect();
    let (mut by_name, mut order, mut ducky): (HashMap<String, u64>, Vec<String>, u64) = Default::default();
    let mut add = |name: String, size: u64| {
        if !by_name.contains_key(&name) {
            order.push(name.clone());
        }
        *by_name.entry(name).or_default() += size;
    };
    for (pid, process) in &procs {
        if mine.contains(pid) {
            ducky += process.private;
        } else if !process.name.is_empty() && !NOT_PROGRAMS.contains(&process.name.to_lowercase().as_str()) {
            let name = &process.name;
            let cut = name.len().checked_sub(4).filter(|at| name.is_char_boundary(*at) && name[*at..].eq_ignore_ascii_case(".exe"));
            add(name[..cut.unwrap_or(name.len())].to_string(), process.private);
        }
    }
    if ducky > 0 {
        add(DUCKY_LABEL.to_string(), ducky);
    }
    order.sort_by(|a, b| by_name[b].cmp(&by_name[a]));
    order.into_iter().take(n).map(|name| {
        let gb = round(by_name[&name] as f64 / GB, 1);
        json!({"name": name, "gb": gb})
    }).collect()
}

/// `low_memory.describe` without the freed and falling parts: "Low RAM: 0.6 GB of 16 GB
/// free. Biggest users: chrome 6.2 GB, …."
pub fn describe(free: f64, total: f64, rows: &[Value]) -> String {
    let mut text = if total > 0.0 { format!("Low RAM: {free:.1} GB of {total:.0} GB free.") } else { format!("Low RAM: {free:.1} GB free.") };
    if !rows.is_empty() {
        let names: Vec<String> = rows.iter().map(|row| format!("{} {} GB", row["name"].as_str().unwrap_or_default(), row["gb"].as_f64().unwrap_or_default())).collect();
        text.push_str(&format!(" Biggest users: {}.", names.join(", ")));
    }
    text
}

/// `_warn_if_low`: the one warning of a low-memory spell, None outside one or once sent.
fn warning(conv_id: &str, free: f64, floor: f64, total: f64, top: impl FnOnce() -> Vec<Value>) -> Option<Value> {
    if free >= floor {
        WARNED.store(false, Ordering::SeqCst);
        return None;
    }
    if WARNED.swap(true, Ordering::SeqCst) {
        return None;
    }
    let top = top();
    let text = format!("{} Agent turns still start (warning line {floor} GB).", describe(free, total, &top));
    Some(json!({"type": "low_memory_warning", "conv_id": conv_id, "text": text, "free_gb": round(free, 2), "top": top}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_line_and_one_warning_per_spell() {
        assert_eq!(default_min_free_gb(8.0), 1.5);
        assert_eq!(default_min_free_gb(16.0), 2.4);
        assert_eq!(default_min_free_gb(64.0), 6.0);
        let rows = || vec![json!({"name": "chrome", "gb": 6.2}), json!({"name": DUCKY_LABEL, "gb": 1.9})];
        assert!(warning("c", 3.0, 2.4, 16.0, rows).is_none());
        let first = warning("c", 0.6, 2.4, 16.0, rows).unwrap();
        assert_eq!(first["text"], "Low RAM: 0.6 GB of 16 GB free. Biggest users: chrome 6.2 GB, UEFN Ducky + agents 1.9 GB. Agent turns still start (warning line 2.4 GB).");
        assert!(warning("c", 0.5, 2.4, 16.0, rows).is_none());
        assert!(warning("c", 5.0, 2.4, 16.0, rows).is_none());
        assert!(warning("c", 0.5, 6.0, 0.0, Vec::new).unwrap()["text"] == "Low RAM: 0.5 GB free. Agent turns still start (warning line 6 GB).");
        release("x");
        assert!(!holds("x"));
    }
}
