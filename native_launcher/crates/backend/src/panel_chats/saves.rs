//! The heals in `chats/saves.py`: a turn that died without its assistant row gets an
//! interrupted one, so the chat shows what happened instead of a prompt with no answer.
//! The row goes in through the store's `upsert_run_message` (the run's row after the last
//! prompt is replaced, else appended), as `upsert_in_flight_assistant` does.

use serde_json::{json, Map, Value};

use crate::store::chats::Chats;
use crate::store::duckies::Who;
use crate::store::pyjson::{float, pystr, truthy};
use crate::store::Result;

pub const KILLED_TURN_ERROR: &str = "Closed while the agent was still going.";

/// The chat's last prompt or reply.
fn last_turn_row(doc: &Value) -> Option<&Map<String, Value>> {
    let rows = doc["messages"].as_array()?;
    rows.iter().rev().filter_map(Value::as_object).find(|m| matches!(m.get("role").and_then(Value::as_str), Some("user" | "assistant")))
}

fn ts(value: Option<&Value>) -> f64 {
    value.filter(|v| truthy(v)).and_then(float).unwrap_or(0.0)
}

/// `heal_usage_orphaned_turn`'s test: usage was saved after the last prompt but no reply
/// landed. `sent_before`: only a prompt sent before then counts (a newer one may still run).
pub fn usage_orphaned(doc: &Value, sent_before: Option<f64>) -> bool {
    let Some(last) = last_turn_row(doc).filter(|m| m.get("role") == Some(&json!("user"))) else { return false };
    let Some(calls) = doc["token_usage"]["calls"].as_array().filter(|c| !c.is_empty()) else { return false };
    let sent = ts(last.get("ts"));
    if sent_before.is_some_and(|before| sent >= before) {
        return false;
    }
    calls.iter().filter_map(Value::as_object).any(|c| ts(c.get("ts")) > sent)
}

/// `heal_killed_coding_turn`'s row: the run's own incomplete reply, now with the error, or
/// a new interrupted reply after a lone prompt. None when the chat needs nothing.
pub fn killed_row(doc: &Value, run_id: &str, now: f64) -> Option<Value> {
    let last = last_turn_row(doc)?;
    if last.get("role") == Some(&json!("assistant")) {
        let mine = last.get("run_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default() == run_id;
        let errored = last.get("error").filter(|v| truthy(v)).is_some_and(|e| !pystr(e).trim().is_empty());
        if !mine || !last.get("incomplete").is_some_and(truthy) || errored {
            return None;
        }
        let mut row = last.clone();
        row.insert("error".into(), json!(KILLED_TURN_ERROR));
        row.insert("run_id".into(), json!(run_id));
        return Some(Value::Object(row));
    }
    let agent = doc.get("coding_agent").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    Some(json!({"role": "assistant", "content": "", "text": "", "ts": now, "coding_agent": agent.trim(),
                "run_id": run_id, "incomplete": true, "error": KILLED_TURN_ERROR}))
}

/// The run id [`killed_row`]'s row is stored under: the run's, when the row is its own
/// unfinished reply; none for the stub after a lone prompt, so the stub is a new row and
/// a reply this run left above a later prompt stays.
fn row_key(doc: &Value, run_id: &str) -> String {
    let own = last_turn_row(doc).is_some_and(|m| m.get("role") == Some(&json!("assistant")));
    if own { run_id.to_string() } else { String::new() }
}

/// `heal_usage_orphaned_turn` on a chat read with its messages.
pub async fn heal_usage_orphaned_turn(chats: &Chats, who: &Who, doc: &Value, sent_before: Option<f64>) -> Result<bool> {
    if !usage_orphaned(doc, sent_before) {
        return Ok(false);
    }
    let (conv, now) = (pystr(&doc["id"]), crate::store::now());
    let rid = format!("{}{conv}", crate::store::chat_messages::HEAL_RUN);
    let row = json!({"role": "assistant", "content": "", "text": "", "ts": now, "incomplete": true, "error": KILLED_TURN_ERROR, "run_id": rid});
    chats.upsert_run_message(who.clone(), conv, rid, row, now, None).await?;
    Ok(true)
}

/// `heal_usage_orphaned_turns_for_project` (boot): the ids of the chats it healed.
pub async fn heal_usage_orphaned_turns_for_project(chats: &Chats, who: &Who, project_id: &str, sent_before: Option<f64>) -> Result<Vec<String>> {
    let mut healed = Vec::new();
    for stub in chats.conv_list(who.clone(), project_id.to_string(), false).await? {
        if stub["token_usage"]["calls"].as_array().is_none_or(|c| c.is_empty()) {
            continue;
        }
        let Some(doc) = chats.conv_get(who.clone(), pystr(&stub["id"]), Some(project_id.to_string()), true).await? else { continue };
        if heal_usage_orphaned_turn(chats, who, &doc, sent_before).await? {
            healed.push(pystr(&doc["id"]));
        }
    }
    Ok(healed)
}

/// The reply a run was still saving when the app closed (its own `run_id`, `incomplete`,
/// no error): `(run_id, the row marked interrupted)`.
pub fn left_unfinished(doc: &Value, now: f64) -> Option<(String, Value)> {
    let last = last_turn_row(doc).filter(|m| m.get("role") == Some(&json!("assistant")))?;
    let rid = last.get("run_id").filter(|v| truthy(v)).map(pystr)?;
    killed_row(doc, &rid, now).map(|row| (rid, row))
}

/// Boot: each chat updated since `since` whose turn died with the app gets its interrupted
/// row: a reply left mid-turn ([`left_unfinished`]) or a prompt with usage and no reply.
/// `running` skips chats a turn runs in already.
pub async fn heal_at_boot(chats: &Chats, who: &Who, since: f64, running: &(dyn Fn(&str) -> bool + Sync)) -> Result<Vec<String>> {
    let mut healed = Vec::new();
    for (project, stub) in chats.conv_list_all_projects(who.clone(), false).await? {
        let id = pystr(&stub["id"]);
        if ts(stub.get("updated")) < since || running(&id) {
            continue;
        }
        let Some(doc) = chats.conv_get(who.clone(), id.clone(), Some(project), true).await? else { continue };
        let now = crate::store::now();
        if let Some((rid, row)) = left_unfinished(&doc, now) {
            chats.upsert_run_message(who.clone(), id.clone(), rid, row, now, None).await?;
            healed.push(id);
        } else if heal_usage_orphaned_turn(chats, who, &doc, None).await? {
            healed.push(id);
        }
    }
    Ok(healed)
}

/// `heal_killed_coding_turn`: a dead run that left only the prompt (or its unfinished
/// reply) gets the interrupted row.
pub async fn heal_killed_coding_turn(chats: &Chats, who: &Who, conv_id: &str, run_id: &str) -> Result<bool> {
    let (cid, rid) = (conv_id.trim(), run_id.trim());
    if cid.is_empty() || rid.is_empty() {
        return Ok(false);
    }
    let Some(doc) = chats.conv_get(who.clone(), cid.to_string(), None, true).await? else { return Ok(false) };
    let now = crate::store::now();
    let Some(row) = killed_row(&doc, rid, now) else { return Ok(false) };
    chats.upsert_run_message(who.clone(), cid.to_string(), row_key(&doc, rid), row, now, None).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_with_newer_usage_and_no_reply_is_orphaned() {
        let doc = json!({"messages": [{"role": "user", "ts": 10.0}], "token_usage": {"calls": [{"ts": 11.0}]}});
        assert!(usage_orphaned(&doc, None));
        assert!(!usage_orphaned(&doc, Some(10.0)));
        let answered = json!({"messages": [{"role": "user", "ts": 10.0}, {"role": "assistant"}], "token_usage": {"calls": [{"ts": 11.0}]}});
        assert!(!usage_orphaned(&answered, None));
        let row = killed_row(&json!({"messages": [{"role": "user"}], "coding_agent": " codex "}), "r1", 5.0).unwrap();
        assert_eq!((row["coding_agent"].clone(), row["run_id"].clone()), (json!("codex"), json!("r1")));
        let unfinished = json!({"messages": [{"role": "assistant", "run_id": "r1", "incomplete": true}]});
        assert_eq!(killed_row(&unfinished, "r1", 0.0).unwrap()["error"], KILLED_TURN_ERROR);
        assert!(killed_row(&unfinished, "r2", 0.0).is_none());
    }

    #[test]
    fn a_reply_left_mid_turn_keeps_its_calls_and_is_marked_interrupted() {
        let calls = json!([{"type": "tool_call", "id": "a", "name": "ping"}, {"type": "tool_call", "id": "b", "name": "ping"}]);
        let doc = json!({"messages": [{"role": "user"}, {"role": "assistant", "run_id": "r9", "incomplete": true, "blocks": calls}]});
        let (rid, row) = left_unfinished(&doc, 1.0).unwrap();
        assert_eq!((rid.as_str(), &row["error"], &row["blocks"]), ("r9", &json!(KILLED_TURN_ERROR), &calls));
        let finished = json!({"messages": [{"role": "user"}, {"role": "assistant", "run_id": "r9", "blocks": calls}]});
        assert!(left_unfinished(&finished, 1.0).is_none());
        let stopped = json!({"messages": [{"role": "assistant", "run_id": "r9", "incomplete": true, "error": "Stopped"}]});
        assert!(left_unfinished(&stopped, 1.0).is_none());
    }

    #[test]
    fn a_stub_after_a_lone_prompt_is_a_new_row() {
        let unfinished = json!({"messages": [{"role": "user"}, {"role": "assistant", "run_id": "r1", "incomplete": true}]});
        assert_eq!(row_key(&unfinished, "r1"), "r1");
        // The run's reply above a later prompt is not the stub's row: the stub has no id to find it by.
        let moved_on = json!({"messages": [{"role": "assistant", "run_id": "r1", "incomplete": true}, {"role": "user"}]});
        assert_eq!(killed_row(&moved_on, "r1", 0.0).unwrap()["content"], "");
        assert_eq!(row_key(&moved_on, "r1"), "");
    }
}
