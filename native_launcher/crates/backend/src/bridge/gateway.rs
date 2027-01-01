//! The editor lease (`backend/bridge/editor_gateway.py`): one chat drives UEFN at a time.
//! A write takes the lease for its chat and renews it; after [`LEASE_IDLE_S`] without a
//! call it lapses. Another chat's write waits its turn and is never refused before
//! [`LEASE_WAIT_S`]; reads and calls with no chat always pass. The lease is the same file
//! Python's gateway reads (`editor_lease.json`), so both backends share one turn.
//!
//!
//! Memory is never a reason to refuse or wait: a heavy call ([`is_heavy_op`]) anchors UEFN's
//! size at its first heavy call ([`note_heavy`]), and after one answers on a UEFN grown past
//! the limit, its idle RAM goes back to the PC ([`after_heavy`]): one at a time, at most every
//! [`FREE_GAP_S`], on its own task. Both read this PC's process table, never ask UEFN.
//!
//! Not here (yet): running a call on a linked PC.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::app_services::uefn_events;

pub const LEASE_IDLE_S: f64 = 60.0;
pub const LEASE_POLL_S: f64 = 0.5;
pub const LEASE_WAIT_S: f64 = 90.0;
pub const LEASE_FILE: &str = "editor_lease.json";
/// A call in flight renews its lease this often, so a 300 s Verse build keeps it.
const RENEW_EVERY: Duration = Duration::from_secs(20);

/// Takes and renews of the lease in this process, one at a time (`_lease_lock`).
static LEASE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

fn lease_path() -> PathBuf {
    crate::app_data_dir().join(LEASE_FILE)
}

async fn read_lease() -> Value {
    let raw = tokio::fs::read_to_string(lease_path()).await.unwrap_or_default();
    serde_json::from_str::<Value>(&raw).ok().filter(Value::is_object).unwrap_or(json!({}))
}

async fn write_lease(data: &Value) {
    let path = lease_path();
    let tmp = path.with_file_name(format!("{LEASE_FILE}.{}.tmp", std::process::id()));
    if let Some(dir) = path.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    // A lease that cannot be saved never stops the editor call.
    if tokio::fs::write(&tmp, data.to_string()).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &path).await;
    }
}

/// The live lease `{chat_id, title, since, at, op}`, or `{}` when nobody holds it.
pub async fn lease_holder() -> Value {
    let lease = read_lease().await;
    let chat = lease["chat_id"].as_str().unwrap_or_default();
    if chat.is_empty() || now() - lease["at"].as_f64().unwrap_or_default() >= LEASE_IDLE_S {
        return json!({});
    }
    lease
}

/// Another chat holds the lease now, so a call of `chat` would wait for it.
pub async fn held_by_another(chat: &str) -> bool {
    !chat.is_empty() && lease_holder().await["chat_id"].as_str().is_some_and(|holder| holder != chat)
}

/// The lease file's OS lock (released if the process dies), held around each read-then-write:
/// the tokio lock covers this process only, and every agent's `Ducky-Backend mcp` bridge is
/// another one, so two could both read "free" and both take the lease. None when the lock
/// can't be had in 5 s: the call goes on as before rather than never.
async fn os_lock() -> Option<std::fs::File> {
    let path = lease_path().with_file_name(format!("{LEASE_FILE}.lock"));
    tokio::task::spawn_blocking(move || lock_at(&path, Duration::from_secs(5))).await.ok().flatten()
}

/// The OS lock on `path`, waiting up to `wait` for another holder. Blocking.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn lock_at(path: &std::path::Path, wait: Duration) -> Option<std::fs::File> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).ok()?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return None,
        }
    }
}

/// Take or renew the lease for `chat`; false while another chat holds it.
pub async fn try_lease(chat: &str, op: &str) -> bool {
    if chat.is_empty() {
        return true;
    }
    let _one = LEASE_LOCK.lock().await;
    let _os = os_lock().await;
    let held = lease_holder().await;
    if held.get("chat_id").is_some_and(|c| c.as_str() != Some(chat)) {
        return false;
    }
    let now = now();
    let since = held["since"].as_f64().unwrap_or(now);
    // ponytail: Python names the chat by its title; the id is its own fallback for that.
    let title = held["title"].as_str().map(str::to_string).unwrap_or_else(|| chat.to_string());
    write_lease(&json!({"chat_id": chat, "title": title, "since": since, "at": now, "op": op})).await;
    true
}

/// Take the lease for `chat`, waiting while another chat holds it; past [`LEASE_WAIT_S`]
/// the words `EditorInUse` says.
pub async fn take_lease(chat: &str, op: &str) -> Result<(), String> {
    let mut waited = 0.0;
    // A chat that had to wait is counted, and whether it got its turn.
    let count = |waited: f64, gave_up: bool| uefn_events::lease(waited, gave_up).map(uefn_events::send);
    while !try_lease(chat, op).await {
        if waited >= LEASE_WAIT_S {
            count(waited, true);
            let held = lease_holder().await;
            return Err(format!(
                "`{op}` did not run: UEFN is in use by another chat ({}, last call {}) and stayed in use for {LEASE_WAIT_S:.0} s. \
                 Nothing is wrong with the editor. Do the work that does not need UEFN now, then call this again.",
                held["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("unknown"),
                held["op"].as_str().filter(|t| !t.is_empty()).unwrap_or("?"),
            ));
        }
        tokio::time::sleep(Duration::from_secs_f64(LEASE_POLL_S)).await;
        waited += LEASE_POLL_S;
    }
    count(waited, false);
    Ok(())
}

/// Renews a chat's lease every [`RENEW_EVERY`] until dropped (the call it covers ended).
pub struct Renewal(Option<tokio::task::JoinHandle<()>>);

impl Drop for Renewal {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// Keep `chat`'s lease while its call runs: past [`LEASE_IDLE_S`] it lapsed mid-build and
/// another chat drove UEFN under it.
pub fn keep_lease(chat: &str, op: &str) -> Renewal {
    if chat.is_empty() {
        return Renewal(None);
    }
    let (chat, op) = (chat.to_string(), op.to_string());
    Renewal(Some(tokio::spawn(async move {
        loop {
            tokio::time::sleep(RENEW_EVERY).await;
            let _ = try_lease(&chat, &op).await;
        }
    })))
}

const HEAVY_WORDS: &[&str] = &[
    "compile", "build_verse", "verse_build", "play_in_editor", "start_pie", "start_session", "launch_session",
    "start_play", "import", "execute_python", "get_all_actors", "push_changes",
];
const CENSUS_NON_FILTERS: &[&str] = &["limit", "max_results", "offset", "fields", "page", "page_size"];

fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in name.chars() {
        if ch.is_ascii_uppercase() && prev_lower_or_digit {
            out.push('_');
        }
        prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        out.extend(ch.to_lowercase());
    }
    out
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `is_heavy_op`: a Verse build, a play session or a push to it, an import, `execute_python`, an
/// unfiltered census.
pub fn is_heavy_op(op: &str, arguments: &Value) -> bool {
    let name = snake(op);
    if HEAVY_WORDS.iter().any(|w| name.contains(w)) || (name.contains("verse") && name.contains("build")) {
        return true;
    }
    if name.contains("find_actors") {
        let narrowed = arguments.as_object().is_some_and(|args| args.iter().any(|(k, v)| !CENSUS_NON_FILTERS.contains(&k.to_lowercase().as_str()) && truthy(v)));
        return !narrowed;
    }
    false
}

/// `epic._GENERATE_VERBS` / `_GENERATED`: generation runs (Canvas cards) bill per run and keep
/// going in UEFN if the client stops. From the words of the live name, never a list of names.
const GENERATE_VERBS: [&str; 3] = ["run", "refine", "generate"];
const GENERATED: [&str; 3] = ["canvas", "card", "generation"];

/// `epic._words`: `RunCard` / `canvas_card_toolset` -> lower-case words.
pub fn words(name: &str) -> Vec<String> {
    snake(name).replace('.', "_").split('_').filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// The first word is one of `verbs` and some word of the toolset or tool is generated work.
fn generation(toolset: &str, leaf: &str, verbs: &[&str]) -> bool {
    let own = words(leaf);
    own.first().is_some_and(|w| verbs.contains(&w.as_str())) && words(toolset).iter().chain(&own).any(|w| GENERATED.contains(&w.as_str()))
}

/// `(toolset, leaf_tool, inner_arguments)` for an Epic `call_tool` payload.
pub(crate) fn split_epic_call(arguments: &Value) -> (String, String, Value) {
    let inner = match &arguments["arguments"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
        Value::Object(_) => arguments["arguments"].clone(),
        _ => json!({}),
    };
    let mut toolset = arguments["toolset_name"].as_str().unwrap_or_default().trim().to_string();
    let mut tool = arguments["tool_name"].as_str().unwrap_or_default().trim().to_string();
    if toolset.is_empty() {
        if let Some((set, leaf)) = tool.rsplit_once('.') {
            toolset = set.to_string();
            tool = leaf.to_string();
        }
    } else if let Some(short) = tool.strip_prefix(&format!("{toolset}.")) {
        tool = short.to_string();
    }
    (toolset, tool, inner)
}

/// `epic.is_canvas_billed_run`: true for a Canvas generation call (`RunCard`, `RefineCard`,
/// Canvas `Run`) that bills per run and keeps running in UEFN if the client stops waiting.
pub fn is_canvas_billed_run(tool: &str, arguments: &Value) -> bool {
    if tool != "call_tool" {
        return false;
    }
    let (toolset, leaf, _) = split_epic_call(arguments);
    generation(&toolset, &leaf, &GENERATE_VERBS)
}

/// `epic.epic_tool_heavy`: for `call_tool`, the inner tool and its own arguments.
pub fn epic_tool_heavy(tool: &str, arguments: &Value) -> bool {
    if tool != "call_tool" {
        return is_heavy_op(tool, arguments);
    }
    let (toolset, leaf, inner) = split_epic_call(arguments);
    let toolset_low = toolset.to_lowercase();
    let leaf_low = leaf.to_lowercase();
    // A Verse build: a build tool in a toolset whose live name says Verse.
    let verse_build = toolset_low.contains("verse") && leaf_low.contains("build");
    // Canvas generation (~2 min for meshes) and saving its result need the 300 s heavy budget.
    let canvas_heavy = generation(&toolset, &leaf, &["run", "refine", "generate", "save"]);
    verse_build || canvas_heavy || is_heavy_op(&leaf, &inner)
}

pub const DEFAULT_GROWTH_LIMIT_GB: f64 = 4.0;
/// Measured on a 25.6 GB UEFN (27k actors): emptying its working set gave the PC 4-8 GB of
/// RAM back; garbage collection and the undo reset freed under 0.2 GB, so only that runs.
pub const FREE_GAP_S: f64 = 60.0;
/// The same files Python's gateway reads, so both backends share one baseline and one gap.
pub const BASELINE_FILE: &str = "uefn_memory_baseline.json";
pub const FREED_FILE: &str = "uefn_memory_freed.json";
const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const UEFN_NAMES: [&str; 2] = ["unrealeditorfortnite", "unrealeditor"];
const FREED_WHY: &str = "after the last heavy call";

/// One free at a time in this process (`_free_lock`).
static FREEING: AtomicBool = AtomicBool::new(false);

/// What the memory pass reads and does on this PC, so a test can stand in for UEFN.
pub(crate) trait UefnPc {
    /// The biggest running UEFN (by private bytes).
    fn biggest(&self) -> Option<crate::proc::Proc>;
    fn working_set(&self, pid: i64) -> Option<u64>;
    fn trim(&self, pid: i64) -> bool;
}

struct ThisPc;

impl UefnPc for ThisPc {
    fn biggest(&self) -> Option<crate::proc::Proc> {
        crate::proc::table().into_values().filter(|p| UEFN_NAMES.iter().any(|name| p.name.to_lowercase().starts_with(name))).max_by_key(|p| p.private)
    }

    fn working_set(&self, pid: i64) -> Option<u64> {
        crate::proc::table().get(&pid).map(|p| p.rss)
    }

    fn trim(&self, pid: i64) -> bool {
        crate::proc::trim(pid)
    }
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// UEFN's private bytes when this UEFN process was first seen by a heavy call; set now if new.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn baseline_for(dir: &Path, pid: i64, started: f64, private: u64) -> u64 {
    let path = dir.join(BASELINE_FILE);
    let saved = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or_default();
    let same_start = saved["started"].as_f64().is_some_and(|at| (at - started).abs() < 1e-6);
    if saved["pid"].as_i64() == Some(pid) && same_start {
        return saved["private"].as_u64().filter(|bytes| *bytes > 0).unwrap_or(private);
    }
    let _ = std::fs::create_dir_all(dir);
    let tmp = path.with_file_name(format!("{BASELINE_FILE}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, json!({"pid": pid, "started": started, "private": private}).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    private
}

/// The biggest UEFN and how many GB it grew since its baseline; None when none runs.
fn growth_gb(dir: &Path, pc: &dyn UefnPc) -> Option<(crate::proc::Proc, f64)> {
    let uefn = pc.biggest()?;
    let base = baseline_for(dir, uefn.pid, uefn.started, uefn.private);
    let grown = (uefn.private as f64 - base as f64) / GB;
    Some((uefn, grown))
}

#[allow(clippy::disallowed_methods)] // on a blocking thread
fn last_freed_at(dir: &Path) -> f64 {
    let raw = std::fs::read_to_string(dir.join(FREED_FILE)).unwrap_or_default();
    serde_json::from_str::<Value>(&raw).ok().and_then(|saved| saved["at"].as_f64()).unwrap_or_default()
}

/// Empty `uefn`'s working set and note it in [`FREED_FILE`]: the GB the PC got back, or
/// None when Windows refused (no note, so the next heavy call tries again).
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn free_now(dir: &Path, uefn: &crate::proc::Proc, now: f64, pc: &dyn UefnPc) -> Option<f64> {
    let before = pc.working_set(uefn.pid).unwrap_or(uefn.rss);
    if !pc.trim(uefn.pid) {
        return None;
    }
    let after = pc.working_set(uefn.pid).unwrap_or(before);
    let freed = round1(before.saturating_sub(after) as f64 / GB);
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(FREED_FILE), json!({"freed_gb": freed, "at": now, "pid": uefn.pid, "why": FREED_WHY}).to_string());
    Some(freed)
}

/// `_after_heavy`'s rule: after a heavy call answered on a UEFN grown past `limit_gb`, free
/// its idle RAM, unless a free ran in the last [`FREE_GAP_S`] or one is running (`busy`).
/// A light call frees nothing and reads nothing. `(grown_gb, freed_gb)` when it freed. Blocking.
pub(crate) fn free_after_heavy(heavy: bool, dir: &Path, limit_gb: f64, now: f64, pc: &dyn UefnPc, busy: &AtomicBool) -> Option<(f64, f64)> {
    if !heavy {
        return None;
    }
    let (uefn, grown) = growth_gb(dir, pc)?;
    if round1(grown) <= limit_gb || now - last_freed_at(dir) < FREE_GAP_S {
        return None;
    }
    if busy.swap(true, Ordering::SeqCst) {
        return None;
    }
    let freed = free_now(dir, &uefn, now, pc);
    busy.store(false, Ordering::SeqCst);
    freed.map(|freed| (grown, freed))
}

/// The person's growth limit (`uefn_memory_growth_limit_gb`); the default outside the app.
async fn growth_limit_gb() -> f64 {
    let Some(api) = super::island_host::app() else { return DEFAULT_GROWTH_LIMIT_GB };
    let saved = crate::api::settings::load(api).await.ok().and_then(|s| s.get("uefn_memory_growth_limit_gb").as_f64());
    saved.filter(|gb| *gb > 0.0).unwrap_or(DEFAULT_GROWTH_LIMIT_GB)
}

/// Tests and the isolated test app never read or trim this PC's real UEFN.
fn reads_this_pc() -> bool {
    !cfg!(test) && std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none()
}

/// `_note_heavy`: a heavy call about to run anchors UEFN's baseline. On its own task, so the
/// call never waits for the process table.
pub fn note_heavy(heavy: bool) {
    if !heavy || !reads_this_pc() {
        return;
    }
    let dir = crate::app_data_dir();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || growth_gb(&dir, &ThisPc).is_some()).await;
    });
}

/// The `uefn.memory` count of one free: how much UEFN grew since its baseline and what the
/// trim gave back, from the numbers the free already has. None when no trim ran, so a
/// skipped free counts nothing and each trim counts once.
fn memory_count(freed: Option<(f64, f64)>) -> Option<uefn_events::Event> {
    freed.map(|(grown, freed)| uefn_events::memory(Some(grown), freed))
}

/// `_after_heavy`: a heavy call answered. The free, and the `uefn.memory` count of it, run on
/// their own task after the answer went back, so they never delay or change it.
pub fn after_heavy(heavy: bool) {
    if !heavy || !reads_this_pc() {
        return;
    }
    let dir = crate::app_data_dir();
    tokio::spawn(async move {
        let limit = growth_limit_gb().await;
        let freed = tokio::task::spawn_blocking(move || free_after_heavy(true, &dir, limit, now(), &ThisPc, &FREEING)).await.ok().flatten();
        if let Some(event) = memory_count(freed) {
            uefn_events::send(event);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heavy_ops() {
        assert!(is_heavy_op("execute_python", &json!({})));
        assert!(is_heavy_op("VerseToolset.Build", &json!({})));
        assert!(epic_tool_heavy("call_tool", &json!({"toolset_name": "Some.VerseSources", "tool_name": "BuildAll"})));
        assert!(!epic_tool_heavy("call_tool", &json!({"toolset_name": "Some.VerseSources", "tool_name": "ReadFile"})));
        assert!(is_heavy_op("FindActors", &json!({"limit": 5})));
        assert!(!is_heavy_op("FindActors", &json!({"class": "Light"})));
        assert!(!is_heavy_op("get_level_info", &json!({})));
        assert!(epic_tool_heavy("call_tool", &json!({"tool_name": "ImportAsset", "arguments": "{}"})));
        assert!(epic_tool_heavy("call_tool", &json!({"toolset_name": "Gen.Cards", "tool_name": "RunCard"})));
        assert!(epic_tool_heavy("call_tool", &json!({"tool_name": "some_card_set.RefineCard"})));
        assert!(epic_tool_heavy("call_tool", &json!({"toolset_name": "Gen.Cards", "tool_name": "SaveCardToContent"})));
        assert!(epic_tool_heavy("call_tool", &json!({"toolset_name": "Gen.CanvasTools", "tool_name": "Run"})));
        assert!(!epic_tool_heavy("call_tool", &json!({"toolset_name": "OtherToolset", "tool_name": "Run"})));
        assert!(is_canvas_billed_run("call_tool", &json!({"toolset_name": "Gen.Cards", "tool_name": "RunCard"})));
        assert!(is_canvas_billed_run("call_tool", &json!({"toolset_name": "Gen.CanvasTools", "tool_name": "Run"})));
        assert!(!is_canvas_billed_run("call_tool", &json!({"toolset_name": "Gen.Cards", "tool_name": "SaveCardToContent"})));
        assert!(!is_canvas_billed_run("call_tool", &json!({"toolset_name": "OtherToolset", "tool_name": "Run"})));
        assert_eq!(snake("FindActorsByClass"), "find_actors_by_class");
    }

    #[test]
    fn one_lease_lock_holder_at_a_time_across_handles() {
        // Each process opens its own handle: the second must wait while the first holds it.
        let path = std::env::temp_dir().join(format!("ducky-lease-{}", crate::api::uuid4())).join("editor_lease.json.lock");
        let first = lock_at(&path, Duration::from_secs(1)).expect("free lock");
        let other = path.clone();
        let second = std::thread::spawn(move || lock_at(&other, Duration::from_millis(150)).is_some()).join().unwrap();
        assert!(!second, "two holders at once");
        drop(first);
        assert!(lock_at(&path, Duration::from_secs(1)).is_some(), "free again once released");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_renewal_ends_with_its_call() {
        let renew = keep_lease("c-renew", "build");
        let task = renew.0.as_ref().map(|t| t.abort_handle()).expect("a renewing task");
        drop(renew);
        tokio::task::yield_now().await;
        assert!(task.is_finished() || { tokio::time::sleep(Duration::from_millis(50)).await; task.is_finished() });
        assert!(keep_lease("", "build").0.is_none(), "no chat, nothing to keep");
    }

    /// A stand-in UEFN: its private bytes are set by the test; a trim takes its working set
    /// from 8 GB to 2 GB and is counted.
    struct StandIn {
        private_gb: std::sync::Mutex<f64>,
        trims: std::sync::atomic::AtomicUsize,
        /// Windows refuses the trim.
        refuses: AtomicBool,
    }

    impl StandIn {
        fn new(private_gb: f64) -> StandIn {
            StandIn { private_gb: std::sync::Mutex::new(private_gb), trims: Default::default(), refuses: AtomicBool::new(false) }
        }
        fn grow_to(&self, gb: f64) {
            *self.private_gb.lock().unwrap() = gb;
        }
        fn trims(&self) -> usize {
            self.trims.load(Ordering::SeqCst)
        }
    }

    impl UefnPc for StandIn {
        fn biggest(&self) -> Option<crate::proc::Proc> {
            let private = (*self.private_gb.lock().unwrap() * GB) as u64;
            Some(crate::proc::Proc { pid: 77, name: "UnrealEditorFortnite-Win64-Shipping.exe".into(), private, rss: (8.0 * GB) as u64, started: 1000.5, ..Default::default() })
        }
        fn working_set(&self, _pid: i64) -> Option<u64> {
            Some(((if self.trims() > 0 { 2.0 } else { 8.0 }) * GB) as u64)
        }
        fn trim(&self, _pid: i64) -> bool {
            if self.refuses.load(Ordering::SeqCst) {
                return false;
            }
            self.trims.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("ducky-memory-{}", crate::api::uuid4()))
    }

    #[test]
    fn a_heavy_call_on_a_grown_uefn_frees_its_ram_once() {
        let (dir, uefn, busy) = (scratch(), StandIn::new(1.0), AtomicBool::new(false));
        // The first heavy call only anchors UEFN's size.
        assert_eq!(free_after_heavy(true, &dir, 4.0, 100.0, &uefn, &busy), None);
        assert!(dir.join(BASELINE_FILE).exists() && uefn.trims() == 0);
        uefn.grow_to(6.0);
        assert_eq!(free_after_heavy(true, &dir, 4.0, 200.0, &uefn, &busy), Some((5.0, 6.0)));
        assert_eq!(uefn.trims(), 1);
        let note: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(FREED_FILE)).unwrap()).unwrap();
        assert_eq!((note["freed_gb"].as_f64(), note["at"].as_f64(), note["why"].as_str()), (Some(6.0), Some(200.0), Some(FREED_WHY)));
        assert!(!busy.load(Ordering::SeqCst), "the next free may run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_light_call_frees_nothing_and_reads_nothing() {
        let (dir, uefn, busy) = (scratch(), StandIn::new(1.0), AtomicBool::new(false));
        assert_eq!(free_after_heavy(false, &dir, 4.0, 100.0, &uefn, &busy), None);
        assert!(!dir.join(BASELINE_FILE).exists(), "a light call anchors nothing");
        assert!(free_after_heavy(true, &dir, 4.0, 100.0, &uefn, &busy).is_none());
        uefn.grow_to(9.0);
        assert_eq!(free_after_heavy(false, &dir, 4.0, 200.0, &uefn, &busy), None);
        assert_eq!(uefn.trims(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_heavy_calls_inside_the_gap_free_once() {
        let (dir, uefn, busy) = (scratch(), StandIn::new(1.0), AtomicBool::new(false));
        assert!(free_after_heavy(true, &dir, 4.0, 100.0, &uefn, &busy).is_none());
        uefn.grow_to(7.0);
        assert!(free_after_heavy(true, &dir, 4.0, 200.0, &uefn, &busy).is_some());
        assert!(free_after_heavy(true, &dir, 4.0, 200.0 + FREE_GAP_S - 1.0, &uefn, &busy).is_none());
        assert_eq!(uefn.trims(), 1);
        assert!(free_after_heavy(true, &dir, 4.0, 200.0 + FREE_GAP_S + 1.0, &uefn, &busy).is_some(), "past the gap it frees again");
        assert_eq!(uefn.trims(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_uefn_under_the_limit_or_a_free_already_running_frees_nothing() {
        let (dir, uefn) = (scratch(), StandIn::new(1.0));
        let free = AtomicBool::new(false);
        assert!(free_after_heavy(true, &dir, 4.0, 100.0, &uefn, &free).is_none());
        uefn.grow_to(4.9);
        assert!(free_after_heavy(true, &dir, 4.0, 200.0, &uefn, &free).is_none(), "3.9 GB grown is under 4 GB");
        uefn.grow_to(8.0);
        let running = AtomicBool::new(true);
        assert!(free_after_heavy(true, &dir, 4.0, 300.0, &uefn, &running).is_none());
        assert_eq!(uefn.trims(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_trim_counts_once_with_how_much_uefn_grew_and_gave_back() {
        let (dir, uefn, busy) = (scratch(), StandIn::new(1.0), AtomicBool::new(false));
        let count = |now: f64| memory_count(free_after_heavy(true, &dir, 4.0, now, &uefn, &busy));
        assert!(count(100.0).is_none(), "anchoring the baseline trims nothing and counts nothing");
        uefn.grow_to(6.0);
        let (name, fields, with_release) = count(200.0).expect("a trim that ran counts");
        assert_eq!((name, with_release), ("uefn.memory", true));
        // Grown 5 GB since the baseline; the working set went from 8 GB to 2 GB.
        assert_eq!((fields["grown_gb"].as_f64(), fields["freed_gb"].as_f64()), (Some(5.0), Some(6.0)));
        let row = crate::api::usage::validate(name, &fields).expect("a listed event");
        assert!(row.contains_key("grown") && row.contains_key("freed"), "no number is dropped on the way out: {row:?}");
        assert!(count(200.0 + FREE_GAP_S - 1.0).is_none(), "a free skipped inside the gap counts nothing");
        assert_eq!(uefn.trims(), 1, "one trim, one count");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_skipped_or_refused_trim_counts_nothing() {
        let (dir, uefn, busy) = (scratch(), StandIn::new(1.0), AtomicBool::new(false));
        assert!(memory_count(free_after_heavy(true, &dir, 4.0, 100.0, &uefn, &busy)).is_none());
        uefn.grow_to(9.0);
        assert!(memory_count(free_after_heavy(false, &dir, 4.0, 200.0, &uefn, &busy)).is_none(), "a light call");
        uefn.refuses.store(true, Ordering::SeqCst);
        assert!(memory_count(free_after_heavy(true, &dir, 4.0, 300.0, &uefn, &busy)).is_none(), "Windows said no");
        assert!(!dir.join(FREED_FILE).exists(), "a refused trim leaves no note, so the next heavy call tries again");
        uefn.refuses.store(false, Ordering::SeqCst);
        assert!(memory_count(free_after_heavy(true, &dir, 4.0, 301.0, &uefn, &busy)).is_some());
        assert_eq!(uefn.trims(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
