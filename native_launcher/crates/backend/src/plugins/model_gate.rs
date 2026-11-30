//! Each plugin's Allowed models list for its sensitive tools (`plugin_host/model_gate.py`),
//! kept in `<AppData>/plugin_allowed_models.json`: read, saved, and matched to a run's model.
//!
//! ponytail: `block_reason` reads the calling run's identity and stays in the sidecar; it
//! reads the file this module writes.

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use crate::store::pyjson::{dumps, pystr};

const FILE: &str = "plugin_allowed_models.json";
static LOCK: Mutex<()> = Mutex::new(());

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

/// Every plugin's list; a missing or broken file is none.
fn read_all(data_dir: &Path) -> Map<String, Value> {
    let raw: Value = std::fs::read_to_string(path(data_dir)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or(Value::Null);
    let mut out = Map::new();
    for (pid, models) in raw.as_object().into_iter().flatten() {
        if let Some(models) = models.as_array() {
            let kept: Vec<Value> = models.iter().map(|m| pystr(m).trim().to_string()).filter(|m| !m.is_empty()).map(Value::String).collect();
            out.insert(pid.clone(), Value::Array(kept));
        }
    }
    out
}

pub fn allowed_models(data_dir: &Path, plugin_id: &str) -> Vec<String> {
    let all = read_all(data_dir);
    all.get(&plugin_id.trim().to_lowercase()).and_then(Value::as_array).map(|rows| rows.iter().map(pystr).collect()).unwrap_or_default()
}

/// Save one plugin's list (trimmed, no repeats; empty drops the plugin): what was saved.
pub fn set_allowed_models(data_dir: &Path, plugin_id: &str, models: &[Value]) -> Result<Vec<String>, String> {
    let pid = plugin_id.trim().to_lowercase();
    if pid.is_empty() {
        return Err("plugin id required".into());
    }
    let mut clean: Vec<String> = Vec::new();
    for model in models {
        // Python's `str(m or "")`: a falsy value is ''.
        let text = if crate::store::pyjson::truthy(model) { pystr(model).trim().to_string() } else { String::new() };
        if !text.is_empty() && !clean.contains(&text) {
            clean.push(text);
        }
    }
    let _held = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut data = read_all(data_dir);
    if clean.is_empty() {
        data.remove(&pid);
    } else {
        data.insert(pid, json!(clean));
    }
    let target = path(data_dir);
    let temp = target.with_extension("json.tmp");
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    std::fs::write(&temp, dumps(&Value::Object(data))).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, &target).map_err(|e| e.to_string())?;
    Ok(clean)
}

/// Catalog ids may carry a provider prefix (`anthropic/claude-opus-5-5`) the run's model
/// lacks, or the other way round.
pub fn same_model(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().to_lowercase(), b.trim().to_lowercase());
    !a.is_empty() && !b.is_empty() && (a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}")))
}

pub fn model_allowed(data_dir: &Path, plugin_id: &str, model: &str) -> bool {
    allowed_models(data_dir, plugin_id).iter().any(|m| same_model(m, model))
}

/// For the parity tests (`/__rs/plugins/model_gate/{function}`).
pub fn probe(data_dir: &Path, function: &str, body: &Value) -> Value {
    let text = |name: &str| body[name].as_str().unwrap_or("").to_string();
    let answer: Result<Value, String> = match function {
        "allowed_models" => Ok(json!(allowed_models(data_dir, &text("plugin_id")))),
        "set_allowed_models" => set_allowed_models(data_dir, &text("plugin_id"), body["models"].as_array().map(Vec::as_slice).unwrap_or(&[])).map(|saved| json!(saved)),
        "same_model" => Ok(json!(same_model(&text("a"), &text("b")))),
        "model_allowed" => Ok(json!(model_allowed(data_dir, &text("plugin_id"), &text("model")))),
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
    fn prefixed_ids_match_either_way() {
        assert!(same_model("anthropic/claude-opus-5-5", "Claude-Opus-5-5"));
        assert!(same_model("gpt-5", "openai/gpt-5"));
        assert!(!same_model("gpt-5", "gpt-5-mini") && !same_model("", ""));
    }

    #[test]
    fn a_saved_list_reads_back_clean() {
        let dir = std::env::temp_dir().join(format!("mg-{}", crate::api::uuid4()));
        let saved = set_allowed_models(&dir, " Forge ", &[json!(" a/m1 "), json!("a/m1"), Value::Null, json!(""), json!("m2")]).unwrap();
        assert_eq!(saved, vec!["a/m1", "m2"]);
        assert_eq!(allowed_models(&dir, "forge"), vec!["a/m1", "m2"]);
        assert!(model_allowed(&dir, "FORGE", "m1") && !model_allowed(&dir, "forge", "m3"));
        assert_eq!(set_allowed_models(&dir, "forge", &[]).unwrap(), Vec::<String>::new());
        assert!(allowed_models(&dir, "forge").is_empty());
        assert_eq!(set_allowed_models(&dir, " ", &[]), Err("plugin id required".into()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
