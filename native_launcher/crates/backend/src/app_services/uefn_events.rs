//! Anonymous counts of what UEFN itself does to agents (`frontend/uefn_events.py`): popups,
//! deadlines, builds, memory, Epic's answers, each tagged with the UEFN release so Epic
//! feedback reads per release. Words and buckets only (`usage::validate` drops the rest).
//!
//! Each `send_*` returns at once: the event is queued on its own task and never fails a call.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::api::usage::track;
use crate::api::Api;
use crate::store::kv;

type Fields = Map<String, Value>;

const RELEASE_TTL: Duration = Duration::from_secs(300);
/// 43.x `describe_toolset`; 44.00 `describe_toolsets` and `describe_tools`.
const DESCRIBE_TOOLS: [&str; 4] = ["list_toolsets", "describe_toolset", "describe_toolsets", "describe_tools"];

static RELEASE: Mutex<Option<(Instant, String)>> = Mutex::new(None);
/// state -> the UTC day already sent, so a probe reads no database.
static STATUS_DAY: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
static BRANCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Release-(\d+\.\d+)").expect("a fixed pattern"));

/// One event: its name, its props, and whether the UEFN release goes with it.
pub type Event = (&'static str, Fields, bool);

fn props(value: Value) -> Fields {
    value.as_object().cloned().unwrap_or_default()
}

/// `release_of`: "43.10" from the `Build.version` three folders above UEFN's exe.
#[allow(clippy::disallowed_methods)] // a blocking thread's
pub fn release_of(exe: &Path) -> String {
    let Some(base) = exe.parent().and_then(Path::parent).and_then(Path::parent) else { return String::new() };
    let Some(data) = std::fs::read_to_string(base.join("Build").join("Build.version")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else {
        return String::new();
    };
    let branch = data.get("BranchName").filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default();
    BRANCH.captures(&branch).map(|c| c[1].to_string()).unwrap_or_default()
}

/// `uefn_release`: the running UEFN's release, or "", kept for five minutes.
pub async fn uefn_release() -> String {
    if let Some((at, value)) = RELEASE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if at.elapsed() < RELEASE_TTL {
            return value.clone();
        }
    }
    let scan = || {
        let procs = crate::proc::table();
        procs.values().filter(|p| p.name.to_lowercase().starts_with("unrealeditorfortnite")).map(|p| release_of(Path::new(&crate::proc::cmdline(p.pid).1))).find(|r| !r.is_empty()).unwrap_or_default()
    };
    let value = tokio::task::spawn_blocking(scan).await.unwrap_or_default();
    *RELEASE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), value.clone()));
    value
}

/// Queue `event` on its own task; dropped in a process that is not the app.
pub fn send((name, mut fields, with_release): Event) {
    let Some(api) = crate::bridge::island_host::app() else { return };
    tokio::spawn(async move {
        if with_release {
            fields.insert("uefn".into(), uefn_release().await.into());
        }
        track(api, name, &fields).await;
    });
}

pub fn popup_kind(title: &str) -> &'static str {
    let t = title.to_lowercase();
    let words = [("verse", "verse_error"), ("crash", "crash"), ("check out", "checkout"), ("checkout", "checkout"), ("save", "save"), ("message", "message")];
    words.iter().find(|(word, _)| t.contains(word)).map_or("other", |(_, kind)| kind)
}

/// An Epic UEFN call hit its own deadline; `reason` is `call_limits.stall_reason`'s.
pub fn deadline(reason: &str, heavy: bool, steps: i64) -> Event {
    ("epic.deadline", props(json!({"reason": reason, "heavy": if heavy { "y" } else { "n" }, "steps": if steps > 1 { "many" } else { "one" }})), true)
}

/// A UEFN window held a call or a build (`during`: call | build).
pub fn popup(title: &str, during: &str) -> Event {
    ("uefn.popup", props(json!({"kind": popup_kind(title), "during": during})), true)
}

pub fn verse_build(result: &str, took_s: f64) -> Event {
    ("verse.build", props(json!({"result": result, "took_s": took_s})), true)
}

pub fn memory(grown_gb: Option<f64>, freed_gb: f64) -> Event {
    let mut fields = props(json!({"freed_gb": freed_gb}));
    if let Some(grown) = grown_gb {
        fields.insert("grown_gb".into(), grown.into());
    }
    ("uefn.memory", fields, true)
}

/// A chat that waited for another chat's editor lease; nothing without a wait.
pub fn lease(waited_s: f64, gave_up: bool) -> Option<Event> {
    (waited_s > 0.0).then(|| ("editor.lease", props(json!({"outcome": if gave_up { "gave_up" } else { "waited" }, "waited_s": waited_s})), false))
}

/// One successful Epic answer: discovery size, and answers that read as success but aren't.
pub fn answer(tool: &str, text: &str) -> Vec<Event> {
    let mut out = Vec::new();
    if DESCRIBE_TOOLS.contains(&tool) {
        out.push(("epic.describe", props(json!({"tool": tool, "chars_n": text.chars().count()})), true));
    }
    if text.replace(' ', "").contains(r#""returnValue":"{}""#) {
        out.push(("epic.answer", props(json!({"kind": "empty_props"})), true));
    } else if text.contains("VerseStringProperty") && text.contains("not implemented") {
        out.push(("epic.answer", props(json!({"kind": "verse_string"})), true));
    }
    out
}

/// `epic_status`: Epic's MCP port state, once per UTC day per state (kept in `meta`).
pub async fn epic_status(api: &Api, reason: &str) -> Option<Event> {
    let state = match reason {
        "" => "online",
        "unreachable" | "disabled" | "port_taken" | "other_editor" => reason,
        _ => "other",
    };
    let today = crate::api::update::network::utc_day(crate::store::now());
    {
        let mut days = STATUS_DAY.lock().unwrap_or_else(|e| e.into_inner());
        if days.get(state) == Some(&today) {
            return None;
        }
        days.insert(state.to_string(), today.clone());
    }
    let key = format!("uefn_events.epic_status.{state}");
    let store = api.repos.store().await.ok()?;
    if kv::meta_get(store, key.clone()).await.ok()?.as_deref() == Some(today.as_str()) {
        return None;
    }
    kv::meta_set(store, key, today).await.ok()?;
    Some(("epic.status", props(json!({"state": state})), true))
}

/// The parity probe's view of events: `[{name, props, release}]`.
pub fn shown(events: impl IntoIterator<Item = Event>) -> Value {
    events.into_iter().map(|(name, fields, release)| json!({"name": name, "props": fields, "release": release})).collect()
}
