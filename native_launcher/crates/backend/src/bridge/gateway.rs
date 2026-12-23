//! The editor lease (`backend/bridge/editor_gateway.py`): one chat drives UEFN at a time.
//! A write takes the lease for its chat and renews it; after [`LEASE_IDLE_S`] without a
//! call it lapses. Another chat's write waits its turn and is never refused before
//! [`LEASE_WAIT_S`]; reads and calls with no chat always pass. The lease is the same file
//! Python's gateway reads (`editor_lease.json`), so both backends share one turn.
//!
//! Not here (yet): the memory growth baseline and its working-set trim (Windows-only,
//! after heavy calls), and running a call on a linked PC.

use std::path::PathBuf;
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

/// Give the lease back early.
pub async fn release_lease(chat: &str) {
    let _one = LEASE_LOCK.lock().await;
    let _os = os_lock().await;
    if read_lease().await["chat_id"] == chat {
        write_lease(&json!({})).await;
    }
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
    "start_play", "import", "execute_python", "get_all_actors",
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

/// `is_heavy_op`: a Verse build, a play session, an import, `execute_python`, an unfiltered census.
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
fn split_epic_call(arguments: &Value) -> (String, String, Value) {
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
}
