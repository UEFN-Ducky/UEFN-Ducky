//! A chat's agent approvals (`frontend/ui_web/panel_chats/permissions.py`, and
//! `permission_prompt.chat_permissions`): Allow everything, the approval mode, its "always
//! allow" rules, and the saved approvals list in Settings. The rows themselves are
//! `tools/panel/permission.rs`'s.
//!
//! Which modes a plugin agent honours is its `register_coding_agent` entry, which only the
//! plugin host has: it is asked for `coding_agent_permission_info` (Hand-off: plugin host —
//! that panel method, `{label, modes, plugin, agents_that_ask}` from `permission_prompt`'s
//! `coding_agent_label`, `_agent_modes`, `_agent_plugin`, `_agents_that_ask`). Ducky's own
//! agent honours every mode and needs no host.
//!
//! `update_agent_plugin` (a Store install of the agent's plugin) is the plugin host's, in
//! `plugins::panel_methods`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, repr, truthy};
use crate::tools::panel::permission::{self as gate, Kv, Rows, MODE_ALL, MODE_ASK, MODE_EDITS};

type Fields = Map<String, Value>;

pub const MODES: [&str; 3] = [MODE_ASK, MODE_EDITS, MODE_ALL];
const NOT_SAVED: &str = "Could not save the permission change.";
const RULES_PREFIX: &str = "agent_allow:";

fn mode_text(mode: &str) -> (&'static str, &'static str) {
    match mode {
        MODE_ASK => ("Ask before changes", "Asks before editing files or running commands."),
        MODE_ALL => ("Allow everything", "Never asks in this chat or the agents it starts."),
        _ => ("Accept edits", "Edits files without asking. Asks before commands."),
    }
}

/// What the pop-up needs of the chat's agent.
#[derive(Clone, Debug, Default)]
pub struct Agent {
    pub id: String,
    pub label: String,
    /// The modes it honours, in `MODES` order; none when it never asks inside Ducky.
    pub modes: Vec<String>,
    /// The installed plugin that adds it: `{id, label, version, source}`; empty for none.
    pub plugin: Map<String, Value>,
    /// Agents on this PC that stop for approval cards (labels).
    pub agents_that_ask: Vec<String>,
}

impl Agent {
    pub fn ducky() -> Agent {
        Agent { id: "ducky".into(), label: "Ducky".into(), modes: MODES.map(String::from).to_vec(), plugin: Map::new(), agents_that_ask: vec!["Ducky".into()] }
    }

    /// From the host's `coding_agent_permission_info` answer.
    pub fn from_info(id: &str, info: &Value) -> Agent {
        let list = |name: &str| info[name].as_array().into_iter().flatten().map(pystr).collect::<Vec<_>>();
        let declared = list("modes");
        Agent {
            id: id.into(),
            label: pystr(&info["label"]),
            modes: MODES.iter().filter(|m| declared.iter().any(|d| d == *m)).map(|m| m.to_string()).collect(),
            plugin: info["plugin"].as_object().cloned().unwrap_or_default(),
            agents_that_ask: list("agents_that_ask"),
        }
    }
}

/// `str.strip().lower().replace("-", "_")`.
fn agent_key(agent: &str) -> String {
    agent.trim().to_lowercase().replace('-', "_")
}

/// `chat_permissions`: everything the chat's permissions pop-up shows.
pub fn chat_permissions(rows: &dyn Rows, conv: &str, agent: &Agent) -> Value {
    let conv = conv.trim();
    let label = agent.label.as_str();
    let allow = gate::allow_state(rows, conv);
    let inherited = truthy(&allow["on"]) && !truthy(&allow["own"]);
    let from_title = pystr(&allow["from_title"]);
    let mode = gate::permission_mode(rows, conv);
    let honours = |m: &str| agent.modes.iter().any(|h| h == m);
    let (mut note, mut hint) = (String::new(), String::new());
    if agent.modes.is_empty() {
        note = format!("{label} edits files and runs commands without asking. Ducky can't stop it to ask first.");
        let others: Vec<&str> = agent.agents_that_ask.iter().map(String::as_str).filter(|name| *name != label).collect();
        if !others.is_empty() {
            hint = format!("To approve changes first, switch this chat to {}.", others.join(" or "));
        }
    }
    let mut update = Value::Null;
    if !agent.modes.is_empty() && MODES.iter().any(|m| !honours(m)) && !agent.plugin.is_empty() {
        let p = |name: &str| agent.plugin.get(name).map(pystr).unwrap_or_default();
        let from_store = matches!(p("source").as_str(), "store" | "");
        update = json!({"plugin_id": p("id"), "label": p("label"), "version": p("version"), "from_store": from_store});
    }
    let modes: Vec<Value> = MODES
        .iter()
        .map(|id| {
            let (name, description) = mode_text(id);
            let reason = if agent.modes.is_empty() {
                note.clone()
            } else if !honours(id) {
                if update.is_null() {
                    format!("Needs a newer version of the plugin that adds {label}.")
                } else {
                    let version = pystr(&update["version"]);
                    let have = if version.is_empty() { String::new() } else { format!(" (this PC has {version})") };
                    format!("Needs a newer {} plugin{have}.", pystr(&update["label"]))
                }
            } else if inherited && *id != MODE_ALL {
                format!("Allow everything is on from {from_title}. Turn it off there.")
            } else {
                String::new()
            };
            json!({"id": id, "label": name, "description": description, "available": reason.is_empty(), "reason": reason})
        })
        .collect();
    json!({
        "mode": mode,
        "label": mode_text(mode).0,
        "own": !inherited,
        "from_title": if inherited { from_title } else { String::new() },
        "agent": agent.id,
        "agent_label": label,
        "asks": !agent.modes.is_empty(),
        "note": note,
        "hint": hint,
        "update": update,
        "modes": modes,
        "rules": gate::allowed_rules(rows, conv),
    })
}

fn arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn failed(e: crate::store::Error) -> String {
    e.0
}

/// The agent the chat's next turn uses: `agent` (the composer's pick), else the chat's own.
async fn agent_for(api: &Api, conv: &str, agent: &str) -> Result<Agent, String> {
    let mut id = agent_key(agent);
    if id.is_empty() {
        let who = api.repos.who().await.map_err(failed)?;
        let doc = api.repos.chats().await.map_err(failed)?.conv_get(who, conv.trim().to_string(), None, false).await.ok().flatten();
        // `_chat_agent`: the stored id as it is, not normalized.
        id = doc.map(|d| arg(&d.as_object().cloned().unwrap_or_default(), "coding_agent")).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into());
    }
    if id == "ducky" {
        return Ok(Agent::ducky());
    }
    let Some(pool) = crate::plugins::pool() else { return Err("the plugin host is not running".into()) };
    let asked = json!({"method": "coding_agent_permission_info", "args": {"agent_id": id}});
    let answers = pool.broadcast("panel_method", asked, Duration::from_secs(10)).await;
    answers
        .into_iter()
        .filter_map(Result::ok)
        .find(|info| info.is_object() && !info["label"].is_null())
        .map(|info| Agent::from_info(&id, &info))
        .ok_or_else(|| format!("The plugin host does not say which approval modes {id} has."))
}

/// Runs `work` on the real rows (they block on the store).
async fn on_rows<T: Send + 'static>(work: impl FnOnce(&Kv) -> T + Send + 'static) -> Result<T, String> {
    let rows = Kv::open().await;
    tokio::task::spawn_blocking(move || work(&rows)).await.map_err(|e| e.to_string())
}

/// `set_agent_allow_everything`: the chat's own "Allow everything" on or off.
pub async fn set_agent_allow_everything(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv, on) = (arg(&args, "conv_id"), args.get("on").is_some_and(truthy));
    on_rows(move |rows| {
        gate::set_allow_everything(rows, &conv, on);
        let mut out = json!({"ok": true});
        out.as_object_mut().unwrap().extend(gate::allow_state(rows, &conv).as_object().cloned().unwrap_or_default());
        out
    })
    .await
}

/// `get_agent_permissions`.
pub async fn get_agent_permissions(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let conv = arg(&args, "conv_id");
    let agent = agent_for(&api, &conv, &arg(&args, "agent")).await?;
    on_rows(move |rows| chat_permissions(rows, &conv, &agent)).await
}

/// `set_agent_permission_mode`: "ask", "edits" or "all" for this chat's next turns.
pub async fn set_agent_permission_mode(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv, mode) = (arg(&args, "conv_id"), args.get("mode").map(pystr).unwrap_or_default());
    let agent = agent_for(&api, &conv, &arg(&args, "agent")).await?;
    on_rows(move |rows| {
        let state = chat_permissions(rows, &conv, &agent);
        let Some(row) = state["modes"].as_array().into_iter().flatten().find(|m| m["id"] == mode.as_str()) else {
            return Err(format!("Unknown permission mode: {}", repr(&json!(mode))));
        };
        if !truthy(&row["available"]) {
            return Err(pystr(&row["reason"]));
        }
        gate::set_permission_mode(rows, &conv, &mode)?;
        let state = chat_permissions(rows, &conv, &agent);
        if state["mode"] != mode.as_str() {
            return Err(NOT_SAVED.into());
        }
        Ok(state)
    })
    .await?
}

/// `remove_agent_permission_rule`: forget one "always allow" rule of this chat.
pub async fn remove_agent_permission_rule(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv, rule) = (arg(&args, "conv_id"), arg(&args, "rule"));
    let agent = agent_for(&api, &conv, &arg(&args, "agent")).await?;
    on_rows(move |rows| {
        gate::forget_rule(rows, &conv, &rule);
        if gate::rules(rows, &conv).contains(&rule) {
            return Err(NOT_SAVED.to_string());
        }
        Ok(chat_permissions(rows, &conv, &agent))
    })
    .await?
}

/// `clear_agent_permission_rules`: forget every rule of this chat; its mode stays.
pub async fn clear_agent_permission_rules(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let conv = arg(&args, "conv_id");
    let agent = agent_for(&api, &conv, &arg(&args, "agent")).await?;
    on_rows(move |rows| {
        gate::clear_rules(rows, &conv);
        let state = chat_permissions(rows, &conv, &agent);
        if truthy(&state["rules"]) {
            return Err(NOT_SAVED.to_string());
        }
        Ok(state)
    })
    .await?
}

/// `list_saved_agent_permissions`: every remembered chat approval, rule by rule.
pub async fn list_saved_agent_permissions(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(failed)?;
    let docs = crate::store::kv::list_docs(store, gate::TABLE, RULES_PREFIX.into()).await.map_err(failed)?;
    let (who, chats) = (api.repos.who().await.map_err(failed)?, api.repos.chats().await.map_err(failed)?);
    let mut out = Vec::new();
    for (key, rules) in docs {
        let conv = key.strip_prefix(RULES_PREFIX).unwrap_or(&key).to_string();
        let Some(chat) = chats.conv_get(who.clone(), conv.clone(), None, false).await.map_err(failed)? else { continue };
        let Some(rules) = rules.as_array() else { continue };
        let title = Some(pystr(&chat["title"])).filter(|t| !t.is_empty() && t != "None").unwrap_or_else(|| "Chat".into());
        for rule in rules.iter().filter_map(Value::as_str).filter(|r| !r.is_empty()) {
            let label = if rule == "*" { "Allow everything in this chat" } else { rule };
            out.push(json!({"conv_id": conv, "title": title, "rule": rule, "label": label}));
        }
    }
    Ok(Value::Array(out))
}

/// `revoke_saved_agent_permission`: remove one approval (Settings), never grant one.
pub async fn revoke_saved_agent_permission(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv, rule) = (args.get("conv_id").map(pystr).unwrap_or_default(), args.get("rule").map(pystr).unwrap_or_default());
    on_rows(move |rows| {
        let remaining: Vec<String> = gate::rules(rows, &conv).into_iter().filter(|r| *r != rule).collect();
        // `_store_rules`, without `forget_rule`'s shared-folder side: Settings lists only the
        // chat's own rows.
        let key = format!("{RULES_PREFIX}{conv}");
        let _ = if remaining.is_empty() { rows.delete(&key) } else { rows.set(&key, json!(remaining)) };
        if gate::rules(rows, &conv) != remaining {
            return Err(NOT_SAVED.to_string());
        }
        Ok(json!({"ok": true}))
    })
    .await?
}

/// The parity probe: `chat_permissions` for `conv_id` with the agent the body describes.
pub async fn probe(body: &Value) -> Result<Value, String> {
    let conv = pystr(&body["conv_id"]);
    let agent = match body["agent"].as_str() {
        Some("ducky") | None => Agent::ducky(),
        Some(id) => Agent::from_info(id, &body["info"]),
    };
    on_rows(move |rows| chat_permissions(rows, &conv, &agent)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_keeps_only_the_modes_ducky_knows_in_order() {
        let info = json!({"label": "Claude Code", "modes": ["all", "edits", "bogus"], "plugin": {"id": "anthropic"}, "agents_that_ask": ["Ducky"]});
        let agent = Agent::from_info("claude_code", &info);
        assert_eq!(agent.modes, vec!["edits".to_string(), "all".to_string()]);
        assert_eq!((agent.label.as_str(), agent.plugin["id"].clone()), ("Claude Code", json!("anthropic")));
        assert_eq!(agent_key(" Claude-Code "), "claude_code");
        assert_eq!(mode_text(MODE_EDITS).0, "Accept edits");
    }
}
