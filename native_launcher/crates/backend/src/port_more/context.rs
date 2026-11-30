//! A chat's context meter and segments (`panel_chats/messages.py`): `get_context_usage`,
//! `reset_context`, `restore_context` and `get_session_files`.
//!
//! ponytail: the meter, reset and restore are the chat's own Rust tools
//! (`agent::turn::chat_tools`), called by name and read back from their text answer; the
//! composer draft is not counted yet (Python adds its tokens as a `draft` row).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{Fields, Out};
use crate::agent::turn::chat_tools;
use crate::api::Api;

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

pub(super) async fn get_context_usage(api: Arc<Api>, args: Fields) -> Out {
    let ask = json!({"conv_id": arg(&args, "conv_id", ""), "model": arg(&args, "model", ""), "mode": arg(&args, "mode", "agent")});
    match tool(api, "ducky_get_chat_context", ask).await {
        Ok(report) => {
            let out: Map<String, Value> = USAGE_KEYS
                .iter()
                .filter_map(|key| report.get(*key).map(|v| (key.to_string(), v.clone())))
                .collect();
            Ok(Value::Object(out))
        }
        // ponytail: the window of a missing chat's model is 0 here (Python looks it up).
        Err(e) if e.starts_with("Conversation not found") => Ok(empty(None)),
        Err(e) => Ok(empty(Some(e))),
    }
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
    let doc = chats.conv_get(who, conv_id, None, true).await.map_err(|e| e.to_string())?;
    let messages = doc.as_ref().and_then(|d| d["messages"].as_array()).cloned().unwrap_or_default();
    Ok(json!(crate::files::session_files::session_files(&messages)))
}
