//! `ducky_ask_user` (`panel_ui.py`) and `ducky_permission_prompt` (`permission_prompt.py`)
//! on the windows' question broker (`panel_rest::ui_rpc`): the card goes out as a
//! `ui_rpc_request`, the call waits for a real answer.
//!
//! A question never times out. It ends with an answer, the person's Stop, or the chat moving
//! past it; until then it is kept in ducky.db (`ui_rpc:questions`), so a reload, a cancelled
//! call or a restart leaves it open. A card that can't be shown, a stop or a stale question
//! is never an answer: an approval is then a deny.
//!
//! A group member's card carries its hub ids and author badge (`agent::teams::hubs`).
//! The window's active chat (`get_active_conv_id`) is not a caller here: a call carries
//! its identity.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::panel_rest::ui_rpc;
use crate::store::pyjson::{dumps, pystr, truthy};
use crate::store::chat_messages::Save;
use crate::tools::core::{arg_bool, arg_str, text, tool_json, REPOS};
use crate::tools::panel::permission::{decide, starter_root, Kv};
use crate::tools::Run;

const MAX_QUESTIONS: usize = 8;
const MAX_DETAIL: usize = 4000;
const MAX_WARNING: usize = 500;
/// One wait leg; the call asks again until the question ends.
const LEG: Duration = Duration::from_secs(30);
const NO_CARD: &str = "Could not show the approval card.";

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_ask_user", (|args, who| Box::pin(ducky_ask_user(args, who))) as Run),
        ("ducky_permission_prompt", |args, who| Box::pin(ducky_permission_prompt(args, who))),
    ])
}

/// `str(x or "")`.
fn text_of(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// `bool(q.get(name, default))`.
fn flag(question: &Map<String, Value>, name: &str, default: bool) -> bool {
    question.get(name).map_or(default, truthy)
}

/// `_normalize_ask_user_questions`: the questions as the card shows them, or why not.
pub fn normalize(questions: &Value) -> Result<Vec<Value>, String> {
    let questions = questions.as_array().filter(|q| !q.is_empty()).ok_or("questions must be a non-empty list")?;
    if questions.len() > MAX_QUESTIONS {
        return Err(format!("at most {MAX_QUESTIONS} questions per call"));
    }
    let mut cleaned = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for question in questions {
        let question = question.as_object().ok_or("each question must be an object")?;
        let qid = text_of(question.get("id")).trim().to_string();
        let prompt = text_of(question.get("prompt")).trim().to_string();
        if qid.is_empty() {
            return Err("each question needs id".into());
        }
        if seen.contains(&qid) {
            return Err(format!("duplicate question id: {qid}"));
        }
        if prompt.is_empty() {
            return Err(format!("question {qid} needs prompt"));
        }
        seen.push(qid.clone());
        let raw = match question.get("options") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err(format!("question {qid}: options must be a list")),
        };
        let mut options = Vec::new();
        let mut seen_opt: Vec<String> = Vec::new();
        for opt in &raw {
            let opt = opt.as_object().ok_or_else(|| format!("question {qid}: each option must be an object"))?;
            let oid = text_of(opt.get("id")).trim().to_string();
            let label = text_of(opt.get("label")).trim().to_string();
            if oid.is_empty() || label.is_empty() {
                return Err(format!("question {qid}: each option needs id and label"));
            }
            if seen_opt.contains(&oid) {
                return Err(format!("question {qid}: duplicate option id: {oid}"));
            }
            seen_opt.push(oid.clone());
            options.push(json!({"id": oid, "label": label, "description": text_of(opt.get("description")).trim()}));
        }
        let mut row = json!({
            "id": qid,
            "prompt": prompt,
            "options": options,
            "allow_multiple": flag(question, "allow_multiple", false),
            "allow_free_text": flag(question, "allow_free_text", true),
            "required": flag(question, "required", true),
        });
        // Optional: verbatim text in a code block (an approval card's command) and a caution line.
        let detail = text_of(question.get("detail")).trim_end().to_string();
        if !detail.is_empty() {
            row["detail"] = json!(cut(&detail, MAX_DETAIL));
        }
        let warning = text_of(question.get("warning")).trim().to_string();
        if !warning.is_empty() {
            row["warning"] = json!(cut(&warning, MAX_WARNING));
        }
        cleaned.push(row);
    }
    Ok(cleaned)
}

/// `_resolve_ask_user_conv_id`: the calling chat, else `DUCKY_CONV_ID`.
fn asking_chat(who: &Value) -> String {
    let bound = pystr(&who["conv_id"]).trim().to_string();
    if !bound.is_empty() {
        return bound;
    }
    std::env::var("DUCKY_CONV_ID").map(|v| v.trim().to_string()).unwrap_or_default()
}

/// `_show_in_lead_chat`: a team member's card also shows in its lead's chat, with the
/// member's name on it (a card in a member chat nobody had open stopped the whole team).
async fn show_in_lead_chat(payload: &mut Map<String, Value>, conv: &str) {
    let kv = Kv::open().await;
    let me = conv.to_string();
    let lead = tokio::task::spawn_blocking(move || starter_root(&kv, &me)).await.unwrap_or_default();
    if lead.is_empty() || lead == conv {
        return;
    }
    let mut ids: Vec<Value> = payload.get("group_ids").and_then(Value::as_array).into_iter().flatten().map(pystr).filter(|i| !i.trim().is_empty()).map(Value::from).collect();
    if !ids.contains(&json!(lead)) {
        ids.push(json!(lead));
    }
    payload.insert("group_ids".into(), Value::Array(ids));
    payload.insert("lead_conv_id".into(), json!(lead));
    if !payload.get("author").is_some_and(truthy) {
        let chat = chat_doc(conv).await.unwrap_or_default();
        let name = [chat.get("ducky_name"), chat.get("title")].into_iter().map(text_of).map(|n| n.trim().to_string()).find(|n| !n.is_empty());
        payload.insert("author".into(), json!({"name": name.unwrap_or_else(|| "Team member".into()), "member_conv_id": conv}));
    }
}

/// Show the cleaned questions in `conv` and wait for the person: their answer with the
/// questions, or `{"ok": false, "stopped" | "stale" | "error"}`.
pub async fn ask(api: &Api, cleaned: Vec<Value>, title: &str, conv: &str) -> Value {
    let mut payload = Map::new();
    payload.insert("questions".into(), Value::Array(cleaned.clone()));
    if !title.trim().is_empty() {
        payload.insert("title".into(), json!(title.trim()));
    }
    if !conv.is_empty() {
        payload.insert("conv_id".into(), json!(conv));
        crate::agent::teams::hubs::member_card(&mut payload, conv);
        show_in_lead_chat(&mut payload, conv).await;
    }
    let (rid, event) = match ui_rpc::submit(api, "ask_user", &payload).await {
        Ok(submitted) => submitted,
        Err(err) => return json!({"error": err}),
    };
    api.publish(vec![event]);
    let mut out = loop {
        if let Some(out) = ui_rpc::wait(&rid, LEG).await {
            break out;
        }
    };
    let answered = match out.as_object_mut().filter(|o| !o.get("error").is_some_and(truthy)) {
        Some(fields) => {
            fields.insert("questions".into(), Value::Array(cleaned));
            true
        }
        None => false,
    };
    if answered && !conv.is_empty() {
        remember_web_permission(conv, &out).await;
    }
    out
}

/// The chat's record (no transcript).
async fn chat_doc(conv: &str) -> Option<Map<String, Value>> {
    let got = async {
        let who = REPOS.who().await?;
        REPOS.chats().await?.conv_get(who, conv.to_string(), None, false).await
    };
    got.await.ok().flatten().and_then(|doc| doc.as_object().cloned())
}

/// `remember_web_permission`: an allow or deny answer to the web question is kept on the
/// chat ("once" is not), stamped so a running turn's older copy keeps it.
/// ponytail: `tools_web` has the same, and this goes once lib.rs declares that module.
async fn remember_web_permission(conv: &str, out: &Value) {
    let picked: Vec<String> = out["answers"]["web_access"]["selected"].as_array().into_iter().flatten().map(pystr).collect();
    let has = |s: &str| picked.iter().any(|p| p == s);
    if conv.is_empty() || (has("once") && !has("allow")) || (!has("allow") && !has("deny")) {
        return;
    }
    let Some(mut doc) = chat_doc(conv).await else { return };
    let allow = has("allow");
    doc.insert("web_access_allowed".into(), json!(allow));
    doc.insert("web_access_denied".into(), json!(!allow));
    doc.insert("settings_edited".into(), json!(crate::store::now()));
    doc.remove("messages");
    let id = conv.to_string();
    let saved = async move {
        let who = REPOS.who().await?;
        let chats = REPOS.chats().await?;
        let project_id = chats.conv_project_id(who.id.clone(), id).await?.unwrap_or_default();
        chats.conv_save(who, Save { project_id, doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() }).await
    };
    let _ = saved.await;
}

/// `approve_agent_change`: "Ask before changes" for a coding agent (Codex, Claude Code,
/// Cursor) changing a file through Ducky's tools: the card `ducky_permission_prompt` shows,
/// for the matching workspace tool. Blocking: call it off the async workers (the writer's
/// `apply_now`). No app or runtime to show a card in: a no.
pub fn approve_agent_change(conv: &str, op: &str, paths: &[String]) -> bool {
    let (Some(api), Ok(handle)) = (app(), tokio::runtime::Handle::try_current()) else { return false };
    let last = paths.last().cloned().unwrap_or_default();
    let (tool, input) = match op {
        "delete" => ("workspace_delete_file", json!({"path": last})),
        "rename" | "move" if paths.len() > 1 => ("workspace_move_file", json!({"path": paths[0], "destination": last})),
        _ => ("workspace_write_file", json!({"path": last})),
    };
    let kv = handle.block_on(Kv::open());
    let root = handle.block_on(approval_root(api));
    let card = |questions: Value, title: &str| match normalize(&questions) {
        Ok(cleaned) => handle.block_on(ask(api, cleaned, title, conv)),
        Err(err) => json!({"error": err}),
    };
    decide(&kv, tool, &input, conv, &root, &card)["behavior"] == "allow"
}

fn app() -> Option<&'static std::sync::Arc<Api>> {
    crate::bridge::island_host::app()
}

async fn ducky_ask_user(args: Value, who: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let questions = if args["questions"].is_array() { args["questions"].clone() } else { json!([]) };
    let out = match normalize(&questions) {
        Err(err) => json!({"error": err}),
        Ok(cleaned) => match app() {
            Some(api) => ask(api, cleaned, &arg_str(&args, "title"), &asking_chat(&who)).await,
            None => json!({"error": "the question broker is not in this process"}),
        },
    };
    text(tool_json(&out, pretty))
}

/// `_project_root` of `permission_prompt.py`: `DUCKY_PROJECT_ROOT`, else Settings.
async fn approval_root(api: &Api) -> String {
    let raw = std::env::var("DUCKY_PROJECT_ROOT").map(|v| v.trim().to_string()).unwrap_or_default();
    if !raw.is_empty() {
        return raw;
    }
    match crate::api::settings::load(api).await {
        Ok(settings) => pystr(settings.get("uefn_project_root")).trim().to_string(),
        Err(_) => String::new(),
    }
}

/// Claude Code's `--permission-prompt-tool`: `{"behavior": "allow", "updatedInput"}` or
/// `{"behavior": "deny", "message"}`, as `json.dumps` writes it.
async fn ducky_permission_prompt(args: Value, who: Value) -> Value {
    let deny = |why: &str| json!({"behavior": "deny", "message": format!("No approval: {why}")});
    let Some(api) = app() else { return text(dumps(&deny(NO_CARD))) };
    let tool = arg_str(&args, "tool_name");
    let input = args.get("input").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    let conv = asking_chat(&who);
    let root = approval_root(api).await;
    let kv = Kv::open().await;
    let handle = tokio::runtime::Handle::current();
    // The rules read and write ducky.db blocking; the card waits on the broker.
    let decided = tokio::task::spawn_blocking(move || {
        let card = |questions: Value, title: &str| match normalize(&questions) {
            Ok(cleaned) => handle.block_on(ask(api, cleaned, title, &conv)),
            Err(err) => json!({"error": err}),
        };
        decide(&kv, &tool, &input, &conv, &root, &card)
    })
    .await;
    text(dumps(&decided.unwrap_or_else(|_| deny(NO_CARD))))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn questions_are_cleaned_as_the_card_shows_them() {
        let got = super::normalize(&json!([{"id": " q ", "prompt": "Go?", "options": [{"id": "y", "label": "Yes"}], "detail": "cmd  \n", "required": 0}])).unwrap();
        assert_eq!(got, vec![json!({"id": "q", "prompt": "Go?", "options": [{"id": "y", "label": "Yes", "description": ""}], "allow_multiple": false, "allow_free_text": true, "required": false, "detail": "cmd"})]);
        for (bad, why) in [
            (json!([]), "questions must be a non-empty list"),
            (json!([{"prompt": "x"}]), "each question needs id"),
            (json!([{"id": "a"}]), "question a needs prompt"),
            (json!([{"id": "a", "prompt": "p"}, {"id": "a", "prompt": "p"}]), "duplicate question id: a"),
            (json!([{"id": "a", "prompt": "p", "options": "x"}]), "question a: options must be a list"),
            (json!([{"id": "a", "prompt": "p", "options": [{"id": "o"}]}]), "question a: each option needs id and label"),
        ] {
            assert_eq!(super::normalize(&bad), Err(why.to_string()));
        }
    }
}
