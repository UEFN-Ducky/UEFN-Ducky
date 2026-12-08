//! The checks that passed in a turn (`verify_evidence.py`): what lets a reply say
//! "verified", and a Verify step be ticked.
//!
//! A run's checks are kept here and in a small receipt file
//! (`<app data>/verify-evidence/<sha256(conv \0 run)>.json`, the file Python writes), so a
//! check that ran in another process (an MCP bridge) counts for the same run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::guard::effective_name;
use crate::store::pyjson::{dumps, truthy};

pub const CHECK_TOOLS: [&str; 19] = [
    "workspace_compile_verse",
    "get_verse_editables",
    "inspect_verse_device",
    "device_graph_audit",
    "ListClassicDeviceOptions",
    "take_high_res_screenshot",
    "verse_test_run",
    "verse_test_results",
    "tester_get_results",
    "validate_uefn_asset",
    "changeset_list",
    "get_material_info",
    "get_static_mesh_info",
    "get_asset_info",
    "get_niagara_system_info",
    "get_skeletal_mesh_info",
    "get_widget_blueprint_info",
    "get_data_table_info",
    "code_list_errors",
];
/// Checks that count only when their result says ok.
pub const RESULT_CHECKS: [&str; 5] = ["run_workflow", "ducky_terminal_run", "ducky_plugin_validate", "ducky_plugin_test", "workspace_list_verse_errors"];
/// A full offline Verse scan: proof only while the compile itself can't run (UEFN closed).
pub const OFFLINE_VERSE_CHECK: &str = "workspace_list_verse_errors";
pub const RECEIPT_MAX_AGE_DAYS: u64 = 7;

/// A turn's identity: its chat and run.
pub type Scope = (String, String);

static EVIDENCE: LazyLock<Mutex<HashMap<Scope, Vec<String>>>> = LazyLock::new(Mutex::default);

fn evidence() -> std::sync::MutexGuard<'static, HashMap<Scope, Vec<String>>> {
    EVIDENCE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn receipt_dir(app_data: &Path) -> PathBuf {
    app_data.join("verify-evidence")
}

pub fn receipt_path(app_data: &Path, scope: &Scope) -> PathBuf {
    let key = Sha256::digest(format!("{}\0{}", scope.0, scope.1).as_bytes());
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    receipt_dir(app_data).join(hex + ".json")
}

fn complete(scope: &Scope) -> bool {
    !scope.0.is_empty() && !scope.1.is_empty()
}

/// `is_check_tool`.
pub fn is_check_tool(name: &str, arguments: &Value) -> bool {
    let n = effective_name(name, arguments);
    if CHECK_TOOLS.contains(&n.as_str()) {
        return true;
    }
    if n == "unreal__call_tool" || name.trim() == "unreal__call_tool" {
        let inner = arguments.get("tool_name").and_then(Value::as_str).unwrap_or_default().trim();
        let leaf = inner.rsplit('.').next().unwrap_or_default();
        if CHECK_TOOLS.contains(&inner) || CHECK_TOOLS.contains(&leaf) {
            return true;
        }
    }
    CHECK_TOOLS.contains(&n.rsplit("__").next().unwrap_or_default())
}

/// Run a file call off the async workers.
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

#[allow(clippy::disallowed_methods)]
fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Write `text` to `path` through a temp file and an atomic rename.
#[allow(clippy::disallowed_methods)]
fn replace(path: &Path, text: &str) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!("{name}.{}.tmp", crate::api::uuid4().replace('-', "")));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&temporary, text).is_err() || std::fs::rename(&temporary, path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

#[allow(clippy::disallowed_methods)]
fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// `bind_conversation`: an embedded turn starts with no checks.
pub async fn bind(app_data: &Path, scope: &Scope) {
    evidence().insert(scope.clone(), Vec::new());
    if complete(scope) {
        let path = receipt_path(app_data, scope);
        off_thread(move || remove(&path)).await;
    }
}

/// `reset_conversation`: the turn ended.
pub fn reset(scope: &Scope) {
    evidence().remove(scope);
}

/// `_record_key`: keep the check, and write the run's receipt (atomic replace).
pub async fn record_key(app_data: &Path, scope: &Scope, key: &str) {
    if scope.0.is_empty() {
        return;
    }
    if let Some(bucket) = evidence().get_mut(scope) {
        if !bucket.iter().any(|k| k == key) {
            bucket.push(key.to_string());
        }
    }
    if !complete(scope) {
        return;
    }
    let path = receipt_path(app_data, scope);
    let text = dumps(&json!({"conv_id": scope.0, "run_id": scope.1, "tool": key}));
    off_thread(move || replace(&path, &text)).await;
}

/// `evidence_names`: this run's checks, and the one its receipt names.
pub async fn names(app_data: &Path, scope: &Scope) -> Vec<String> {
    if scope.0.is_empty() {
        return Vec::new();
    }
    let mut names = evidence().get(scope).cloned().unwrap_or_default();
    if complete(scope) {
        let path = receipt_path(app_data, scope);
        let receipt = off_thread(move || read(&path)).await.flatten().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
        if receipt["conv_id"] == json!(scope.0) && receipt["run_id"] == json!(scope.1) {
            if let Some(tool) = receipt["tool"].as_str() {
                if !names.iter().any(|n| n == tool) && (is_check_tool(tool, &Value::Null) || RESULT_CHECKS.contains(&tool)) {
                    names.push(tool.to_string());
                }
            }
        }
    }
    names
}

/// `has_evidence`. `verse_build_available`: the compile could run now (UEFN answers).
/// The probe is only awaited when the offline scan is the run's one check.
pub async fn has_evidence(app_data: &Path, scope: &Scope, verse_build_available: impl std::future::Future<Output = bool>) -> bool {
    let names = names(app_data, scope).await;
    if names.iter().any(|n| n != OFFLINE_VERSE_CHECK) {
        return true;
    }
    names.iter().any(|n| n == OFFLINE_VERSE_CHECK) && !verse_build_available.await
}

/// `verse_build_available`: UEFN's Verse workflow server is connected, or connects within 1 s.
pub async fn verse_build_available() -> bool {
    use crate::verse_editor::workflow;
    if workflow::connected() {
        return true;
    }
    let Some(api) = crate::bridge::island_host::app() else { return false };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), workflow::connect(api)).await;
    workflow::connected()
}

/// `parse_tool_result_envelope`: a tool's text as its JSON or TOON object.
///
/// ponytail: TOON is read for its top-level `key: value` lines only (ok, error, exit_code,
/// complete...: what the checks read); nested blocks and tables are skipped.
pub fn parse_envelope(text: &str) -> Option<Map<String, Value>> {
    let stripped = text.trim();
    if stripped.is_empty() {
        return None;
    }
    if stripped.starts_with('{') {
        return serde_json::from_str::<Value>(stripped).ok()?.as_object().cloned();
    }
    if !stripped.contains(':') || stripped.starts_with("ERROR:") {
        return None;
    }
    let mut out = Map::new();
    for line in stripped.lines().filter(|l| !l.starts_with(' ') && !l.trim().is_empty()) {
        if let Some((key, value)) = line.split_once(": ") {
            if !key.contains('[') {
                out.insert(key.to_string(), toon_scalar(value));
            }
        }
    }
    Some(out)
}

fn toon_scalar(raw: &str) -> Value {
    let raw = raw.trim();
    match raw {
        "true" => json!(true),
        "false" => json!(false),
        "null" => Value::Null,
        _ if raw.starts_with('"') => serde_json::from_str(raw).unwrap_or_else(|_| json!(raw)),
        _ => serde_json::from_str::<serde_json::Number>(raw).map(Value::Number).unwrap_or_else(|_| json!(raw)),
    }
}

/// `_result_payloads`: whether the result says it failed, and the objects it holds.
pub fn result_payloads(raw: &Value) -> (bool, Vec<Map<String, Value>>) {
    fn visit(value: &Value, failed: &mut bool, out: &mut Vec<Map<String, Value>>) {
        match value {
            Value::Array(items) => items.iter().for_each(|i| visit(i, failed, out)),
            Value::Object(map) => {
                if map.get("isError").is_some_and(truthy) {
                    *failed = true;
                }
                if map.contains_key("content") {
                    visit(&map["content"], failed, out);
                    visit(map.get("structuredContent").unwrap_or(&Value::Null), failed, out);
                } else if map.get("type") == Some(&json!("text")) {
                    let text = map.get("text").filter(|t| truthy(t)).map(crate::store::pyjson::pystr).unwrap_or_default();
                    visit(&Value::String(text), failed, out);
                } else if map.len() == 1 && map.contains_key("result") {
                    visit(&map["result"], failed, out);
                } else {
                    out.push(map.clone());
                }
            }
            Value::String(text) => {
                let head = text.trim_start().to_lowercase();
                if ["error", "interrupted", "cancelled"].iter().any(|p| head.starts_with(p)) {
                    *failed = true;
                }
                out.extend(parse_envelope(text));
            }
            _ => {}
        }
    }
    let (mut failed, mut out) = (false, Vec::new());
    visit(raw, &mut failed, &mut out);
    (failed, out)
}

fn failed_payload(p: &Map<String, Value>) -> bool {
    let flag = |k: &str| p.get(k).is_some_and(truthy);
    p.get("ok") == Some(&json!(false))
        || p.get("success") == Some(&json!(false))
        || flag("error")
        || flag("stopped")
        || flag("cancelled")
        || match p.get("exit_code") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(code) => code.as_f64() != Some(0.0),
        }
}

/// `record_result`: keep a check whose result really passed. Returns the key it kept.
pub async fn record_result(app_data: &Path, scope: &Scope, name: &str, arguments: &Value, raw: &Value) -> Option<String> {
    prune_once(app_data);
    let mut key = effective_name(name, arguments);
    let result_check = RESULT_CHECKS.contains(&key.as_str());
    if !is_check_tool(name, arguments) && !result_check {
        return None;
    }
    let (failed, payloads) = result_payloads(raw);
    if failed || payloads.iter().any(failed_payload) {
        return None;
    }
    if key == OFFLINE_VERSE_CHECK {
        let errors = |p: &Map<String, Value>| {
            p.get("files").and_then(Value::as_array).into_iter().flatten().filter(|f| f.is_object()).any(|f| crate::store::pyjson::int(&f["errors"]) > 0)
        };
        let proof = !payloads.is_empty() && !payloads.iter().any(|p| p.get("complete") == Some(&json!(false)) || p.get("folder_project").is_some_and(truthy) || errors(p));
        if !proof {
            return None;
        }
    } else if result_check {
        if payloads.is_empty() || !payloads.iter().all(|p| p.get("ok") == Some(&json!(true))) {
            return None;
        }
        if key == "ducky_terminal_run" {
            if arguments.get("wait") == Some(&json!(false)) || arguments.get("background").is_some_and(truthy) {
                return None;
            }
            if !payloads.iter().all(|p| p.get("exit_code").and_then(Value::as_f64) == Some(0.0)) {
                return None;
            }
        } else if key == "run_workflow" {
            let steps_ok = |p: &Map<String, Value>| {
                p.get("steps").and_then(Value::as_array).is_some_and(|steps| {
                    !steps.is_empty() && steps.iter().all(|s| s.as_object().is_some_and(|s| s.get("ok") == Some(&json!(true)) && !failed_payload(s)))
                })
            };
            if !payloads.iter().all(steps_ok) {
                return None;
            }
        }
    } else if key == "unreal__call_tool" {
        let inner = arguments.get("tool_name").and_then(Value::as_str).unwrap_or_default().trim();
        if !inner.is_empty() {
            key = inner.rsplit('.').next().unwrap_or(inner).to_string();
        }
    }
    record_key(app_data, scope, &key).await;
    Some(key)
}

static PRUNED: std::sync::Once = std::sync::Once::new();

/// The first check of this process sweeps receipts older than a week, off the async workers.
fn prune_once(app_data: &Path) {
    let dir = receipt_dir(app_data);
    PRUNED.call_once(|| {
        tokio::task::spawn_blocking(move || prune(&dir, Duration::from_secs(RECEIPT_MAX_AGE_DAYS * 86_400)));
    });
}

/// `prune_receipts`: how many old receipts (and stray temp files) went. Never fails.
#[allow(clippy::disallowed_methods)]
pub fn prune(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let cutoff = SystemTime::now().checked_sub(max_age).unwrap_or(SystemTime::UNIX_EPOCH);
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff);
            (name.ends_with(".json") || name.ends_with(".tmp")) && old && std::fs::remove_file(e.path()).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_that_count() {
        assert_eq!(result_payloads(&json!({"content": [{"type": "text", "text": "{\"ok\": true}"}]})).1.len(), 1);
        assert!(result_payloads(&json!("Error: no")).0);
        let toon = parse_envelope("ok: false\nerror: \"bad\"\ndata:\n  x: 1").unwrap();
        assert_eq!(Value::Object(toon), json!({"ok": false, "error": "bad"}));
        assert!(is_check_tool("unreal__call_tool", &json!({"tool_name": "X.ListClassicDeviceOptions"})));
        assert!(is_check_tool("mcp__uefn__workspace_compile_verse", &json!({})));
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn a_check_is_kept_for_its_run() {
        let dir = std::env::temp_dir().join(format!("ducky-evidence-{}", crate::api::uuid4()));
        let scope: Scope = ("c".into(), "r".into());
        bind(&dir, &scope).await;
        let failed = json!({"ok": true, "exit_code": 1});
        assert!(record_result(&dir, &scope, "ducky_terminal_run", &json!({}), &failed).await.is_none());
        assert!(record_result(&dir, &scope, "ducky_terminal_run", &json!({}), &json!({"ok": true, "exit_code": 0})).await.is_some());
        reset(&scope);
        assert_eq!(names(&dir, &scope).await, ["ducky_terminal_run"]);
        let other: Scope = ("c".into(), "r2".into());
        assert!(!has_evidence(&dir, &other, async { false }).await);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
