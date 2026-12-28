//! A chat's context meter and segments (`panel_chats/messages.py`): `get_context_usage`,
//! `reset_context`, `restore_context` and `get_session_files`.
//!
//! ponytail: the meter, reset and restore are the chat's own Rust tools
//! (`agent::turn::chat_tools`), called by name and read back from their text answer; the
//! composer draft is not counted yet (Python adds its tokens as a `draft` row).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::{Fields, Out};
use crate::agent::turn::chat_tools;
use crate::agent::turn::pricing::{Gateways, Models};
use crate::api::Api;
use crate::store::pyjson::{int, pystr, truthy};

#[cfg(test)]
thread_local! {
    /// Whole-chat loads this thread asked for: a test counts them.
    static LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every whole-chat load made from here goes through this (a long chat is megabytes).
fn whole_chat_load() {
    #[cfg(test)]
    LOADS.with(|loads| loads.set(loads.get() + 1));
}

/// Kept per chat: its last full meter's breakdown rows (no segment text), which the lean
/// meter shows, and its changed files at a message revision.
// ponytail: cleared whole past KEPT_CHATS; per-chat eviction if a PC keeps more chats open.
static ROWS: LazyLock<Mutex<HashMap<String, Value>>> = LazyLock::new(Mutex::default);
static FILES: LazyLock<Mutex<HashMap<String, (i64, Value)>>> = LazyLock::new(Mutex::default);
const KEPT_CHATS: usize = 64;

/// What [`ROWS`] and [`FILES`] hold, for the memory report.
pub fn held() -> usize {
    use crate::api::reports::heap::held;
    let rows: usize = ROWS.lock().unwrap_or_else(|e| e.into_inner()).values().map(held).sum();
    rows + FILES.lock().unwrap_or_else(|e| e.into_inner()).values().map(|(_, files)| held(files)).sum::<usize>()
}

fn keep<T>(map: &Mutex<HashMap<String, T>>, conv_id: &str, value: T) {
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= KEPT_CHATS && !map.contains_key(conv_id) {
        map.clear();
    }
    map.insert(conv_id.to_string(), value);
}

/// One chat tool's JSON answer, or the error it raised.
async fn tool(api: Arc<Api>, name: &str, args: Value) -> Out {
    let body = chat_tools::call(api, name, &args, &json!({})).await;
    let text = body["content"][0]["text"].as_str().unwrap_or("").to_string();
    if body["isError"].as_bool().unwrap_or(false) {
        let prefix = format!("Error executing tool {name}: ");
        return Err(text.strip_prefix(&prefix).unwrap_or(&text).to_string());
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// `ducky_get_chat_context` for one chat, its own model and mode.
pub(super) async fn chat_context(api: Arc<Api>, conv_id: &str) -> Out {
    tool(api, "ducky_get_chat_context", json!({"conv_id": conv_id})).await
}

fn arg(args: &Fields, name: &str, default: &str) -> Value {
    json!(args.get(name).and_then(Value::as_str).unwrap_or(default))
}

/// `compute_context_usage`'s keys, from `ducky_get_chat_context`'s answer.
const USAGE_KEYS: [&str; 15] = [
    "used_tokens",
    "context_limit",
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "total_cache_read",
    "total_cache_write",
    "cache_hit_rate",
    "cache_hit_rate_cumulative",
    "call_count",
    "calls",
    "cost_usd",
    "breakdown",
    "omitted",
    "agent_info",
];

/// The meter of a chat that is not there (`compute_context_report` with no chat).
fn empty(error: Option<String>) -> Value {
    let mut out = json!({
        "used_tokens": 0, "context_limit": 0, "input_tokens": 0, "output_tokens": 0, "total_tokens": 0,
        "total_cache_read": 0, "total_cache_write": 0, "cache_hit_rate": 0.0, "cache_hit_rate_cumulative": 0.0,
        "call_count": 0, "calls": [], "cost_usd": null, "breakdown": [], "omitted": [],
    });
    if let Some(error) = error {
        // `get_context_usage`'s fallback when the meter raised.
        let row = out.as_object_mut().expect("object");
        for key in ["total_cache_read", "total_cache_write", "cache_hit_rate", "cache_hit_rate_cumulative", "call_count", "calls", "cost_usd"] {
            row.remove(key);
        }
        row.insert("error".into(), json!(error));
    }
    out
}

/// The meter. The window's periodic ask answers from the chat's stored usage numbers (no
/// message is read); the full report (every message counted) runs for the panel's
/// `include_content` ask and for a chat with no model call stored yet (a new, small one).
pub(super) async fn get_context_usage(api: Arc<Api>, args: Fields) -> Out {
    let conv_id = args.get("conv_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !args.get("include_content").is_some_and(truthy) {
        if let Some(out) = lean_usage(&api, &conv_id, args.get("model").and_then(Value::as_str).unwrap_or("")).await {
            return Ok(out);
        }
    }
    let ask = json!({"conv_id": arg(&args, "conv_id", ""), "model": arg(&args, "model", ""), "mode": arg(&args, "mode", "agent")});
    whole_chat_load();
    match tool(api, "ducky_get_chat_context", ask).await {
        Ok(report) => {
            let out: Map<String, Value> = USAGE_KEYS
                .iter()
                .filter_map(|key| report.get(*key).map(|v| (key.to_string(), v.clone())))
                .collect();
            let rows: Vec<Value> = out.get("breakdown").and_then(Value::as_array).into_iter().flatten().map(without_content).collect();
            keep(&ROWS, &conv_id, Value::Array(rows));
            Ok(Value::Object(out))
        }
        // ponytail: the window of a missing chat's model is 0 here (Python looks it up).
        Err(e) if e.starts_with("Conversation not found") => Ok(empty(None)),
        Err(e) => Ok(empty(Some(e))),
    }
}

fn without_content(row: &Value) -> Value {
    let mut row = row.clone();
    if let Some(map) = row.as_object_mut() {
        map.remove("content");
    }
    row
}

/// The meter from the chat's row alone: its stored `token_usage` (the provider's own numbers
/// for each call) and the breakdown rows of its last full meter. None: no call stored yet.
async fn lean_usage(api: &Api, conv_id: &str, asked_model: &str) -> Option<Value> {
    let chats = api.repos.chats().await.ok()?;
    let who = api.repos.who().await.ok()?;
    let doc = chats.conv_get(who, conv_id.to_string(), None, false).await.ok()??;
    let report = crate::agent::turn::usage::report(&doc["token_usage"], &[]);
    let calls = report["calls"].as_array().filter(|calls| !calls.is_empty())?;
    let last = calls.last()?;
    let settings = api.repos.settings().await.ok()?.load_fields().await.ok()?;
    let text = |value: &Value| if truthy(value) { pystr(value).trim().to_string() } else { String::new() };
    let agent_provider = text(settings.get("agent_provider").unwrap_or(&Value::Null)).to_lowercase();
    let models = Models::load(api).await;
    let gateways = Gateways::default();
    let model = [asked_model.trim().to_string(), text(&doc["model"]), text(settings.get("agent_model").unwrap_or(&Value::Null))].into_iter().find(|m| !m.is_empty()).unwrap_or_default();
    let mut provider = text(&doc["provider"]).to_lowercase();
    if provider.is_empty() && !model.is_empty() {
        provider = models.resolve_provider(&model, &agent_provider, &gateways);
    }
    if provider.is_empty() {
        provider = agent_provider.clone();
    }
    // ponytail: the last call's prompt and reply stand for what the next call sends; the full
    // report's estimate also counts the new message (the panel's ask gets that one).
    let used = int(&last["input_tokens"]) + int(&last["output_tokens"]);
    let priced: Vec<Value> = calls
        .iter()
        .map(|call| {
            let mut call = call.clone();
            let cost = models.call_cost(&call, &provider, &model, &gateways);
            if let Some(row) = call.as_object_mut() {
                row.insert("cost_usd".into(), json!(cost));
            }
            call
        })
        .collect();
    let omitted: Vec<String> = crate::agent::turn::context::context_omit_set(&doc["context_omit"]).into_iter().collect();
    let rows = ROWS.lock().unwrap_or_else(|e| e.into_inner()).get(conv_id).cloned().unwrap_or_else(|| json!([]));
    Some(json!({
        "used_tokens": used,
        "context_limit": models.context_limit(&model, &provider, &agent_provider).unwrap_or(0),
        "input_tokens": report["total_input"],
        "output_tokens": report["total_output"],
        "total_tokens": report["total_tokens"],
        "total_cache_read": report["total_cache_read"],
        "total_cache_write": report["total_cache_write"],
        "cache_hit_rate": report["cache_hit_rate"],
        "cache_hit_rate_cumulative": report["cache_hit_rate_cumulative"],
        "call_count": report["call_count"],
        "calls": priced,
        "cost_usd": models.usage_cost(&provider, &model, calls, &gateways),
        "breakdown": rows,
        "omitted": omitted,
    }))
}

fn segment_args(args: &Fields) -> Value {
    json!({
        "conv_id": arg(args, "conv_id", ""),
        "segments": args.get("segments").cloned().unwrap_or(Value::Null),
        "model": arg(args, "model", ""),
        "mode": arg(args, "mode", "agent"),
    })
}

pub(super) async fn reset_context(api: Arc<Api>, args: Fields) -> Out {
    tool(api, "ducky_reset_chat_context", segment_args(&args)).await
}

pub(super) async fn restore_context(api: Arc<Api>, args: Fields) -> Out {
    tool(api, "ducky_restore_chat_context", segment_args(&args)).await
}

/// A question card answered after its agent's turn ended: the answer is that chat's next
/// message, queued behind a turn still running.
/// ponytail: `run_id` is "" (the runner keeps its id to itself); nothing reads it.
pub(super) async fn answer_late_question(_api: Arc<Api>, args: Fields) -> Out {
    let text = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (cid, body) = (text("conv_id"), text("text"));
    if cid.is_empty() || body.is_empty() {
        return Ok(json!({"ok": false, "error": "conv_id and text required"}));
    }
    crate::agent::turn::agents::start_chat(&cid, &body, "");
    Ok(json!({"ok": true, "run_id": ""}))
}

/// `compute_session_files`: `[]` for a chat that is not there.
pub(super) async fn get_session_files(api: Arc<Api>, args: Fields) -> Out {
    let conv_id = args.get("conv_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if conv_id.is_empty() {
        return Ok(json!([]));
    }
    let chats = api.repos.chats().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let Some(rev) = chats.conv_msg_rev(who.id.clone(), conv_id.clone()).await.map_err(|e| e.to_string())? else { return Ok(json!([])) };
    if let Some((at, files)) = FILES.lock().unwrap_or_else(|e| e.into_inner()).get(&conv_id) {
        if *at == rev {
            return Ok(files.clone());
        }
    }
    // A page of messages at a time: only the paths and kinds of each page's writes are kept.
    let mut by_path: Vec<Value> = Vec::new();
    let mut start = 0;
    loop {
        let (rows, _) = chats.messages_range(who.clone(), conv_id.clone(), start, Some(start + FILES_PAGE)).await.map_err(|e| e.to_string())?;
        let Some(&(last, _)) = rows.last() else { break };
        let page: Vec<Value> = rows.into_iter().map(|(_, message)| message).collect();
        for entry in crate::files::session_files::session_files(&page) {
            match by_path.iter_mut().find(|have| have["path"] == entry["path"]) {
                Some(have) => *have = entry,
                None => by_path.push(entry),
            }
        }
        start = last + 1;
    }
    let files = Value::Array(by_path);
    keep(&FILES, &conv_id, (rev, files.clone()));
    Ok(files)
}

/// Messages read at once for the changed-files list.
const FILES_PAGE: i64 = 64;

#[cfg(test)]
mod tests {
    use super::*;

    fn loads() -> usize {
        LOADS.with(std::cell::Cell::get)
    }

    async fn api_with(doc: Value, messages: Vec<Value>) -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-context-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let chats = api.repos.chats().await.unwrap();
        let who = api.repos.who().await.unwrap();
        let doc = doc.as_object().cloned().unwrap();
        let save = crate::store::chat_messages::Save { project_id: "_no_project".into(), doc, messages: Some(messages), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who, save).await.unwrap();
        (api, dir)
    }

    fn write(path: &str, content: &str) -> Value {
        json!({"role": "assistant", "content": "", "blocks": [{"type": "tool_call", "status": "success", "name": "workspace_write_file", "arguments": {"path": path, "content": content}}]})
    }

    #[tokio::test]
    async fn the_meter_answers_from_the_stored_usage_numbers() {
        let usage = json!({"total_input": 1500, "total_output": 70, "total_cache_read": 0, "total_cache_write": 0, "calls": [
            {"ts": 1.0, "step": 0, "input_tokens": 500, "output_tokens": 20, "cache_read_tokens": 0, "cache_write_tokens": 0, "provider": "", "model": "", "cost_usd": null},
            {"ts": 2.0, "step": 1, "input_tokens": 1000, "output_tokens": 50, "cache_read_tokens": 0, "cache_write_tokens": 0, "provider": "", "model": "", "cost_usd": null}]});
        let big: Vec<Value> = (0..40).map(|n| json!({"role": "user", "content": format!("{n} {}", "x".repeat(4000))})).collect();
        let (api, dir) = api_with(json!({"id": "conv-meter", "title": "t", "updated": 1.0, "token_usage": usage}), big).await;
        let before = loads();
        let args = Fields::from_iter([("conv_id".into(), json!("conv-meter")), ("model".into(), json!("m"))]);
        let out = get_context_usage(Arc::clone(&api), args).await.unwrap();
        assert_eq!(loads(), before, "no whole-chat load");
        assert_eq!((out["used_tokens"].clone(), out["call_count"].clone(), out["total_tokens"].clone()), (json!(1050), json!(2), json!(1570)), "{out}");
        assert_eq!(out["breakdown"], json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_changed_files_come_from_pages_not_the_whole_chat() {
        let mut messages = vec![json!({"role": "user", "content": "go"})];
        for n in 0..150 {
            messages.push(match n {
                10 => write("a.py", "1\n2\n"),
                70 => write("b.py", "x"),
                140 => write("a.py", "1\n2\n3\n"),
                149 => write("c.py", ""),
                _ => json!({"role": "assistant", "content": format!("step {n}")}),
            });
        }
        let old = json!(crate::files::session_files::session_files(&messages));
        let (api, dir) = api_with(json!({"id": "conv-files", "title": "t", "updated": 1.0}), messages).await;
        let before = loads();
        let args = Fields::from_iter([("conv_id".into(), json!("conv-files"))]);
        let files = get_session_files(Arc::clone(&api), args.clone()).await.unwrap();
        assert_eq!(loads(), before, "no whole-chat load");
        assert_eq!(files, old, "the list the whole-chat read made");
        assert_eq!(files.as_array().unwrap().len(), 3);
        assert_eq!(files[0], json!({"path": "a.py", "kind": "write", "lines_added": 3}));
        // Asked again with no new message: the kept list.
        assert_eq!(get_session_files(Arc::clone(&api), args).await.unwrap(), old);
        assert_eq!(get_session_files(api, Fields::from_iter([("conv_id".into(), json!("gone"))])).await.unwrap(), json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }
}
