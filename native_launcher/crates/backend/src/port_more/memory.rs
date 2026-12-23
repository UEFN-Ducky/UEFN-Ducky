//! A chat's rolling summary (`context_memory.py`): `get_chat_context_memory`,
//! `clear_chat_context_summary`; and the Plan bar's keeper pill (`team_keeper_status`).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{Fields, Out};
use crate::agent::turn::context::keep_last_messages;
use crate::agent::turn::meter::compacted;
use crate::api::Api;
use crate::store::chat_messages::Save;
use crate::store::pyjson::{dumps, int, pystr, repr, truthy};

fn failed(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// `str(value or "")`.
fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// `set_memory_settings(patch)`: `save_agent_settings`'s clamps (its status ignored), then
/// `get_memory_settings`.
pub(super) async fn set_memory_settings(api: Arc<Api>, args: Fields) -> Out {
    let patch = match args.get("patch").unwrap_or(&Value::Null) {
        Value::Null => json!({}),
        Value::Object(fields) => Value::Object(fields.clone()),
        Value::String(text) if text.trim().is_empty() => json!({}),
        Value::String(text) => match serde_json::from_str::<Value>(text.trim()) {
            Ok(parsed @ Value::Object(_)) => parsed,
            Ok(_) => return Err("memory settings patch must be a JSON object".into()),
            Err(e) => return Err(e.to_string()),
        },
        _ => return Err("memory settings patch must be an object".into()),
    };
    let services = crate::workflows::services::method;
    services(&api, "save_agent_settings", json!({"patch": patch})).await?;
    services(&api, "get_memory_settings", json!({})).await
}

fn conv_id(args: &Fields) -> String {
    args.get("conv_id").map(s).unwrap_or_default().trim().to_string()
}

/// The chat with its messages, or `{"ok": false, "error": "Conversation not found: …"}`.
async fn load(api: &Api, id: &str) -> Result<Result<Map<String, Value>, Value>, String> {
    let chats = api.repos.chats().await.map_err(failed)?;
    let who = api.repos.who().await.map_err(failed)?;
    let doc = chats.conv_get(who, id.to_string(), None, true).await.map_err(failed)?;
    Ok(doc.and_then(|d| d.as_object().cloned()).ok_or_else(|| json!({"ok": false, "error": format!("Conversation not found: {}", repr(&json!(id)))})))
}

/// `estimate_tokens`: about four characters a token.
fn estimate(chars: usize) -> i64 {
    (chars as i64 + 3) / 4
}

/// `_json_tokens`: `json.dumps` escapes every non-ASCII character.
fn json_tokens(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::String(text) => estimate(text.chars().count()),
        _ => estimate(dumps(value).chars().map(|c| if c.is_ascii() { 1 } else if (c as u32) > 0xFFFF { 12 } else { 6 }).sum()),
    }
}

/// `estimate_messages_tokens`.
/// ponytail: a copy of `agent::turn::chat_tools::estimate_messages` (private there).
fn estimate_messages(messages: &[Value]) -> i64 {
    let mut total = 0;
    for message in messages {
        total += match &message["content"] {
            Value::String(text) => estimate(text.chars().count()),
            list @ Value::Array(_) => json_tokens(list),
            _ => 0,
        };
        for block in message["blocks"].as_array().into_iter().flatten().filter(|b| b.is_object()) {
            total += estimate(s(&block["name"]).chars().count()) + 8 + json_tokens(&block["arguments"]);
            if let Some(text) = block["text"].as_str() {
                total += estimate(text.chars().count());
            }
            total += match &block["result"] {
                Value::Object(result) => json_tokens(result.get("data").filter(|d| !d.is_null()).unwrap_or(&block["result"])),
                other => json_tokens(other),
            };
        }
    }
    total
}

/// `chat_context_memory_status`.
pub(super) async fn get_chat_context_memory(api: Arc<Api>, args: Fields) -> Out {
    let id = conv_id(&args);
    let doc = match load(&api, &id).await? {
        Ok(doc) => doc,
        Err(missing) => return Ok(missing),
    };
    let settings = api.repos.settings().await.map_err(failed)?.load_fields().await.map_err(failed)?;
    let field = |name: &str| doc.get(name).cloned().unwrap_or(Value::Null);
    let messages = field("messages").as_array().cloned().unwrap_or_default();
    let keep = keep_last_messages(settings.get("memory_keep_last_messages").unwrap_or(&Value::Null));
    let summary = s(&field("context_summary"));
    let through = int(&field("context_summary_through"));
    let stored = int(&field("context_summary_tokens"));
    let tokens = if stored != 0 { stored } else { estimate(summary.chars().count()) };
    // The window-aware `should_compress` lives with the meter: its answer is read from there.
    let meter = super::context::chat_context(api.clone(), &id).await?;
    Ok(json!({
        "ok": true,
        "conv_id": s(&field("id")),
        "title": s(&field("title")),
        "ducky_name": s(&field("ducky_name")),
        "message_count": messages.len(),
        "keep_last": keep,
        "context_summary": summary,
        "context_summary_through": through,
        "context_summary_tokens": tokens,
        "estimated_history_tokens": estimate_messages(&compacted(&messages, &summary, through, "")),
        "compress_recommended": meter.get("compress_recommended").cloned().unwrap_or(json!(false)),
        "auto_compress": settings.get("memory_auto_compress").is_none_or(truthy),
    }))
}

/// `clear_conversation_summary`: saved without touching `updated`.
pub(super) async fn clear_chat_context_summary(api: Arc<Api>, args: Fields) -> Out {
    let id = conv_id(&args);
    let mut doc = match load(&api, &id).await? {
        Ok(doc) => doc,
        Err(missing) => return Ok(missing),
    };
    doc.insert("context_summary".into(), json!(""));
    doc.insert("context_summary_through".into(), json!(0));
    doc.insert("context_summary_tokens".into(), json!(0));
    doc.remove("messages");
    let chats = api.repos.chats().await.map_err(failed)?;
    let who = api.repos.who().await.map_err(failed)?;
    let project_id = chats.conv_project_id(who.id.clone(), pystr(&doc["id"])).await.map_err(failed)?.unwrap_or_else(|| "_no_project".into());
    let save = Save { project_id, doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.map_err(failed)?;
    Ok(json!({"ok": true, "cleared": true}))
}

/// `team_keeper.status(chat_id)`: the app keeper's wake/park clock for this lead
/// (`agent::teams::lead_wake`), so the Plan bar's pill shows while a team is kept.
pub(super) async fn team_keeper_status(_api: Arc<Api>, args: Fields) -> Out {
    Ok(keeper_pill(&args))
}

fn keeper_pill(args: &Fields) -> Value {
    let lead = args.get("chat_id").map(s).unwrap_or_default();
    crate::agent::teams::lead_wake::keeper_status(&lead)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use super::*;
    use crate::agent::teams::lead_wake::{Seen, LEADS};

    #[test]
    fn a_kept_lead_shows_the_keeper_pill_and_an_unkept_one_reads_off() {
        let lead = "keeper-pill-lead";
        let plan = json!({"chat_id": lead, "progress": {"pending": 1}, "nodes": [{"id": "a", "content": "Open", "status": "pending"}]});
        let (none, members) = (BTreeSet::new(), HashMap::new());
        let seen = Seen { busy: &none, movable: &none, jobs: &none, members: &members, blocked: &HashMap::new(), orphaned: &|_| false, stopped: &|_| false, said_blocked: &|_| None };
        LEADS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tick(&[plan], crate::store::now(), &seen, &HashMap::new(), &mut HashMap::new());
        let ask = |chat: &str| keeper_pill(&Fields::from_iter([("chat_id".to_string(), json!(chat))]));
        assert_eq!(ask(lead)["state"], "waiting");
        assert_eq!(ask("not-kept")["state"], "off");
        LEADS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).forget(lead);
    }
}
