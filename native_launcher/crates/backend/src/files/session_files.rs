//! The files a chat's agents edited (`frontend/ui_web/session_files.py`): read from the
//! chat's successful write and path tool calls.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

const WRITE_TOOLS: [&str; 6] = [
    "workspace_write_file", "workspace_edit_file", "workspace_multi_edit", "workspace_replace_lines",
    "create_project_verse_file", "create_project_file",
];
const PATH_TOOLS: [&str; 3] = ["rename_project_entry", "move_project_entry", "workspace_move_file"];
static NO_ARGS: Value = Value::Null;
const PATH_KEYS: [&str; 5] = ["relative_path", "path", "destination", "source_relative", "dest_parent_relative"];

fn path_from_args(args: &Value) -> String {
    PATH_KEYS.iter().filter_map(|k| args[*k].as_str()).find(|p| !p.trim().is_empty()).map(|p| p.trim().replace('\\', "/")).unwrap_or_default()
}

fn lines_in(content: &str) -> usize {
    content.matches('\n').count() + usize::from(!content.is_empty() && !content.ends_with('\n'))
}

/// The tool-call blocks of a message.
fn calls(message: &Value) -> impl Iterator<Item = &Value> {
    message["blocks"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_call")
}

/// `(name, args)` of the assistant's successful calls.
fn succeeded(message: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let mine = message["role"] == "assistant";
    calls(message).filter(move |b| mine && b["status"] == "success").map(|b| {
        let args = if b["arguments"].is_object() { &b["arguments"] } else { &NO_ARGS };
        (b["name"].as_str().unwrap_or_default(), args)
    })
}

/// `message_stats`: one message's tool calls and the files its successful writes touched.
pub fn message_stats(message: &Value) -> (usize, BTreeSet<String>) {
    let files = succeeded(message)
        .filter(|(name, _)| WRITE_TOOLS.contains(name) || PATH_TOOLS.contains(name))
        .map(|(_, args)| path_from_args(args))
        .filter(|p| !p.is_empty())
        .collect();
    (calls(message).count(), files)
}

/// `session_stats_from_messages`: `{tool_call_count, file_count}`.
pub fn session_stats(messages: &[Value]) -> Value {
    let (mut count, mut files) = (0, BTreeSet::new());
    for message in messages {
        let (n, paths) = message_stats(message);
        count += n;
        files.extend(paths);
    }
    json!({"tool_call_count": count, "file_count": files.len()})
}

/// `compute_session_files` over a chat's messages: one entry per path, the latest call's kind.
pub fn session_files(messages: &[Value]) -> Vec<Value> {
    let mut by_path: Vec<(String, Value)> = Vec::new(); // insertion order, as Python's dict
    for (name, args) in messages.iter().flat_map(succeeded) {
        let path = path_from_args(args);
        if path.is_empty() {
            continue;
        }
        let entry = if WRITE_TOOLS.contains(&name) {
            let kind = if name.starts_with("create_project_") { "create" } else { "write" };
            let mut entry = Map::from_iter([("path".into(), json!(path)), ("kind".into(), json!(kind))]);
            let lines = args["content"].as_str().map(lines_in).unwrap_or(0);
            if lines > 0 {
                entry.insert("lines_added".into(), json!(lines));
            }
            Value::Object(entry)
        } else if PATH_TOOLS.contains(&name) {
            json!({"path": path, "kind": if name == "rename_project_entry" { "rename" } else { "move" }})
        } else {
            continue;
        };
        match by_path.iter_mut().find(|(p, _)| *p == path) {
            Some(slot) => slot.1 = entry,
            None => by_path.push((path, entry)),
        }
    }
    by_path.into_iter().map(|(_, e)| e).collect()
}
