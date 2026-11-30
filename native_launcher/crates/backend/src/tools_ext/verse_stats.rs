//! `verse_stats.record_compile`: one Verse build with errors, as a `verse_stat` row.
//! (`summarize` is `api/reports_tools.rs`, `record_tool_failure` `tools/verse/wire_preflight.rs`.)

use serde_json::{json, Map, Value};

/// `MAX_FILES_PER_ENTRY`.
const MAX_FILES: usize = 50;

/// The row's payload: `{"ts", "kind": "compile", "codes": {code: n}, "files": [scrubbed]}`.
pub fn compile_entry(codes: &Value, files: &Value, ts: f64) -> Value {
    let codes: Map<String, Value> = codes
        .as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), json!(v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0)))).collect())
        .unwrap_or_default();
    let files: Vec<Value> = files
        .as_array()
        .map(|l| l.iter().take(MAX_FILES).map(|f| json!(crate::api::privacy::scrub(&crate::store::pyjson::pystr(f)))).collect())
        .unwrap_or_default();
    json!({"ts": ts, "kind": "compile", "codes": codes, "files": files})
}

/// `record_compile(codes, files)`: never breaks the build that calls it.
pub async fn record_compile(codes: &Value, files: &Value) {
    let Ok(store) = crate::tools::core::REPOS.store().await else { return };
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
    let entry = compile_entry(codes, files, ts);
    let _ = crate::store::events::insert(store, "verse_stat".into(), ts, "compile".into(), String::new(), entry).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_has_pythons_shape() {
        let files: Vec<String> = (0..60).map(|i| format!("Content/Verse/{i}.verse")).collect();
        let entry = compile_entry(&json!({"3512": 2, "3100": 1.0}), &json!(files), 5.0);
        assert_eq!(entry["kind"], "compile");
        assert_eq!(entry["codes"], json!({"3512": 2, "3100": 1}));
        assert_eq!(entry["files"].as_array().unwrap().len(), MAX_FILES);
        assert_eq!(compile_entry(&Value::Null, &Value::Null, 1.0), json!({"ts": 1.0, "kind": "compile", "codes": {}, "files": []}));
    }
}
