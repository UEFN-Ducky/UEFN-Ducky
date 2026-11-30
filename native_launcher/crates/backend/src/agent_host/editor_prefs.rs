//! The Workflows editor's own settings on this PC (`backend/automations/editor_prefs.py`):
//! grid, snap, tool, panel sizes, panel zoom, folded list, in `<app data>/workflow_editor.json`
//! so they survive a WebView storage wipe.
//!
//! ponytail: plain file IO on the calling task (one small file).

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::store::pyjson::dumps_ascii;

const KEYS: [&str; 6] = ["grid", "snap", "tool", "collapsed", "panelWidths", "panelZoom"];
const MAX_BYTES: usize = 16_000;

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("workflow_editor.json")
}

/// `load`: the known keys saved, in `KEYS` order; nothing when the file is missing or bad.
pub fn load(data_dir: &Path) -> Map<String, Value> {
    let saved = std::fs::read_to_string(path(data_dir)).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let mut out = Map::new();
    if let Some(Value::Object(data)) = saved {
        for key in KEYS {
            if let Some(value) = data.get(key) {
                out.insert(key.into(), value.clone());
            }
        }
    }
    out
}

/// `save`: merge the known keys of `prefs` into what is saved; anything else is ignored.
/// An unchanged save writes nothing (the view saves on every mount, resize and zoom).
pub fn save(data_dir: &Path, prefs: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let current = load(data_dir);
    let mut merged = current.clone();
    for key in KEYS {
        if let Some(value) = prefs.get(key) {
            merged.insert(key.into(), value.clone());
        }
    }
    let text = dumps_ascii(&Value::Object(merged.clone()));
    if text.len() > MAX_BYTES {
        return Err("Editor settings are too large".into());
    }
    if merged != current {
        let file = path(data_dir);
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let tmp = file.with_file_name(format!("workflow_editor.json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &file)).map_err(|e| e.to_string())?;
    }
    Ok(merged)
}

/// `workflow_editor_prefs`.
pub fn get_method(data_dir: &Path) -> Value {
    json!({"ok": true, "prefs": load(data_dir)})
}

/// `set_workflow_editor_prefs(prefs)`: a refusal is `{"ok": false, "error": …}`, as Python's `_refused`.
pub fn set_method(data_dir: &Path, args: &Map<String, Value>) -> Value {
    let prefs = args.get("prefs").and_then(Value::as_object).cloned().unwrap_or_default();
    match save(data_dir, &prefs) {
        Ok(saved) => json!({"ok": true, "prefs": saved}),
        Err(why) => json!({"ok": false, "error": why}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_known_keys_and_refuses_big() {
        let dir = std::env::temp_dir().join(format!("ducky-editor-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load(&dir).is_empty());
        save(&dir, json!({"grid": "dots", "snap": false, "junk": 1}).as_object().unwrap()).unwrap();
        let saved = save(&dir, json!({"panelZoom": {"list": 1.2}}).as_object().unwrap()).unwrap();
        assert_eq!(Value::Object(saved), json!({"grid": "dots", "snap": false, "panelZoom": {"list": 1.2}}));
        let big = json!({"tool": "x".repeat(MAX_BYTES)});
        assert_eq!(save(&dir, big.as_object().unwrap()).unwrap_err(), "Editor settings are too large");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
