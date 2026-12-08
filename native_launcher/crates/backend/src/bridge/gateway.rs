//! The editor lease (`backend/bridge/editor_gateway.py`): one chat drives UEFN at a time.
//! A write takes the lease for its chat and renews it; after [`LEASE_IDLE_S`] without a
//! call it lapses. Another chat's write waits its turn and is never refused before
//! [`LEASE_WAIT_S`]; reads and calls with no chat always pass. The lease is the same file
//! Python's gateway reads (`editor_lease.json`), so both backends share one turn.
//!
//! Not here (yet): the memory growth baseline and its working-set trim (Windows-only,
//! after heavy calls), and running a call on a linked PC.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const LEASE_IDLE_S: f64 = 60.0;
pub const LEASE_POLL_S: f64 = 0.5;
pub const LEASE_WAIT_S: f64 = 90.0;
pub const LEASE_FILE: &str = "editor_lease.json";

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

/// Take or renew the lease for `chat`; false while another chat holds it.
pub async fn try_lease(chat: &str, op: &str) -> bool {
    if chat.is_empty() {
        return true;
    }
    let _one = LEASE_LOCK.lock().await;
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
    while !try_lease(chat, op).await {
        if waited >= LEASE_WAIT_S {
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
    Ok(())
}

/// Give the lease back early.
pub async fn release_lease(chat: &str) {
    let _one = LEASE_LOCK.lock().await;
    if read_lease().await["chat_id"] == chat {
        write_lease(&json!({})).await;
    }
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

/// `epic.epic_tool_heavy`: for `call_tool`, the inner tool and its own arguments.
pub fn epic_tool_heavy(tool: &str, arguments: &Value) -> bool {
    if tool != "call_tool" {
        return is_heavy_op(tool, arguments);
    }
    let inner = match &arguments["arguments"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
        Value::Object(_) => arguments["arguments"].clone(),
        _ => json!({}),
    };
    let tool = arguments["tool_name"].as_str().unwrap_or_default();
    // 44.00: Verse's BuildAll sits in SolarisEditor.VerseSourceEditorSubsystem, named apart from the tool.
    let verse_build = arguments["toolset_name"].as_str().unwrap_or_default().to_lowercase().contains("verse") && tool.to_lowercase().contains("build");
    verse_build || is_heavy_op(tool, &inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heavy_ops() {
        assert!(is_heavy_op("execute_python", &json!({})));
        assert!(is_heavy_op("VerseToolset.Build", &json!({})));
        assert!(epic_tool_heavy("call_tool", &json!({"toolset_name": "SolarisEditor.VerseSourceEditorSubsystem", "tool_name": "BuildAll"})));
        assert!(!epic_tool_heavy("call_tool", &json!({"toolset_name": "SolarisEditor.VerseSourceEditorSubsystem", "tool_name": "ReadFile"})));
        assert!(is_heavy_op("FindActors", &json!({"limit": 5})));
        assert!(!is_heavy_op("FindActors", &json!({"class": "Light"})));
        assert!(!is_heavy_op("get_level_info", &json!({})));
        assert!(epic_tool_heavy("call_tool", &json!({"tool_name": "ImportAsset", "arguments": "{}"})));
        assert_eq!(snake("FindActorsByClass"), "find_actors_by_class");
    }
}
