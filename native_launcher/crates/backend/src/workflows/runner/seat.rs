//! What the Agent and Finish steps ask of the chats (`runner.py`'s `_post_to_chat`,
//! `_ensure_pipeline_group`, `_existing_pipeline_ducky`, `_create_pipeline_ducky`,
//! `_seat_agent_cluster` and `_run_message_and_wait`), answered by the Rust chat and team
//! code directly rather than by panel methods nobody else calls.

use std::sync::Arc;

use serde_json::{json, Value};

use super::Fields;
use crate::agent::plans::team::chat;
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

fn s(v: &Value, name: &str) -> String {
    v.get(name).filter(|x| !x.is_null()).map(pystr).unwrap_or_default().trim().to_string()
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn refused(why: impl Into<String>) -> Value {
    json!({"ok": false, "error": why.into()})
}

/// `_post_to_chat`: the message into the chat as it is. False: the chat is gone.
pub async fn post(api: &Api, conv_id: &str, message: Value) -> Result<bool, String> {
    crate::agent::teams::tools::append_message(api, conv_id, message).await
}

/// The newest chat (not a group) titled `title` among sidebar rows.
fn titled(rows: &Value, title: &str) -> Option<String> {
    rows.as_array()?.iter().find(|r| s(r, "title") == title && !truthy(&r["is_group"])).map(|r| s(r, "id"))
}

/// `post_workflow_message`: `text` into the caller's chat, else into the chat titled `title`
/// (made the first time). `{conv_id, title, created}`.
pub async fn report(api: &Arc<Api>, caller: &str, title: &str, text: &str) -> Result<Value, String> {
    let message = json!({"role": "assistant", "content": text, "text": text, "ts": crate::store::now()});
    if !caller.is_empty() && post(api, caller, message.clone()).await? {
        return Ok(json!({"conv_id": caller, "title": "", "created": false}));
    }
    let rows = crate::api::chats::list_conversations(Arc::clone(api), Fields::new()).await?;
    let (id, created) = match titled(&rows, title) {
        Some(id) => (id, false),
        None => (crate::api::chats::for_teams::create_conversation(api, &fields([("title", json!(title))])).await?.get("id").map(pystr).unwrap_or_default(), true),
    };
    if id.is_empty() || !post(api, &id, message).await? {
        return Err(format!("Could not post into the {title} chat"));
    }
    Ok(json!({"conv_id": id, "title": title, "created": created}))
}

/// `_caller_group`: (hub, its folder) of the group the calling chat is or sits in.
async fn caller_group(api: &Api, caller: &str) -> Option<(String, String)> {
    let conv = chat(api, caller).await?;
    if truthy(&conv["is_group"]) {
        return Some((caller.to_string(), s(&conv, "folder_id")));
    }
    let parent = s(&conv, "parent_conv_id");
    let hub = chat(api, &parent).await.filter(|p| truthy(&p["is_group"]))?;
    Some((parent, s(&hub, "folder_id")))
}

/// `_ensure_pipeline_group`: the run's group, else the caller's own, else one named after
/// the workflow beside the calling chat (reused every run). Never nested in the caller's.
async fn ensure_group(api: &Arc<Api>, asked: &Value) -> Result<(String, String), String> {
    let (gid, folder) = (s(asked, "group_id"), s(asked, "group_folder_id"));
    if !gid.is_empty() {
        return Ok((gid, folder));
    }
    let caller = s(asked, "caller_conv_id");
    if let Some(own) = caller_group(api, &caller).await {
        return Ok(own);
    }
    let beside = chat(api, &caller).await.map(|c| s(&c, "folder_id")).unwrap_or_default();
    let name = Some(s(asked, "workflow_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "Workflow".into());
    // ponytail: the hub's leader pointer (Python set it to the caller) is left as the group has it.
    let made = crate::api::chats::group_find_or_create(Arc::clone(api), fields([("name", json!(name)), ("folder_id", json!(beside)), ("open_tab", json!(false))])).await?;
    if made["ok"] != true || s(&made, "id").is_empty() {
        return Err(Some(s(&made, "error")).filter(|e| !e.is_empty()).unwrap_or_else(|| "workflow group_create failed".into()));
    }
    Ok((s(&made, "id"), s(&made, "folder_id")))
}

/// The Agent step's seat: `{ok, conv_id, group_id, group_folder_id}` or `{ok: false, error}`.
/// `ducky` is `chat:<id>` (that chat), blank / `__new__` / `__blank__` (a new chat in the
/// run's group) or a ducky profile (its idle seat in the group, else a new one).
pub async fn seat(api: &Arc<Api>, asked: &Value) -> Result<Value, String> {
    let ducky = s(asked, "ducky");
    if let Some(id) = ducky.strip_prefix("chat:") {
        let id = id.trim();
        let Some(conv) = chat(api, id).await.filter(|c| !truthy(&c["is_group"])) else {
            return Ok(refused("Assigned ducky is unavailable. Choose another in the Agent node."));
        };
        if id == s(asked, "caller_conv_id") {
            return Ok(refused("This ducky is running the workflow. Assign another ducky or choose Create new when workflow runs."));
        }
        if RUNS.is_running(id) {
            return Ok(refused("Assigned ducky is busy. Try again when it finishes or choose Create new when workflow runs."));
        }
        return Ok(json!({"ok": true, "conv_id": s(&conv, "id")}));
    }
    let (gid, folder) = ensure_group(api, asked).await?;
    if matches!(ducky.as_str(), "" | "__new__" | "__blank__") {
        let title = Some(s(asked, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| "Workflow ducky".into());
        let args = fields([("folder_id", json!(folder)), ("title", json!(title)), ("ducky_name", json!("Ducky")), ("model", json!(s(asked, "model"))), ("parent_conv_id", json!(gid))]);
        let made = crate::api::chats::for_teams::create_conversation(api, &args).await?;
        return Ok(json!({"ok": true, "conv_id": made.get("id").map(pystr).unwrap_or_default(), "group_id": gid, "group_folder_id": folder}));
    }
    let args = fields([("group_id", json!(gid)), ("profile_id", json!(ducky)), ("model", json!(s(asked, "model")))]);
    let seated = crate::agent::teams::seats::group_seat_profile(Arc::clone(api), args).await?;
    if seated["ok"] != true {
        return Ok(refused(Some(s(&seated, "error")).filter(|e| !e.is_empty()).unwrap_or_else(|| "group_invite failed".into())));
    }
    Ok(json!({"ok": true, "conv_id": s(&seated["member"], "member_conv_id"), "group_id": gid, "group_folder_id": folder}))
}

/// `_run_message_and_wait`: the seat's turn and its reply, `{status, conv_id, assistant_text}`.
/// ponytail: the step's model, pictures, web pass and run folders are not handed on here;
/// the seat already has its model. Add them when an Agent step needs them.
pub async fn run_and_wait(api: &Api, wait: &Value) -> Result<Value, String> {
    let conv_id = s(wait, "conv_id");
    let mode = Some(s(wait, "mode")).filter(|m| !m.is_empty()).unwrap_or_else(|| "agent".into());
    let timeout = wait["timeout_sec"].as_f64().unwrap_or(180.0);
    Ok(crate::agent::teams::tools::run_and_wait(api, &conv_id, &pystr(&wait["text"]), &mode, &s(wait, "parent"), timeout, false).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_trimmed_fields() {
        let v = json!({"a": " x ", "n": null, "i": 3});
        assert_eq!(s(&v, "a"), "x");
        assert_eq!(s(&v, "n"), "");
        assert_eq!(s(&v, "missing"), "");
        assert_eq!(s(&v, "i"), "3");
        assert_eq!(refused("no")["ok"], false);
    }

    #[test]
    fn reports_go_to_the_chat_with_that_title_never_a_group() {
        let rows = json!([
            {"id": "g", "title": "Workflow reports", "is_group": true},
            {"id": "other", "title": "Something else"},
            {"id": "r", "title": "Workflow reports", "is_group": false},
        ]);
        assert_eq!(titled(&rows, "Workflow reports").as_deref(), Some("r"));
        assert_eq!(titled(&rows, "Missing"), None);
        assert_eq!(titled(&json!(null), "Workflow reports"), None);
    }

    /// The installed apps before this answered none of these panel methods, so a step
    /// that called them failed with "This backend doesn't answer this yet".
    #[test]
    fn workflow_steps_call_no_unanswered_chat_methods() {
        let steps = include_str!("steps.rs");
        for name in ["seat_workflow_ducky", "run_message_and_wait", "append_chat_message", "post_workflow_message"] {
            assert!(!steps.contains(&format!("\"{name}\"")), "steps.rs still calls the panel method {name}");
        }
    }
}
