//! Team member turns and memory (`frontend/ui_web/admission.py`): every turn starts at
//! once; low memory only warns.
//!
//! A sub-lead's or member's agent-started turn holds a slot until it ends (`release`): the
//! seat queue counts running member turns from it. When free RAM, or what the system may still
//! promise to programs (`low_memory::Left`), is under the warning line
//! (`agent_min_free_ram_gb`, default 15% of the PC's RAM kept between 1.5 and 6 GB; env
//! `UEFN_DUCKY_AGENT_MIN_FREE_RAM_GB` wins), one warning naming the biggest memory users
//! goes out; the next only after memory recovered above the line and dropped again. Every
//! member turn that starts under the line also starts with those words ([`start_note`]), so
//! it keeps its work light; nobody waits and nothing is refused.
//!
//! Free memory and the biggest programs are `app_services::low_memory`'s: one measurement,
//! from the OS, never from UEFN.
//!
//! ponytail: the warning leaves out `low_memory.uefn_growth_line` (UEFN's growth since its
//! island loaded): the editor gateway that measures it is not here yet.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::Api;
use crate::app_services::low_memory::{self, Left};
use crate::proc;

pub const START_FREE_GB: f64 = 6.0;
pub const MIN_START_FREE_GB: f64 = 1.5;
pub const START_FREE_SHARE: f64 = 0.15;
const FLOOR_EVERY: Duration = Duration::from_secs(10);
const ROLE_TTL: Duration = Duration::from_secs(10);

static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
static ROLES: LazyLock<Mutex<HashMap<String, (Instant, &'static str)>>> = LazyLock::new(Mutex::default);
static FLOOR: Mutex<Option<(Instant, f64)>> = Mutex::new(None);
/// A warning went out and memory has not recovered since.
static WARNED: AtomicBool = AtomicBool::new(false);
/// Tests' stand-in memory readings, by chat: never the real PC's.
#[cfg(test)]
static PRETEND_LEFT: LazyLock<Mutex<HashMap<String, Left>>> = LazyLock::new(Mutex::default);

fn running() -> std::sync::MutexGuard<'static, HashSet<String>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

/// Physical memory free now, in GB; infinite when it can't be read (never warn on a guess).
pub fn free_memory_gb() -> f64 {
    low_memory::ram_gb().map_or(f64::INFINITY, |(free, _)| free)
}

/// ponytail: the PC's usable RAM (GlobalMemoryStatusEx), a little under Python's
/// installed RAM (GetPhysicallyInstalledSystemMemory); the default line moves by a few MB.
fn total_memory_gb() -> f64 {
    low_memory::ram_gb().map_or(0.0, |(_, total)| total)
}

/// `(what is left, stand_in)` for a turn of `conv`: a test's stand-in, else the PC's (endless
/// when it can't be read). A stand-in leaves the one-per-spell warning alone: its own test
/// steps through it.
#[cfg_attr(not(test), allow(unused_variables))]
fn left(conv: &str) -> (Left, bool) {
    #[cfg(test)]
    if let Some(left) = PRETEND_LEFT.lock().unwrap_or_else(|e| e.into_inner()).get(conv).copied() {
        return (left, true);
    }
    (low_memory::left().unwrap_or(Left { ram: f64::INFINITY, total: None, promise: None }), false)
}

/// Tests: `conv` has this team role and its turns see this much memory.
#[cfg(test)]
pub(crate) fn pretend(conv: &str, role: &'static str, free_gb: f64, total_gb: f64) {
    pretend_left(conv, role, Left { ram: free_gb, total: Some(total_gb), promise: None });
}

#[cfg(test)]
fn pretend_left(conv: &str, role: &'static str, left: Left) {
    ROLES.lock().unwrap_or_else(|e| e.into_inner()).insert(conv.to_string(), (Instant::now(), role));
    PRETEND_LEFT.lock().unwrap_or_else(|e| e.into_inner()).insert(conv.to_string(), left);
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

/// A turn starts (`admission.may_start`): a member's or sub-lead's agent-started turn takes
/// its slot, and while free memory is under the warning line it answers the words that
/// turn's task starts with (every such turn) and the windows' warning (once per spell).
/// Never holds or refuses the turn.
pub async fn start_note(api: &Api, conv_id: &str, source: &str) -> (Option<String>, Option<Value>) {
    if !counts(api, conv_id, source).await {
        return (None, None);
    }
    running().insert(conv_id.to_string());
    let floor = min_free_gb(api).await;
    let conv = conv_id.to_string();
    tokio::task::spawn_blocking(move || {
        let (left, stand_in) = left(&conv);
        if left.free() >= floor {
            if !stand_in {
                WARNED.store(false, Ordering::SeqCst);
            }
            return (None, None);
        }
        let top = biggest(5);
        let task = task_words(&describe(&left, &top));
        let event = if stand_in { None } else { warning(&conv, &left, floor, move || top) };
        (Some(task), event)
    })
    .await
    .unwrap_or((None, None))
}

/// The words a member's task starts with while memory is short.
pub fn task_words(said: &str) -> String {
    format!("[Ducky] {said} Keep this turn light on memory: no big builds, test runs or extra programs unless your task needs them.")
}

/// The chat holds a member slot (it must `release` it when its turn ends).
pub fn holds(conv_id: &str) -> bool {
    running().contains(conv_id)
}

/// Every chat holding a member slot: the seat line counts its running seats from them.
pub fn held() -> Vec<String> {
    let mut held: Vec<String> = running().iter().cloned().collect();
    held.sort();
    held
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
/// Ducky's whole process tree is one row, other programs are summed by name. Blocks.
pub fn biggest(n: usize) -> Vec<Value> {
    let rows = low_memory::biggest(&proc::table(), i64::from(std::process::id()), n);
    rows.into_iter().map(|(name, gb)| json!({"name": name, "gb": gb})).collect()
}

/// `low_memory.describe` without the freed and falling parts: "Low RAM: 0.6 GB of 16 GB
/// free. Biggest users: chrome 6.2 GB, …."
pub fn describe(left: &Left, rows: &[Value]) -> String {
    let rows: Vec<(String, f64)> = rows.iter().map(|row| (row["name"].as_str().unwrap_or_default().to_string(), row["gb"].as_f64().unwrap_or_default())).collect();
    low_memory::describe(left, false, &rows)
}

/// `_warn_if_low`: the one warning of a low-memory spell, None outside one or once sent.
fn warning(conv_id: &str, left: &Left, floor: f64, top: impl FnOnce() -> Vec<Value>) -> Option<Value> {
    if left.free() >= floor {
        WARNED.store(false, Ordering::SeqCst);
        return None;
    }
    if WARNED.swap(true, Ordering::SeqCst) {
        return None;
    }
    let top = top();
    let text = format!("{} Agent turns still start (warning line {floor} GB).", describe(left, &top));
    Some(json!({"type": "low_memory_warning", "conv_id": conv_id, "text": text, "free_gb": round(left.free(), 2), "top": top}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_line_and_one_warning_per_spell() {
        assert_eq!(default_min_free_gb(8.0), 1.5);
        assert_eq!(default_min_free_gb(16.0), 2.4);
        assert_eq!(default_min_free_gb(64.0), 6.0);
        let rows = || vec![json!({"name": "chrome", "gb": 6.2}), json!({"name": low_memory::DUCKY_LABEL, "gb": 1.9})];
        let ram = |free: f64| Left { ram: free, total: Some(16.0), promise: None };
        assert!(warning("c", &ram(3.0), 2.4, rows).is_none());
        let first = warning("c", &ram(0.6), 2.4, rows).unwrap();
        assert_eq!(first["text"], "Low RAM: 0.6 GB of 16 GB free. Biggest users: chrome 6.2 GB, UEFN Ducky + agents 1.9 GB. Agent turns still start (warning line 2.4 GB).");
        assert!(warning("c", &ram(0.5), 2.4, rows).is_none());
        assert!(warning("c", &ram(5.0), 2.4, rows).is_none());
        assert!(warning("c", &Left { total: None, ..ram(0.5) }, 6.0, Vec::new).unwrap()["text"] == "Low RAM: 0.5 GB free. Agent turns still start (warning line 6 GB).");
        release("x");
        assert!(!holds("x"));
    }

    fn test_api(name: &str) -> (std::sync::Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-admission-{name}-{}", crate::api::uuid4()));
        (Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    #[tokio::test]
    async fn a_member_turn_under_the_line_starts_with_the_words_and_holds_its_slot() {
        let (api, dir) = test_api("low");
        let conv = format!("member-low-{}", crate::api::uuid4());
        pretend(&conv, "member", 0.4, 16.0);
        let (task, _) = start_note(&api, &conv, "agent").await;
        let task = task.expect("the words");
        assert!(task.starts_with("[Ducky] Low RAM: 0.4 GB of 16 GB free."), "{task}");
        assert!(task.ends_with("unless your task needs them."));
        assert!(holds(&conv) && held().contains(&conv), "the seat line counts it");
        // A second member turn in the same spell still gets the words.
        assert!(start_note(&api, &conv, "agent").await.0.is_some());
        release(&conv);
        assert!(!held().contains(&conv));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_member_turn_hears_of_promises_running_out_while_ram_looks_free() {
        let (api, dir) = test_api("promised");
        let conv = format!("member-promised-{}", crate::api::uuid4());
        let left = |promise: f64| Left { ram: 26.6, total: Some(63.7), promise: Some((promise, 84.3)) };
        // Under the default line for 64 GB (6 GB) and any smaller one a setting could give.
        pretend_left(&conv, "member", left(0.4));
        let task = start_note(&api, &conv, "agent").await.0.expect("the words");
        assert!(task.starts_with("[Ducky] Programs have reserved almost all of this PC's memory: 0.4 GB of 84 GB left."), "{task}");
        assert!(task.ends_with("unless your task needs them."));
        pretend_left(&conv, "member", left(20.0));
        assert!(start_note(&api, &conv, "agent").await.0.is_none(), "room for more");
        release(&conv);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn enough_memory_a_persons_send_or_a_solo_chat_adds_nothing() {
        let (api, dir) = test_api("enough");
        let roomy = format!("member-roomy-{}", crate::api::uuid4());
        pretend(&roomy, "member", 50.0, 64.0);
        assert_eq!(start_note(&api, &roomy, "agent").await, (None, None));
        assert!(holds(&roomy), "a member turn holds its slot with any memory");
        release(&roomy);
        let person = format!("member-person-{}", crate::api::uuid4());
        pretend(&person, "member", 0.4, 16.0);
        assert_eq!(start_note(&api, &person, "person").await, (None, None));
        let solo = format!("solo-{}", crate::api::uuid4());
        pretend(&solo, "solo", 0.4, 16.0);
        assert_eq!(start_note(&api, &solo, "agent").await, (None, None));
        assert!(!holds(&person) && !holds(&solo));
        let _ = std::fs::remove_dir_all(dir);
    }
}
