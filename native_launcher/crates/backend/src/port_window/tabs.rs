//! Cross-window tab ownership (`tab_registry.py`): ONE tab per file or chat across the main
//! window and its focus windows.
//!
//! Ownership is derived, not stored: each window reports its open tabs (every 10 s, so a
//! restart heals itself) and a tab's owner is the live window that reports it. A claim
//! commits ownership first, so a report sent before it cannot undo it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

/// Windows heartbeat their reports every 10 s; one older than this is a closed or crashed
/// window and never owns a tab.
const STALE_S: f64 = 30.0;

#[derive(Default)]
struct Registry {
    window_tabs: HashMap<String, (f64, HashSet<String>)>,
    claims: HashMap<String, String>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `report_open_tabs(window_id, tab_ids)`: the tabs a window has open now.
pub fn report(window_id: &str, tab_ids: &[String]) {
    report_at(window_id, tab_ids, now());
}

fn report_at(window_id: &str, tab_ids: &[String], at: f64) {
    let wid = window_id.trim();
    let wid = if wid.is_empty() { "main" } else { wid };
    let tabs = tab_ids.iter().filter(|t| !t.is_empty()).cloned().collect();
    registry().window_tabs.insert(wid.to_string(), (at, tabs));
}

pub(crate) fn claim(tab_id: &str, window_id: &str) {
    let mut reg = registry();
    reg.claims.insert(tab_id.to_string(), window_id.to_string());
    let mut tabs = reg.window_tabs.get(window_id).map(|(_, tabs)| tabs.clone()).unwrap_or_default();
    tabs.insert(tab_id.to_string());
    reg.window_tabs.insert(window_id.to_string(), (now(), tabs));
}

/// `find_tab_owner`: the LIVE window holding `tab_id`, other than `exclude` ("" if none).
pub fn find_owner(tab_id: &str, exclude: &str) -> String {
    let now = now();
    let mut reg = registry();
    if let Some(claimed) = reg.claims.get(tab_id).cloned() {
        let live = reg.window_tabs.get(&claimed).is_some_and(|(at, tabs)| now - at <= STALE_S && tabs.contains(tab_id));
        if live {
            return if claimed != exclude { claimed } else { String::new() };
        }
        reg.claims.remove(tab_id);
    }
    reg.window_tabs.retain(|_, (at, _)| now - *at <= STALE_S);
    // ponytail: Python walks its dict in insertion order; two live windows reporting the
    // same tab is the one case where the pick may differ, and claims rule that out.
    let mut owners: Vec<&String> = reg.window_tabs.iter().filter(|(wid, (_, tabs))| *wid != exclude && tabs.contains(tab_id)).map(|(wid, _)| wid).collect();
    owners.sort();
    owners.first().map(|wid| wid.to_string()).unwrap_or_default()
}

/// A test's clock: `window_id`'s last report `seconds` older, as if no report came since.
#[cfg(test)]
pub(crate) fn backdate(window_id: &str, seconds: f64) {
    if let Some((at, _)) = registry().window_tabs.get_mut(window_id) {
        *at -= seconds;
    }
}

/// `drop_window`: a closed window owns nothing.
pub fn drop_window(window_id: &str) {
    let mut reg = registry();
    reg.window_tabs.remove(window_id);
    reg.claims.retain(|_, owner| owner != window_id);
}

/// Commit ownership, then tell the other windows to close their copy.
pub async fn claim_tab(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let tab_id = args.get("tab_id").map(pystr).unwrap_or_default();
    let wid = Some(arg(&args, "window_id")).filter(|w| !w.is_empty()).unwrap_or_else(|| "main".into());
    claim(&tab_id, &wid);
    api.publish(vec![json!({"type": "tab_claimed", "tab_id": tab_id, "window_id": wid})]);
    Ok(Value::Null)
}

pub async fn get_tab_owner(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(find_owner(&args.get("tab_id").map(pystr).unwrap_or_default(), "").into())
}

/// VS Code's single-tab rule: raise the window that owns `tab_id`; the tab itself
/// activates on the `tab_focus_request` push. ok=false when no OTHER window owns it (the
/// caller opens it itself and claims it).
///
/// The OS window is not raised here: raising one is the window's own call
/// (`raise_focus_window`, `REMOTE_DENY`), which the shell never serves over HTTP. The
/// owning page raises itself on the push.
pub async fn focus_tab(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let tab_id = args.get("tab_id").map(pystr).unwrap_or_default();
    let asking = Some(arg(&args, "requesting_window")).filter(|w| !w.is_empty()).unwrap_or_else(|| "main".into());
    let owner = find_owner(&tab_id, &asking);
    if owner.is_empty() {
        return Ok(json!({"ok": false, "window_id": ""}));
    }
    api.publish(vec![json!({"type": "tab_focus_request", "tab_id": tab_id, "window_id": owner})]);
    Ok(json!({"ok": true, "window_id": owner}))
}

/// Parity probe (`POST /__rs/port_window/{what}`): `report` (with `age`, seconds ago),
/// `owner` (`find_tab_owner` with `exclude`), `drop` and `reset`.
pub fn probe(what: &str, body: &Value) -> Value {
    let text = |key: &str| body.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    match what {
        "report" => {
            let tabs: Vec<String> = body["tab_ids"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
            report_at(&text("window_id"), &tabs, now() - body["age"].as_f64().unwrap_or(0.0));
            Value::Null
        }
        "owner" => find_owner(&text("tab_id"), &text("exclude")).into(),
        "drop" => {
            drop_window(&text("window_id"));
            Value::Null
        }
        "reset" => {
            *registry() = Registry::default();
            Value::Null
        }
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}
