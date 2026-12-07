//! `copy_support_dump` (`frontend/support_dump.py`): a Discord-sized text of the app's
//! state (plugins, agents, errors, activity). Keys only as yes/no; secrets redacted.
#![allow(clippy::disallowed_methods)] // the database read runs inside spawn_blocking

use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

use super::feedback::redact;
use crate::api::reports::boot::local_all;
use crate::api::site::app_version;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::store::{migrate, now};
use crate::workflows::services::method;

type Fields = Map<String, Value>;

const SOFT_CAP: usize = 1800;
const ERROR_LINES: usize = 20;

fn text(value: &Value, key: &str) -> String {
    value.get(key).filter(|value| truthy(value)).map(pystr).unwrap_or_default().trim().to_string()
}

async fn listener_line(api: &Arc<Api>) -> String {
    let Ok(status) = method(api, "get_listener_status", json!({})).await else { return "unknown".into() };
    if !status.is_object() {
        return "unknown".into();
    }
    let mut bits = vec![if status.get("online").is_some_and(truthy) { "online" } else { "offline" }.to_string()];
    if status.get("wedged").is_some_and(truthy) {
        bits.push("wedged".into());
    }
    let name = text(&status, "uefn_project_name");
    if !name.is_empty() {
        bits.push(name);
    }
    bits.join(" · ")
}

/// `_key_line`'s providers: each plugin-contributed `llm_providers` row's id (else its
/// `secret_key`), lower-cased, first of each kept.
fn provider_ids(rows: &[Value]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for row in rows.iter().filter(|row| row.is_object()) {
        let id = [text(row, "id"), text(row, "secret_key")].into_iter().find(|id| !id.is_empty()).unwrap_or_default().to_lowercase();
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn join_keys(parts: Vec<String>) -> String {
    if parts.is_empty() { "(none)".into() } else { parts.join(" ") }
}

/// `_key_line`: `<provider>=yes|no` per plugin `llm_providers` row; "(none)" with none.
async fn key_line(api: &Arc<Api>) -> String {
    let ids = provider_ids(&crate::panel_chats::send::contributed("llm_providers").await);
    if ids.is_empty() {
        return join_keys(Vec::new());
    }
    let Ok(store) = api.repos.store().await else { return "(unavailable)".into() };
    let mut parts = Vec::new();
    for id in ids {
        let Ok(key) = crate::agent::providers::secrets::get_key(store, &id).await else { return "(unavailable)".into() };
        parts.push(format!("{id}={}", if key.is_some() { "yes" } else { "no" }));
    }
    join_keys(parts)
}

/// `_db_line`: schema version, integrity and size of `ducky.db`.
fn db_line(path: PathBuf) -> String {
    let read = || -> rusqlite::Result<String> {
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        Ok(format!("schema {}/{}, integrity {integrity}, {} KB", migrate::user_version(&conn)?, migrate::head(), size / 1024))
    };
    read().unwrap_or_else(|_| "unavailable (Error)".into())
}

async fn plugin_lines(api: &Arc<Api>) -> Vec<String> {
    let rows = match method(api, "list_uefn_plugins", json!({})).await {
        Ok(Value::Array(rows)) => rows,
        Ok(Value::Object(answer)) => answer.get("plugins").and_then(Value::as_array).cloned().unwrap_or_default(),
        _ => return vec!["  (unavailable)".into()],
    };
    let out: Vec<String> = rows
        .iter()
        .filter(|row| row.is_object())
        .map(|row| {
            let or_unknown = |key: &str| Some(text(row, key)).filter(|value| !value.is_empty()).unwrap_or_else(|| "?".into());
            format!("  {} {} {}", or_unknown("id"), or_unknown("version"), if row.get("enabled").is_some_and(truthy) { "on" } else { "off" })
        })
        .collect();
    if out.is_empty() {
        vec!["  (none installed)".into()]
    } else {
        out
    }
}

async fn agent_lines(api: &Arc<Api>) -> Vec<String> {
    // ponytail: `list_coding_agents` goes to the plugin host; when it fails or answers without an
    // `agents` list (no host running), the built-in agent alone is listed, as Python's `detect_all`.
    let payload = method(api, "list_coding_agents", json!({}))
        .await
        .ok()
        .filter(|answer| answer["agents"].is_array())
        .unwrap_or_else(|| json!({"agents": [crate::agent::cli::agents::ducky_row()]}));
    let out: Vec<String> = payload["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|agent| agent.is_object())
        .map(|agent| {
            let label = [text(agent, "label"), text(agent, "id")].into_iter().find(|label| !label.is_empty()).unwrap_or_else(|| "?".into());
            let state = if !agent.get("enabled").is_none_or(truthy) {
                "disabled"
            } else if agent.get("available").is_some_and(truthy) {
                "available"
            } else {
                "unavailable"
            };
            let status = text(agent, "status");
            let extra = if status.is_empty() { String::new() } else { format!(" — {status}") };
            format!("  {label}: {state}{extra}")
        })
        .collect();
    if out.is_empty() {
        vec!["  (none)".into()]
    } else {
        out
    }
}

/// The newest lines of the error log or the activity log, as Settings shows them.
async fn log(api: &Arc<Api>, name: &str) -> Vec<String> {
    let lines = method(api, name, json!({})).await.unwrap_or_default();
    lines.as_array().into_iter().flatten().take(ERROR_LINES).map(pystr).collect()
}

/// `format_support_dump`, cut to `max_chars` (0: whole).
pub async fn dump(api: &Arc<Api>, max_chars: usize) -> String {
    let path = api.repos.data_dir().join("ducky.db");
    let (stamp, database) = tokio::task::spawn_blocking(move || (local_all("%Y-%m-%d %H:%M:%S", &[now()]).pop().unwrap_or_else(|| "?".into()), db_line(path)))
        .await
        .unwrap_or_else(|_| ("?".into(), "unavailable (Error)".into()));
    let model = match crate::api::settings::load(api).await {
        Ok(settings) => pystr(settings.get("default_model")).trim().to_string(),
        Err(_) => String::new(),
    };
    let mut lines = vec![
        format!("UEFN-Ducky support dump  {stamp}"),
        "Privacy: errors and plugin/app status only — no chats, keys, or personal files.".to_string(),
        format!("App: {}", app_version()),
        format!("Listener: {}", listener_line(api).await),
        format!("Default model: {}", if model.is_empty() { "(none)" } else { &model }),
        format!("Keys: {}", key_line(api).await),
        format!("Database: {database}"),
        "Plugins:".to_string(),
    ];
    lines.extend(plugin_lines(api).await);
    lines.push("Agents:".into());
    lines.extend(agent_lines(api).await);
    for (title, name) in [("Errors", "get_errors"), ("Log", "get_log")] {
        let rows = log(api, name).await;
        lines.push(format!("{title} (24h, newest {}):", rows.len()));
        if rows.is_empty() {
            lines.push("  (none)".into());
        }
        lines.extend(rows);
    }
    let text = redact(&lines.join("\n"));
    if max_chars == 0 || text.chars().count() <= max_chars {
        return text;
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(48)).collect();
    format!("{}\n… truncated — copy Log / Errors for the rest.", kept.trim_end())
}

pub async fn copy_support_dump(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(dump(&api, SOFT_CAP).await.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_line_lists_each_contributed_provider_once() {
        let rows = [json!({"id": " OpenAI "}), json!({"secret_key": "anthropic"}), json!({"id": "openai"}), json!({"label": "no id"}), json!("x")];
        assert_eq!(provider_ids(&rows), vec!["openai".to_string(), "anthropic".into()]);
        assert_eq!(join_keys(Vec::new()), "(none)");
        assert_eq!(join_keys(vec!["openai=yes".into(), "anthropic=no".into()]), "openai=yes anthropic=no");
    }
}
