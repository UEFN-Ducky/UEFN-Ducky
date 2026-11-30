//! Reports from the window's panels: a plugin panel's error (`plugin_panel_error`), its tab
//! shown or closed (`report_plugin_panel`), and UEFN's own errors pulled into Settings →
//! Errors (`pull_editor_log`).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{Fields, Out};
use crate::api::privacy::scrub;
use crate::api::reports::record_error;
use crate::api::Api;
use crate::bridge::listener::{listener, BridgeError};
use crate::store::events;
use crate::store::pyjson::{pystr, truthy};

/// `panel_plugin_check._KEEP` / `_MAX_AGE_S`.
const KEEP: i64 = 500;
const MAX_AGE_S: f64 = 30.0 * 86400.0;

fn text(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `record_panel_error` → `record("plugin_panel_error", …)`: one row in the events log.
pub(super) async fn plugin_panel_error(api: Arc<Api>, args: Fields) -> Out {
    let pid = text(&args, "plugin_id").trim().to_lowercase();
    if pid.is_empty() {
        return Ok(json!({"ok": true}));
    }
    let now = crate::store::now();
    let message = cut(&scrub(&text(&args, "message")), 2000);
    let kind = text(&args, "kind");
    let mut row = Map::from_iter([("ts".into(), json!(now)), ("plugin_id".into(), json!(pid)), ("message".into(), json!(message))]);
    for (key, value) in [
        ("panel", cut(&text(&args, "panel_id"), 64)),
        ("kind", cut(if kind.is_empty() { "error" } else { &kind }, 16)),
        ("stack", cut(&text(&args, "stack"), 4000)),
    ] {
        if !value.is_empty() {
            row.insert(key.into(), json!(scrub(&value)));
        }
    }
    // "Never raises", as Python's.
    if let Ok(store) = api.repos.store().await {
        let source = "plugin_panel_error".to_string();
        if events::insert(store, source.clone(), now, pid, message, Value::Object(row)).await.is_ok() {
            let _ = events::trim(store, source, now - MAX_AGE_S, KEEP).await;
        }
    }
    Ok(json!({"ok": true}))
}

/// `note_panel`; answers `None` and never raises.
pub(super) async fn report_plugin_panel(api: Arc<Api>, args: Fields) -> Out {
    let window = text(&args, "window_id");
    let window = if window.is_empty() { "main".to_string() } else { window };
    let flag = |name: &str| args.get(name).is_none_or(truthy);
    if let Ok(store) = api.repos.store().await {
        let _ = crate::plugins::panel_presence::note_panel(store, &window, &text(&args, "tab_id"), flag("visible"), flag("open")).await;
    }
    Ok(Value::Null)
}

/// UEFN's last 200 `Error` lines into the error log; quiet while UEFN is closed.
pub(super) async fn pull_editor_log(api: Arc<Api>, _args: Fields) -> Out {
    let params = json!({"last_n": 200, "filter_str": "Error"});
    match listener().send("", "get_editor_log", &params, 6.0).await {
        Ok(result) => {
            for line in result["lines"].as_array().into_iter().flatten() {
                record_error(&api, "editor", &pystr(line)).await;
            }
        }
        Err(BridgeError::Offline(_)) => {}
        Err(e) => record_error(&api, "panel", &format!("Pull editor log failed: {}", e.message())).await,
    }
    Ok(Value::Null)
}
