//! What the model reads of a tool result (`backend/agent/serialization.py` and the
//! compaction half of `backend/agent/tools.py`): the envelope, shrunk to the tool's budget,
//! in TOON or compact JSON.

use std::io;

use serde_json::ser::{Formatter, Serializer};
use serde_json::{json, Map, Value};

use super::toon;
use crate::store::pyjson::{self, float_repr, truthy};

/// `tool_result_compact.API_TOOL_RESULT_MAX`.
pub const API_TOOL_RESULT_MAX: usize = 16_000;

/// `tools.TRUNC_MARK`: it must never tell the model to retry.
pub const TRUNC_MARK: &str = "…[omitted: result too large for context. Do NOT repeat this call with the same \
arguments — it returns the same thing. Narrow the query, request specific \
fields/paths, or continue with what you already have.]";

const MARKDOWN_TOOLS: &[&str] = &["uefn_skill"];
const BLOB_KEYS: &[&str] = &["base64", "data_base64", "image_base64", "png_base64", "audio_base64"];

/// The two formats a chat can pick (`RunConfig.tool_result_format`); anything else is TOON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fmt {
    Toon,
    Json,
}

impl Fmt {
    pub fn parse(text: &str) -> Fmt {
        if text.trim().eq_ignore_ascii_case("json") { Fmt::Json } else { Fmt::Toon }
    }
}

/// `tool_result_max(tool_name)`.
pub fn tool_result_max(tool: &str) -> usize {
    match tool {
        "web_search" | "web_fetch" | "web_video" | "web_github" => 80_000,
        "sandbox_run" | "sandbox_mcp" | "sandbox_stack_logs" | "sandbox_k8s" => 60_000,
        "sandbox_look" | "ducky_health" | "sandbox_inventory" | "sandbox_inspect_service" | "sandbox_events"
        | "sandbox_stats" => 40_000,
        _ => API_TOOL_RESULT_MAX,
    }
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`.
pub fn compact(value: &Value) -> String {
    struct Py;
    impl Formatter for Py {
        fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
            w.write_all(float_repr(value).as_bytes())
        }
    }
    let mut out = Vec::new();
    let _ = serde::Serialize::serialize(value, &mut Serializer::with_formatter(&mut out, Py));
    String::from_utf8(out).unwrap_or_default()
}

/// Python's `len()`: characters, not bytes.
pub fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `text[:n]` by characters.
pub fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn capped(text: &str) -> String {
    head(text, API_TOOL_RESULT_MAX)
}

fn strip_blobs(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(strip_blobs).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| match item {
                    Value::String(text) if BLOB_KEYS.contains(&key.to_lowercase().as_str()) && chars(text) > 200 => {
                        (key.clone(), Value::String(format!("[omitted {} chars — use path/media_url]", chars(text))))
                    }
                    _ => (key.clone(), strip_blobs(item)),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn get(map: &Map<String, Value>, key: &str) -> Value {
    map.get(key).cloned().unwrap_or(Value::Null)
}

/// `tools.compact_json_value`: the per-tool slimming of a big payload.
pub fn compact_json_value(tool: &str, value: &Value) -> Value {
    if !value.is_object() {
        return value.clone();
    }
    let value = strip_blobs(value);
    let map = value.as_object().cloned().unwrap_or_default();
    let list_len = |key: &str| map.get(key).and_then(Value::as_array).map(Vec::len);
    match tool {
        "ping" => {
            if list_len("commands").is_some_and(|n| n > 12) {
                let mut slim: Map<String, Value> =
                    ["status", "version", "port", "listener_capabilities"].iter().filter_map(|key| map.get(*key).map(|v| (key.to_string(), v.clone()))).collect();
                slim.insert("commands_count".into(), json!(list_len("commands")));
                return Value::Object(slim);
            }
            value
        }
        "inspect_creative_device" => {
            if map.get("keys_filtered").is_some_and(truthy) {
                return value;
            }
            match map.get("settings").and_then(Value::as_object) {
                Some(settings) if settings.len() > 8 => json!({
                    "actor_path": get(&map, "actor_path"), "label": get(&map, "label"), "class": get(&map, "class"),
                    "kind": get(&map, "kind"), "description": get(&map, "description"), "settings_count": settings.len(),
                    "settings_note": "Full settings omitted — re-call with keys=[\"MaxPlayers\", \"Matchmaking_MaxPlayersPerSession\", …] (or other ToyOptions keys).",
                }),
                _ => value,
            }
        }
        "list_verse_reference_types" => match map.get("reference_types").and_then(Value::as_array) {
            Some(refs) if refs.len() > 4 => json!({
                "reference_types": refs[..4].to_vec(), "reference_types_truncated": refs.len() - 4,
                "patterns": get(&map, "patterns"), "verify": get(&map, "verify"),
            }),
            _ => value,
        },
        "get_all_actors" | "find_devices" => {
            let (key, keep) = if tool == "get_all_actors" { ("actors", 12) } else { ("devices", 8) };
            match map.get(key).and_then(Value::as_array) {
                Some(items) if items.len() > keep => {
                    let mut out = Map::new();
                    out.insert(key.into(), Value::Array(items[..keep].to_vec()));
                    out.insert(format!("{key}_truncated"), json!(items.len() - keep));
                    out.insert("count".into(), map.get("count").cloned().unwrap_or(json!(items.len())));
                    Value::Object(out)
                }
                _ => value,
            }
        }
        "workspace_list_verse_errors" => match map.get("files").and_then(Value::as_array) {
            Some(files) => verse_errors(&map, files),
            None => value,
        },
        _ => value,
    }
}

fn verse_errors(map: &Map<String, Value>, files: &[Value]) -> Value {
    let field = |file: &Value, key: &str| file.get(key).map_or(0, pyjson::int);
    let errors: i64 = files.iter().filter(|f| f.is_object()).map(|f| field(f, "errors")).sum();
    let warnings: i64 = files.iter().filter(|f| f.is_object()).map(|f| field(f, "warnings")).sum();
    if errors == 0 && warnings == 0 {
        return json!({
            "files_scanned": files.len(), "errors": 0, "warnings": 0,
            "stale_count": map.get("stale_count").cloned().unwrap_or(json!(0)), "from_cache": get(map, "from_cache"),
        });
    }
    let or_str = |value: Option<&Value>, default: &str| value.filter(|v| truthy(v)).map_or(default.to_string(), pyjson::pystr);
    let mut rows: Vec<Value> = Vec::new();
    for file in files.iter().filter_map(Value::as_object) {
        let path = or_str(file.get("path"), "");
        let items = file.get("items").filter(|v| truthy(v)).and_then(Value::as_array).cloned().unwrap_or_default();
        for item in items.iter().filter_map(Value::as_object) {
            let message = or_str(item.get("message"), "");
            let message = if chars(&message) <= 160 { message } else { format!("{}…", head(&message, 160)) };
            rows.push(json!({
                "file": path, "line": item.get("line").map_or(0, pyjson::int),
                "severity": or_str(item.get("severity"), "error"), "message": message,
            }));
        }
    }
    rows.sort_by_key(|row| row["severity"] != "error");
    let with_problems = files.iter().filter_map(Value::as_object).filter(|f| f.get("errors").is_some_and(truthy) || f.get("warnings").is_some_and(truthy)).count();
    let mut out = json!({"errors": errors, "warnings": warnings, "files_with_problems": with_problems, "problems": rows.iter().take(40).cloned().collect::<Vec<_>>()});
    if rows.len() > 40 {
        out["problems_truncated"] = json!(rows.len() - 40);
        out["hint"] = json!("Fix the listed problems first, then re-run to see the rest.");
    }
    out
}

/// `tools.shrink_str_field`.
pub fn shrink_str_field(obj: &mut Map<String, Value>, key: &str, overflow: usize) -> bool {
    let Some(Value::String(text)) = obj.get(key) else { return false };
    let (len, mark) = (chars(text), chars(TRUNC_MARK));
    if len <= overflow + mark {
        return false;
    }
    let cut = format!("{}{TRUNC_MARK}", head(text, len - overflow - mark));
    obj.insert(key.into(), Value::String(cut));
    true
}

/// `tools.shrink_structured_value(value, keep=6)`.
pub fn shrink_structured_value(value: &Value, depth: usize) -> Value {
    const KEEP: usize = 6;
    if depth > 4 {
        return value.clone();
    }
    match value {
        Value::Array(items) => {
            let mut head: Vec<Value> = items.iter().take(KEEP).map(|v| shrink_structured_value(v, depth + 1)).collect();
            if items.len() > KEEP {
                head.push(Value::String(format!("__+{} more (truncated)__", items.len() - KEEP)));
            }
            Value::Array(head)
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                match item {
                    Value::Array(items) if items.len() > KEEP => {
                        out.insert(key.clone(), Value::Array(items[..KEEP].iter().map(|v| shrink_structured_value(v, depth + 1)).collect()));
                        out.insert(format!("{key}_truncated"), json!(items.len() - KEEP));
                    }
                    Value::Array(_) | Value::Object(_) => {
                        out.insert(key.clone(), shrink_structured_value(item, depth + 1));
                    }
                    Value::String(text) if chars(text) > 800 => {
                        out.insert(key.clone(), Value::String(format!("{}{TRUNC_MARK}", head(text, 800))));
                    }
                    _ => {
                        out.insert(key.clone(), item.clone());
                    }
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// `prepare_tool_result_envelope`: the parsed, slimmed envelope, or the raw text (capped)
/// when it is no JSON object.
pub fn prepare(tool: &str, payload: &str) -> Result<Map<String, Value>, String> {
    let raw = payload.trim();
    if raw.is_empty() {
        return Err(String::new());
    }
    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(raw) else { return Err(capped(raw)) };
    match obj.get("data").cloned() {
        Some(Value::String(text)) if !text.trim().is_empty() => {
            if let Ok(inner) = serde_json::from_str::<Value>(&text) {
                obj.insert("data".into(), compact_json_value(tool, &inner));
            }
        }
        Some(data @ (Value::Object(_) | Value::Array(_))) => {
            obj.insert("data".into(), compact_json_value(tool, &data));
        }
        _ => {}
    }
    Ok(obj)
}

fn stub(tool: &str, obj: &Map<String, Value>) -> Value {
    let name = obj.get("tool").cloned().unwrap_or_else(|| json!(tool));
    if obj.get("ok").is_some_and(truthy) {
        json!({"ok": true, "tool": name, "data": TRUNC_MARK})
    } else {
        json!({"ok": get(obj, "ok"), "tool": name, "error": "result too large"})
    }
}

/// `tools.compact_tool_result_for_api`: the JSON format.
fn json_result(tool: &str, payload: &str) -> String {
    let mut obj = match prepare(tool, payload) {
        Ok(obj) => obj,
        Err(raw) => return raw,
    };
    if let Some(data @ (Value::Object(_) | Value::Array(_))) = obj.get("data").cloned() {
        obj.insert("data".into(), Value::String(compact(&data)));
    }
    let limit = tool_result_max(tool);
    let mut out = compact(&Value::Object(obj.clone()));
    for key in ["data", "error"] {
        if chars(&out) <= limit {
            return out;
        }
        let over = chars(&out) - limit;
        if shrink_str_field(&mut obj, key, over) {
            out = compact(&Value::Object(obj.clone()));
        }
    }
    if chars(&out) <= limit {
        return out;
    }
    compact(&stub(tool, &obj))
}

/// `serialization._cap_envelope(..., fmt="toon")`.
fn toon_result(tool: &str, mut working: Map<String, Value>) -> String {
    let limit = tool_result_max(tool);
    let mut out = toon::encode(&working);
    for key in ["data", "error"] {
        if chars(&out) <= limit {
            return out;
        }
        let over = chars(&out) - limit;
        if shrink_str_field(&mut working, key, over) {
            out = toon::encode(&working);
        }
    }
    if chars(&out) <= limit {
        return out;
    }
    if let Some(data @ (Value::Object(_) | Value::Array(_))) = working.get("data").cloned() {
        working.insert("data".into(), shrink_structured_value(&data, 0));
        out = toon::encode(&working);
        if chars(&out) <= limit {
            return out;
        }
    }
    match stub(tool, &working) {
        Value::Object(stub) => toon::encode(&stub),
        _ => String::new(),
    }
}

/// `format_tool_result_for_llm(tool_name, payload_json, fmt=fmt)`.
pub fn tool_result(tool: &str, payload: &str, fmt: Fmt) -> String {
    if MARKDOWN_TOOLS.contains(&tool) {
        if let Ok(prepared) = prepare(tool, payload) {
            if let Some(data) = prepared.get("data").filter(|data| !data.is_null()) {
                return capped(&pyjson::pystr(data));
            }
        }
        return capped(payload.trim());
    }
    match fmt {
        Fmt::Json => json_result(tool, payload),
        Fmt::Toon => match prepare(tool, payload) {
            Ok(obj) => toon_result(tool, obj),
            Err(raw) => raw,
        },
    }
}

/// `format_tool_block_for_llm`: the stored text of a saved tool block, or the envelope
/// rebuilt from its result.
pub fn tool_block(block: &Value, fmt: Fmt) -> String {
    if let Some(stored) = block.get("llm_content").and_then(Value::as_str).filter(|text| !text.trim().is_empty()) {
        return stored.to_string();
    }
    let ok = block.get("status").filter(|v| truthy(v)).map(pyjson::pystr).as_deref() == Some("success");
    let name = block.get("name").cloned().unwrap_or(json!(""));
    let mut payload = Map::new();
    payload.insert("ok".into(), json!(ok));
    payload.insert("tool".into(), name);
    match block.get("result") {
        Some(Value::Object(result)) => {
            if ok {
                payload.insert("data".into(), result.get("data").cloned().unwrap_or_else(|| Value::Object(result.clone())));
            } else {
                let err = result.get("data").filter(|v| truthy(v)).or_else(|| result.get("error")).filter(|v| !v.is_null());
                payload.insert("error".into(), err.cloned().unwrap_or_else(|| json!(pyjson::repr(&Value::Object(result.clone())))));
            }
            if let Some(hint) = result.get("hint").filter(|v| truthy(v)) {
                payload.insert("hint".into(), hint.clone());
            }
        }
        Some(Value::Null) | None => {}
        Some(other) => {
            payload.insert(if ok { "data" } else { "error" }.into(), other.clone());
        }
    }
    let name = block.get("name").filter(|v| truthy(v)).map(pyjson::pystr).unwrap_or_default();
    tool_result(&name, &pyjson::dumps(&Value::Object(payload)), fmt)
}

/// `format_rejected_tool_result()`: what the model reads for a call the person said no to.
pub fn rejected(fmt: Fmt) -> String {
    let payload = json!({"ok": false, "error": "User rejected destructive action"});
    match (fmt, payload) {
        (Fmt::Json, payload) => compact(&payload),
        (Fmt::Toon, Value::Object(map)) => toon::encode(&map),
        _ => String::new(),
    }
}

/// `serialization._count_tokens`'s fallback, `max(1, int(len(text) / 3.2))`: the count a
/// chat shows until the context meter's tokenizer is in (`context::count_tokens`).
pub fn rough_tokens(text: &str) -> i64 {
    if text.is_empty() { 0 } else { ((chars(text) as f64 / 3.2) as i64).max(1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_results_are_compact_and_capped() {
        assert_eq!(tool_result("x", r#"{"ok": true, "tool": "x", "data": "{\"a\": 1.5e-7}"}"#, Fmt::Json), r#"{"ok":true,"tool":"x","data":"{\"a\":1.5e-07}"}"#);
        assert_eq!(tool_result("x", "  not json ", Fmt::Json), "not json");
        let big = json!({"ok": true, "tool": "x", "data": "y".repeat(20_000)}).to_string();
        let out = tool_result("x", &big, Fmt::Json);
        assert_eq!(chars(&out), API_TOOL_RESULT_MAX);
        assert!(out.ends_with("what you already have.]\"}"));
        assert_eq!(rejected(Fmt::Json), r#"{"ok":false,"error":"User rejected destructive action"}"#);
    }

    #[test]
    fn a_saved_block_keeps_its_text_or_is_rebuilt() {
        assert_eq!(tool_block(&json!({"llm_content": "kept"}), Fmt::Json), "kept");
        let block = json!({"name": "t", "status": "error", "result": {"ok": false, "data": "", "error": "boom", "hint": "h"}});
        assert_eq!(tool_block(&block, Fmt::Json), r#"{"ok":false,"tool":"t","error":"boom","hint":"h"}"#);
        let block = json!({"name": "t", "status": "success", "result": {"ok": true, "data": {"n": 1}}});
        assert_eq!(tool_block(&block, Fmt::Json), r#"{"ok":true,"tool":"t","data":"{\"n\":1}"}"#);
    }

    #[test]
    fn verse_errors_flatten_to_rows() {
        let value = json!({"files": [{"path": "a.verse", "errors": 1, "items": [{"line": 3, "severity": "warning", "message": "w"}, {"line": 4, "message": "e"}]}]});
        let out = compact_json_value("workspace_list_verse_errors", &value);
        assert_eq!(out["problems"][0]["message"], "e");
        assert_eq!(out["files_with_problems"], 1);
        let clean = compact_json_value("workspace_list_verse_errors", &json!({"files": [{}, {}]}));
        assert_eq!(clean, json!({"files_scanned": 2, "errors": 0, "warnings": 0, "stale_count": 0, "from_cache": null}));
    }
}
