//! A coding-agent chat whose resumed CLI session got too big starts its next turn on a
//! fresh one (`coding_agents/session_refresh.py`), carrying a handoff Ducky builds from
//! what it keeps: the chat's last replies, the files it changed, the skills it read and its
//! plan. Every message stays in the chat; only the agent's resumed thread is dropped.
//!
//! The chat comes in as its stored document (`upstream_session_id`, `coding_agent_stats`,
//! `messages`); whether it sits in a team is the caller's ([`team_chat`]).

use serde_json::{json, Value};

use crate::api::Api;
use crate::store::pyjson::{float, int, pystr, truthy};

pub const FRESH_SESSION_TOKENS: i64 = 2_000_000;
/// A solo chat on an agent whose `context_tokens` is the last step's window (not a thread
/// total) starts fresh past this; Claude Code is left to its own auto-compact.
pub const SOLO_FRESH_TOKENS: i64 = 350_000;
const WINDOW_AGENTS: &[&str] = &["cursor"];
const LAST_REPLIES: usize = 5;
const REPLY_CHARS: usize = 1200;
const HANDOFF_FILES: usize = 15;
const HANDOFF_SKILLS: usize = 10;
const REWOUND_TABLE: &str = "workspace_state";
pub const CACHE_TTL_ENV: &str = "CLAUDE_CODE_PROMPT_CACHE_TTL";

/// `_team_chat`: a lead or member of an agent group, nested groups included.
pub async fn team_chat(api: &Api, conv_id: &str) -> bool {
    // ponytail: team_role sees leaders and members alike, as `_groups_by_member` does.
    crate::agent::teams::orchestrator::load(api).await.team_role(conv_id) != "solo"
}

fn stats(conv: &Value) -> Option<&serde_json::Map<String, Value>> {
    conv.get("coding_agent_stats").and_then(Value::as_object)
}

fn has_session(conv: &Value) -> bool {
    !pystr_or_empty(&conv["upstream_session_id"]).trim().is_empty()
}

/// `str(value or "")`.
fn pystr_or_empty(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

fn turn_tokens(conv: &Value) -> i64 {
    stats(conv).map_or(0, |s| int(s.get("context_tokens").unwrap_or(&Value::Null)))
}

fn agent(conv: &Value) -> String {
    stats(conv).map_or_else(String::new, |s| pystr_or_empty(s.get("coding_agent").unwrap_or(&Value::Null)))
}

/// `needs_fresh_session`.
pub fn needs_fresh_session(conv: &Value, team: bool) -> bool {
    if !has_session(conv) {
        return false;
    }
    let tokens = turn_tokens(conv);
    if WINDOW_AGENTS.contains(&agent(conv).as_str()) && tokens >= SOLO_FRESH_TOKENS {
        return true;
    }
    tokens >= FRESH_SESSION_TOKENS && team
}

/// `team_cache_env`: a team chat waits on teammates longer than Claude's 5-minute prompt
/// cache, so it asks for the 1 h one. A value the person set wins.
pub fn team_cache_env(team: bool) -> Vec<(String, String)> {
    if std::env::var_os(CACHE_TTL_ENV).is_some() || !team {
        return Vec::new();
    }
    vec![(CACHE_TTL_ENV.into(), "1h".into())]
}

// ponytail: no compact on a cold cache. The context checkpoints (300K, 500K, 700K) ask the
// agent, and only its answer (or an unanswered last checkpoint) compacts.

fn messages(conv: &Value) -> &[Value] {
    conv["messages"].as_array().map_or(&[], Vec::as_slice)
}

fn last_replies(conv: &Value) -> Vec<String> {
    let mut rows = Vec::new();
    for message in messages(conv).iter().rev() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let text = if truthy(&message["text"]) { pystr(&message["text"]) } else { pystr_or_empty(&message["content"]) };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let stamp = &message["ts"];
        let when = if truthy(stamp) { float(stamp).and_then(|at| crate::api::reports::boot::local_all("%H:%M", &[at]).pop()).unwrap_or_default() } else { String::new() };
        let clipped = if text.chars().count() <= REPLY_CHARS { text.to_string() } else { text.chars().take(REPLY_CHARS).collect::<String>() + " …" };
        rows.push(format!("- {when} {clipped}").trim_end().to_string());
        if rows.len() >= LAST_REPLIES {
            break;
        }
    }
    rows.reverse();
    rows
}

/// `_recent_work`: files changed and skill sections read, newest first, from its tool steps.
fn recent_work(conv: &Value) -> (Vec<String>, Vec<String>) {
    let (mut files, mut skills) = (Vec::<String>::new(), Vec::<String>::new());
    for message in messages(conv).iter().rev() {
        if !message.is_object() {
            continue;
        }
        for block in message["blocks"].as_array().into_iter().flatten().rev() {
            if block.get("type").and_then(Value::as_str) != Some("tool_call") {
                continue;
            }
            for edit in block["file_edits"].as_array().into_iter().flatten() {
                let path = pystr_or_empty(&edit["path"]);
                let path = path.strip_prefix("abs:").unwrap_or(&path).to_string();
                if !path.is_empty() && !files.contains(&path) && files.len() < HANDOFF_FILES {
                    files.push(path);
                }
            }
            if pystr_or_empty(&block["name"]).ends_with("skill_read_subskill") {
                let args = &block["arguments"];
                let first = |keys: &[&str]| keys.iter().map(|k| &args[*k]).find(|v| truthy(v)).map(pystr).unwrap_or_default();
                let (pack, sub) = (first(&["pack_id", "pack", "skill"]), first(&["subskill_id", "subskill"]));
                let mut label = [pack, sub].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/");
                if truthy(&args["section"]) {
                    label.push_str(&format!(" › {}", pystr(&args["section"])));
                }
                if !label.is_empty() && !skills.contains(&label) && skills.len() < HANDOFF_SKILLS {
                    skills.push(label);
                }
            }
        }
    }
    (files, skills)
}

/// `_plan_outline` of the chat's plan nodes: how many steps are done, and the open steps.
fn plan_outline(nodes: Option<&Value>) -> Vec<String> {
    let Some(nodes) = nodes.and_then(Value::as_array) else { return Vec::new() };
    use crate::agent::plans::tree::{count_steps, is_leaf, outline_numbers};
    let rows = outline_numbers(nodes);
    if rows.is_empty() {
        return Vec::new();
    }
    let counts = count_steps(nodes);
    let mut out = vec![format!("{} of {} steps done. Open steps:", counts["completed"], counts["total"])];
    for (label, node) in &rows {
        if is_leaf(node) && node["status"] != "completed" && node["status"] != "cancelled" {
            let status = node.get("status").map(pystr).unwrap_or_default();
            let content: String = node.get("content").map(pystr).unwrap_or_default().chars().take(140).collect();
            out.push(format!("- {label} {status}: {content}"));
        }
    }
    out
}

/// `fresh_session_handoff`: the text before this turn's message when it starts a fresh
/// session, "" to keep the session. `plan_nodes`: the chat's plan's `nodes`.
pub fn fresh_session_handoff(conv: &Value, team: bool, plan_nodes: Option<&Value>) -> String {
    if !needs_fresh_session(conv, team) {
        return String::new();
    }
    let tokens = turn_tokens(conv);
    let mut parts = vec![
        "## Fresh session".to_string(),
        format!("Your previous session got too big (your last turn re-read {:.1}M tokens), so Ducky started this turn on a fresh one. Every message is still in this chat; nothing was lost.", tokens as f64 / 1_000_000.0),
    ];
    let replies = last_replies(conv);
    if !replies.is_empty() {
        parts.push(String::new());
        parts.push("Where you were (your own last replies, newest last):".into());
        parts.extend(replies);
    }
    let (files, skills) = recent_work(conv);
    if !files.is_empty() {
        parts.push(String::new());
        parts.push("Files you changed (newest first; read one again only if you need its text):".into());
        parts.extend(files.iter().map(|path| format!("- {path}")));
    }
    if !skills.is_empty() {
        parts.push(String::new());
        parts.push(format!("Skill sections you already read: {}", skills.join("; ")));
    }
    let outline = plan_outline(plan_nodes);
    if !outline.is_empty() {
        parts.push(String::new());
        parts.push("Your plan:".into());
        parts.extend(outline);
    }
    parts.extend(["".into(), "Re-read only what you need (ducky_get_plan, project_memory_list, ducky_read_chat) and carry on.".into(), "".into()]);
    parts.join("\n")
}

/// `start_fresh`: drop the resumed thread; the new session reports its own size.
pub fn start_fresh(conv: &mut Value) {
    if let Some(doc) = conv.as_object_mut() {
        doc.insert("upstream_session_id".into(), json!(""));
        doc.insert("coding_agent_stats".into(), Value::Null);
    }
}

fn rewound_key(conv_id: &str) -> String {
    format!("rewound_session:{conv_id}")
}

/// `mark_rewound`: Restart from here cut the chat back, so its resumed thread still holds
/// erased turns; the next turn starts fresh and replays the kept messages.
pub async fn mark_rewound(api: &Api, conv: &mut Value) -> Result<(), String> {
    start_fresh(conv);
    let conv_id = pystr_or_empty(&conv["id"]);
    let store = api.repos.store().await.map_err(|err| err.to_string())?;
    crate::store::kv::set_doc(store, REWOUND_TABLE, rewound_key(&conv_id), json!({"at": crate::store::now()})).await.map_err(|err| err.to_string())
}

/// `take_rewound`: true once after [`mark_rewound`].
pub async fn take_rewound(api: &Api, conv_id: &str) -> bool {
    let Ok(store) = api.repos.store().await else { return false };
    match crate::store::kv::get_doc(store, REWOUND_TABLE, rewound_key(conv_id)).await {
        Ok(Some(_)) => crate::store::kv::delete_doc(store, REWOUND_TABLE, rewound_key(conv_id)).await.is_ok(),
        _ => false,
    }
}

/// `/__rs/cli/session`: `{cases: [{conv, team, plan, now}], rewound: conv_id}`.
pub async fn probe(api: &Api, body: &Value) -> Value {
    let cases: Vec<Value> = body["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|case| {
            let (conv, team) = (&case["conv"], case["team"].as_bool().unwrap_or(false));
            let mut fresh = conv.clone();
            start_fresh(&mut fresh);
            json!({
                "fresh": needs_fresh_session(conv, team),
                "handoff": fresh_session_handoff(conv, team, case.get("plan")),
                "env": team_cache_env(team),
                "started_fresh": fresh,
            })
        })
        .collect();
    let mut rewound = Vec::new();
    if let Some(conv_id) = body["rewound"].as_str() {
        let mut conv = json!({"id": conv_id, "upstream_session_id": "s"});
        rewound.push(json!(mark_rewound(api, &mut conv).await.is_ok()));
        rewound.push(json!(take_rewound(api, conv_id).await));
        rewound.push(json!(take_rewound(api, conv_id).await));
    }
    json!({"ok": true, "cases": cases, "rewound": rewound})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_handoff_lists_open_steps_and_no_titles() {
        let nodes = json!([
            {"id": "t1", "content": "First", "status": "completed", "children": [{"id": "a", "content": "A", "status": "completed"}, {"id": "b", "content": "B", "status": "cancelled"}]},
            {"id": "t2", "content": "Second", "status": "in_progress", "children": [
                {"id": "c", "content": "C", "status": "completed"}, {"id": "d", "content": "D", "status": "in_progress"}, {"id": "e", "content": "E", "status": "pending"}]},
        ]);
        assert_eq!(plan_outline(Some(&nodes)), ["2 of 4 steps done. Open steps:", "- 2.2 in_progress: D", "- 2.3 pending: E"]);
        assert_eq!(plan_outline(Some(&json!([]))), Vec::<String>::new());
        assert_eq!(plan_outline(None), Vec::<String>::new());
    }
}
