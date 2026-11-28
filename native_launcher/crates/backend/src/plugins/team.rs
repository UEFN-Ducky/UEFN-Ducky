//! Team sync's core part (`uefn_plugins/team_engine.py`): this PC's device id, the push
//! after a sync round and the team timing settings.
//!
//! ponytail: the engine facade, `LiveApi` and the areas dispatch into the provider
//! plugin's code and stay in the sidecar; they read the device id this file keeps.

use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};

use crate::store::pyjson::pystr;
use crate::store::Store;

pub const DEVICE_KEY: &str = "space_device_id";
pub const DEBOUNCE_S: f64 = 10.0;
pub const ACTIVE_EVERY_S: f64 = 60.0;
pub const TEAM_SEND_DELAY_RANGE: (f64, f64) = (0.0, 60.0);
pub const TEAM_POLL_RANGE: (f64, f64) = (30.0, 600.0);

/// This install's device id: a random id made once and kept (never a hardware id). The
/// first process to ask makes it (`INSERT OR IGNORE`); everyone reads the same one.
pub async fn device_id(store: &Store) -> Result<String, String> {
    let read = |conn: &rusqlite::Connection| conn.query_row("SELECT value FROM meta WHERE key=?1", [DEVICE_KEY], |r| r.get::<_, String>(0)).optional();
    if let Some(id) = store.readers.read(read).await.map_err(|e| e.to_string())? {
        return Ok(id);
    }
    let fresh = crate::api::uuid4().replace('-', "");
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
    store
        .writer
        .write("team::device_id", move |conn| {
            conn.execute("INSERT OR IGNORE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", rusqlite::params![DEVICE_KEY, fresh, at])?;
            conn.query_row("SELECT value FROM meta WHERE key=?1", [DEVICE_KEY], |r| r.get::<_, String>(0))
        })
        .await
        .map_err(|e| e.to_string())
}

/// `synced_event(out)`: the push after a round, `plugins` it changed, their `keys` when
/// known, and `synced` (every bar refreshes).
pub fn synced_event(out: &Value) -> Value {
    let plugins: Vec<String> = out["changed"].as_array().map(|rows| rows.iter().map(pystr).collect()).unwrap_or_default();
    let mut event = json!({"type": "plugin_scope_changed", "plugins": plugins, "synced": true});
    if let Some(keys) = out["keys"].as_object().filter(|keys| !keys.is_empty()) {
        let kept: Map<String, Value> = keys
            .iter()
            .filter(|(plugin, _)| plugins.contains(plugin))
            .map(|(plugin, rows)| (plugin.clone(), json!(rows.as_array().map(|rows| rows.iter().map(pystr).collect::<Vec<_>>()).unwrap_or_default())))
            .collect();
        event["keys"] = Value::Object(kept);
    }
    event
}

/// Python's `float(value)` for a settings value: a number, a bool, or numeric text.
fn as_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(text) => {
            let text = text.trim().replace('_', "");
            match text.to_ascii_lowercase().trim_start_matches(['+', '-']) {
                "inf" | "infinity" => Some(if text.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY }),
                "nan" => Some(f64::NAN),
                _ => text.parse().ok(),
            }
        }
        _ => None,
    }
}

/// `clamp_team_settings(delay, poll)`: `(send delay, poll interval)` in range; a value
/// that isn't a number (or is NaN) is its default.
pub fn clamp_team_settings(delay: &Value, poll: &Value) -> (f64, f64) {
    let one = |value: &Value, (lo, hi): (f64, f64), default: f64| match as_float(value) {
        Some(got) if !got.is_nan() => got.clamp(lo, hi),
        _ => default,
    };
    (one(delay, TEAM_SEND_DELAY_RANGE, DEBOUNCE_S), one(poll, TEAM_POLL_RANGE, ACTIVE_EVERY_S))
}

/// For the parity tests (`/__rs/plugins/team/{function}`).
pub async fn probe(store: &Store, function: &str, body: &Value) -> Value {
    let answer = match function {
        "device_id" => device_id(store).await.map(Value::String),
        "synced_event" => Ok(synced_event(&body["out"])),
        "clamp_team_settings" => {
            let (delay, poll) = clamp_team_settings(&body["delay"], &body["poll"]);
            Ok(json!([delay, poll]))
        }
        "person" => {
            let names = body["names"].as_array().cloned().unwrap_or_default();
            Ok(json!(super::ledger::person(&names, body["fallback"].as_str().unwrap_or(super::ledger::TEAMMATE))))
        }
        _ => Err(format!("unknown function: {function}")),
    };
    match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_clamp_as_python() {
        assert_eq!(clamp_team_settings(&json!(5), &json!(120)), (5.0, 120.0));
        assert_eq!(clamp_team_settings(&json!(-3), &json!(9999)), (0.0, 600.0));
        assert_eq!(clamp_team_settings(&json!("abc"), &Value::Null), (DEBOUNCE_S, ACTIVE_EVERY_S));
        assert_eq!(clamp_team_settings(&json!("nan"), &json!(" 45 ")), (DEBOUNCE_S, 45.0));
        assert_eq!(clamp_team_settings(&json!(true), &json!("inf")), (1.0, 600.0));
    }

    #[test]
    fn the_round_event_keeps_only_changed_plugins_keys() {
        let event = synced_event(&json!({"changed": ["a"], "keys": {"a": ["x"], "b": ["y"]}}));
        assert_eq!(event, json!({"type": "plugin_scope_changed", "plugins": ["a"], "synced": true, "keys": {"a": ["x"]}}));
        assert_eq!(synced_event(&json!({})), json!({"type": "plugin_scope_changed", "plugins": [], "synced": true}));
    }
}
