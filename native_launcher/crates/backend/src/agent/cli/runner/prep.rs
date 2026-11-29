//! What a coding-agent turn works out before it launches (`coding_agents/runner.py`): the
//! session it resumes, the pictures and history it is handed, and the lines put before the
//! message. The chat comes in as its stored document.
//!
//! ponytail: `_normalize_launch_model`'s plugin hook (`register_coding_agent(normalize_model=…)`)
//! runs in the plugin sidecar; [`launch_model`] is its fallback, used when no hook answers.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::files::paths::real_path;
use crate::store::pyjson::{pystr, truthy};

/// How much of a Claude session log is read: a long chat's log reaches 500+ MB.
const LOG_TAIL: u64 = 400_000;
pub const HISTORY_PREFIX_MAX_CHARS: usize = 6000;
pub const PERMISSION_NOTE: &str =
    "[ducky:permissions] Allow everything is on for this chat: commands and file changes run without approval cards. Never ask the person to approve a command.\n\n";

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// `permission_note`: a line before the turn's message when the chat allows everything, so
/// a lead stops asking the person to approve commands that are already allowed.
pub async fn permission_note(conv_id: &str) -> &'static str {
    if crate::terminals::tools::chat_allows_everything(conv_id).await { PERMISSION_NOTE } else { "" }
}

/// `inject_bootstrap_if_stale`: once per app version the chat is stamped; a resumed
/// session of an agent that only reads its system prompt on the first turn (not Claude
/// Code, which reads it every launch) gets the current bootstrap pasted before the message.
pub fn inject_bootstrap_if_stale(conv: &mut Value, prompt: &str, system_prompt: &str, app_version: &str, session_id: &str, agent_id: &str) -> String {
    if s(&conv["rules_app_version"]) == app_version {
        return prompt.to_string();
    }
    conv["rules_app_version"] = json!(app_version);
    let body = system_prompt.trim();
    if session_id.trim().is_empty() || agent_id == "claude_code" || body.is_empty() {
        return prompt.to_string();
    }
    format!("## Ducky bootstrap updated (this EXE)\n{body}\n\n{prompt}")
}

/// `_normalize_launch_model` with no plugin hook: "default" means the CLI's own pick.
pub fn launch_model(model: &str) -> String {
    let model = model.trim();
    if model.to_lowercase() == "default" { String::new() } else { model.to_string() }
}

/// `read_session_id`: the stored `<agent>:<session>`, only for this agent.
pub fn read_session_id(conv: &Value, agent_id: &str) -> String {
    let raw = s(&conv["upstream_session_id"]).trim().to_string();
    match raw.split_once(':') {
        Some((prefix, sid)) if prefix == agent_id => sid.trim().to_string(),
        _ => String::new(),
    }
}

pub fn store_session_id(conv: &mut Value, agent_id: &str, session_id: &str) {
    let sid = session_id.trim();
    conv["upstream_session_id"] = json!(if sid.is_empty() { String::new() } else { format!("{agent_id}:{sid}") });
}

/// Claude Code's `~/.claude/projects` folder name for a working folder.
pub fn claude_project_slug(project_root: &str) -> String {
    project_root.trim().chars().map(|ch| if ":\\/ ".contains(ch) { '-' } else { ch }).collect()
}

/// `Path.home()`.
pub fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

pub fn claude_session_log(home: &Path, project_root: &str, session_id: &str) -> PathBuf {
    home.join(".claude").join("projects").join(claude_project_slug(project_root)).join(format!("{}.jsonl", session_id.trim()))
}

/// `uefn_mcp_pending_in_log`: the log's last word on MCP servers still lists `uefn` as
/// pending or failed. Blocking.
#[allow(clippy::disallowed_methods)]
pub fn uefn_mcp_pending_in_log(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut raw = Vec::new();
    let read = file.seek(SeekFrom::End(0)).and_then(|end| file.seek(SeekFrom::Start(end.saturating_sub(LOG_TAIL)))).and_then(|_| file.read_to_end(&mut raw));
    if read.is_err() || !path.is_file() {
        return false;
    }
    let mut last: Option<Vec<String>> = None;
    for line in String::from_utf8_lossy(&raw).lines() {
        if !line.contains("pendingMcpServers") && !line.contains("failedMcpServers") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let att = if row["attachment"].is_object() { &row["attachment"] } else { &row };
        let Some(att) = att.as_object() else { continue };
        if att.contains_key("pendingMcpServers") || att.contains_key("failedMcpServers") {
            let names = |key: &str| att.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
            last = Some(names("pendingMcpServers").iter().chain(names("failedMcpServers").iter()).map(pystr).collect());
        }
    }
    last.is_some_and(|names| names.iter().any(|name| name == "uefn"))
}

/// `last_turn_called_uefn`: the last assistant message has a `mcp__uefn__` tool in it.
pub fn last_turn_called_uefn(conv: &Value) -> bool {
    let messages = conv["messages"].as_array().cloned().unwrap_or_default();
    match messages.iter().rev().find(|m| m.is_object() && m["role"] == "assistant") {
        Some(msg) => {
            let blocks = if truthy(&msg["blocks"]) { msg["blocks"].clone() } else { json!([]) };
            blocks.to_string().contains("mcp__uefn__")
        }
        None => false,
    }
}

/// `drop_dead_claude_session`: Claude keeps `pendingMcpServers` for the life of a session,
/// so a session whose last turn never reached `uefn` and whose log still says so starts
/// fresh; the next turn then gets Ducky's tools. Answers the session to resume. Blocking.
pub fn drop_dead_claude_session(conv: &mut Value, agent_id: &str, project_root: &str, home: &Path) -> String {
    let session = read_session_id(conv, agent_id);
    if agent_id != "claude_code" || session.is_empty() || last_turn_called_uefn(conv) {
        return session;
    }
    if uefn_mcp_pending_in_log(&claude_session_log(home, project_root, &session)) {
        store_session_id(conv, agent_id, "");
        return String::new();
    }
    session
}

/// `collect_image_paths`: the pictures (and video frames) on the chat's last user message,
/// as full paths under `conv_dir` (the chat's own folder) that are there. Blocking.
pub fn collect_image_paths(conv: &Value, conv_dir: &Path) -> Vec<String> {
    let messages = conv["messages"].as_array().cloned().unwrap_or_default();
    let Some(last_user) = messages.iter().rev().find(|m| m["role"] == "user") else { return Vec::new() };
    let mut out = Vec::new();
    for att in last_user["attachments"].as_array().into_iter().flatten().filter(|a| a.is_object()) {
        let rels: Vec<&Value> = match att["kind"].as_str() {
            Some("image") => vec![&att["path"]],
            Some("video") => att["frames"].as_array().into_iter().flatten().filter(|f| f.is_object()).map(|f| &f["path"]).collect(),
            _ => continue,
        };
        for rel in rels {
            let rel = s(rel).trim().to_string();
            if rel.is_empty() {
                continue;
            }
            let full = real_path(&conv_dir.join(&rel));
            if full.is_file() {
                out.push(full.to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// `build_history_prefix`: the earlier turns, for an agent that cannot resume a session.
pub fn build_history_prefix(conv: &Value, max_chars: usize) -> String {
    let messages = conv["messages"].as_array().cloned().unwrap_or_default();
    let history: Vec<Value> = messages[..messages.len().saturating_sub(1)].iter().filter(|m| m.is_object()).cloned().collect();
    if history.is_empty() {
        return String::new();
    }
    let flat = crate::agent::turn::agents::flatten_transcript(&history, max_chars);
    if flat.trim().is_empty() {
        return String::new();
    }
    format!("Earlier turns of this conversation (you have no session memory — read this first):\n{flat}\n\n--- current request ---\n")
}

/// `merge_steered_blocks`: the person's mid-turn messages go into the agent's final blocks
/// after the tool call that handed them over (else at the end), after any already there.
pub fn merge_steered_blocks(final_blocks: &mut Vec<Value>, live: &[Value]) {
    for block in live.iter().filter(|b| b["type"] == "user") {
        let after = s(&block["after"]);
        let mut at = final_blocks
            .iter()
            .position(|b| !after.is_empty() && b["type"] == "tool_call" && b["id"] == after.as_str())
            .map_or(final_blocks.len(), |i| i + 1);
        while at < final_blocks.len() && final_blocks[at]["type"] == "user" {
            at += 1;
        }
        final_blocks.insert(at, block.clone());
    }
}

/// The parity probe (blocking): `{bootstrap: [{conv, prompt, system, version, session,
/// agent}], sessions: [{conv, agent}], slugs, models, logs: [path], dead: [{conv, agent,
/// root, home}], images: [{conv, dir}], history: [{conv, max}], merge: [{final, live}]}` →
/// each answer, with the chat as the call left it where it changes one.
pub fn probe(body: &Value) -> Value {
    let list = |name: &str| body[name].as_array().cloned().unwrap_or_default();
    let text = |v: &Value, name: &str| v[name].as_str().unwrap_or_default().to_string();
    let bootstrap: Vec<Value> = list("bootstrap")
        .into_iter()
        .map(|c| {
            let mut conv = c["conv"].clone();
            let out = inject_bootstrap_if_stale(&mut conv, &text(&c, "prompt"), &text(&c, "system"), &text(&c, "version"), &text(&c, "session"), &text(&c, "agent"));
            json!({"text": out, "conv": conv})
        })
        .collect();
    let sessions: Vec<String> = list("sessions").iter().map(|c| read_session_id(&c["conv"], &text(c, "agent"))).collect();
    let slugs: Vec<String> = list("slugs").iter().map(|r| claude_project_slug(r.as_str().unwrap_or_default())).collect();
    let models: Vec<String> = list("models").iter().map(|m| launch_model(m.as_str().unwrap_or_default())).collect();
    let logs: Vec<bool> = list("logs").iter().map(|p| uefn_mcp_pending_in_log(Path::new(p.as_str().unwrap_or_default()))).collect();
    let dead: Vec<Value> = list("dead")
        .into_iter()
        .map(|c| {
            let mut conv = c["conv"].clone();
            let session = drop_dead_claude_session(&mut conv, &text(&c, "agent"), &text(&c, "root"), Path::new(&text(&c, "home")));
            json!({"session": session, "conv": conv})
        })
        .collect();
    let images: Vec<Vec<String>> = list("images").iter().map(|c| collect_image_paths(&c["conv"], Path::new(&text(c, "dir")))).collect();
    let history: Vec<String> = list("history").iter().map(|c| build_history_prefix(&c["conv"], c["max"].as_u64().map_or(HISTORY_PREFIX_MAX_CHARS, |n| n as usize))).collect();
    let merge: Vec<Vec<Value>> = list("merge")
        .into_iter()
        .map(|c| {
            let mut blocks = c["final"].as_array().cloned().unwrap_or_default();
            merge_steered_blocks(&mut blocks, c["live"].as_array().map(Vec::as_slice).unwrap_or_default());
            blocks
        })
        .collect();
    json!({"ok": true, "bootstrap": bootstrap, "sessions": sessions, "slugs": slugs, "models": models, "logs": logs, "dead": dead, "images": images, "history": history, "merge": merge})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_and_slugs() {
        let mut conv = json!({"upstream_session_id": " codex:abc "});
        assert_eq!(read_session_id(&conv, "codex"), "abc");
        assert_eq!(read_session_id(&conv, "claude_code"), "");
        store_session_id(&mut conv, "codex", " ");
        assert_eq!(conv["upstream_session_id"], "");
        assert_eq!(claude_project_slug(r" C:\Users\a b/c "), "C--Users-a-b-c");
        assert_eq!(launch_model(" Default "), "");
    }
}
