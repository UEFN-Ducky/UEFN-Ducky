//! Shared spaces (`uefn_plugins/spaces.py`, and `scopes.py`'s `shared_scope`,
//! `sharing_allowed` and `purge_space`): what state a space's copy is in, which plugins an
//! account switch restarts, and a copy's rows and files going.
//!
//! ponytail: the provider (which spaces exist, who may use them, how a copy travels) is
//! signed Store plugin code and stays in the sidecar; what it answers comes in as
//! arguments here (`has_provider`, `settled`). The space's workflows, version history,
//! search records and folder junctions of `purge_space` go with their own repos' moves.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::scopes::{scopes_root, valid_space_id, LOCAL};
use crate::store::pyjson::{pystr, truthy};
use crate::store::{plugin_data, plugin_kv, Store};

/// A provider reports one; these are read-only (`no_provider`, core's own, stays writable).
pub const STATES_READ_ONLY: [&str; 6] = ["paused", "waiting", "locked", "lost", "unavailable", "reset"];
pub const STATE_CLOSED: &str = "lost";

fn read_only(state: &str) -> bool {
    STATES_READ_ONLY.contains(&state)
}

/// `shared_scope` from the space's sync row. `locked`: the account's data key is not on
/// this PC; `settled`: the provider's `settle_lost` answer for a lost space.
pub fn shared_scope_from(account: &str, space: &str, sync: &Map<String, Value>, locked: bool, has_provider: bool, settled: Option<&str>) -> Value {
    let mut state = pystr(&sync["state"]);
    if state == "lost" {
        state = settled.filter(|s| !s.is_empty()).unwrap_or("lost").to_string();
    }
    if !matches!(state.as_str(), "unavailable" | "lost") && locked {
        state = "locked".into();
    } else if !truthy(&sync["synced_at"]) && !matches!(state.as_str(), "paused" | "unavailable" | "lost") {
        state = "waiting".into();
    } else if !read_only(&state) && !has_provider {
        state = "no_provider".into();
    }
    let label = if truthy(&sync["label"]) { pystr(&sync["label"]) } else { "Shared".into() };
    let reason = if truthy(&sync["error"]) { pystr(&sync["error"]) } else { String::new() };
    json!({"account": account, "id": space, "kind": "shared", "label": label, "spaceId": space,
           "readOnly": read_only(&state), "state": state, "reason": reason})
}

pub async fn shared_scope(store: &Store, account: &str, space: &str, locked: bool, has_provider: bool, settled: Option<&str>) -> Result<Value, String> {
    let sync = plugin_data::sync_get(store, account.into(), space.into()).await.map_err(|e| e.to_string())?;
    Ok(shared_scope_from(account, space, &sync, locked, has_provider, settled))
}

/// `sharing_allowed`: false only when the plugin's manifest says `"data_sharing": false`.
/// Blocking (one manifest read): call it inside `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn sharing_allowed(plugins_dir: &Path, plugin: &str) -> bool {
    let Ok(raw) = std::fs::read(plugins_dir.join(plugin).join(super::store::PLUGIN_MANIFEST)) else { return true };
    serde_json::from_slice::<Value>(&raw).map(|manifest| manifest.get("data_sharing") != Some(&Value::Bool(false))).unwrap_or(true)
}

/// `on_account_change`'s plugins: every plugin that showed a shared space's copy for
/// either account (`before`, `after` are account ids), and every plugin that keeps
/// folders linked for an account (`folder_plugins`). Sorted; empty means nothing restarts.
pub async fn account_change_plugins(store: &Store, plugins_dir: PathBuf, before: &str, after: &str, folder_plugins: Vec<String>) -> Result<Vec<String>, String> {
    let mut linked = Vec::new();
    let accounts: std::collections::BTreeSet<&str> = [before, after].into_iter().filter(|a| *a != LOCAL).collect();
    for account in accounts {
        let links = plugin_data::links(store, account.into()).await.map_err(|e| e.to_string())?;
        linked.extend(links.into_iter().filter(|(_, space)| valid_space_id(space.as_str().unwrap_or_default())).map(|(plugin, _)| plugin));
    }
    let allowed = tokio::task::spawn_blocking(move || linked.into_iter().filter(|plugin| sharing_allowed(&plugins_dir, plugin)).collect::<Vec<_>>());
    let mut plugins: Vec<String> = allowed.await.map_err(|e| e.to_string())?;
    plugins.extend(folder_plugins);
    plugins.sort();
    plugins.dedup();
    Ok(plugins)
}

/// `purge_space`'s rows and files: the space's docs, sync row, links and plugin cache rows,
/// then its folder here. A link inside is removed, never followed (`remove_dir_all` does
/// not follow symlinks or junctions).
pub async fn purge_space(store: &Store, data_dir: &Path, account: &str, space: &str) -> Result<(), String> {
    if !valid_space_id(space) {
        return Ok(());
    }
    plugin_data::delete_scope(store, account.into(), space.into()).await.map_err(|e| e.to_string())?;
    plugin_kv::delete_scope(store, account.into(), space.into()).await.map_err(|e| e.to_string())?;
    let tree = scopes_root(data_dir, account).join(space);
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let gone = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&tree) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    });
    gone.await.map_err(|e| e.to_string())?
}

/// For the parity tests (`/__rs/plugins/spaces/{function}`).
pub async fn probe(store: &Store, data_dir: &Path, function: &str, body: &Value) -> Value {
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let answer = match function {
        "shared_scope" => shared_scope(store, &text("account"), &text("space"), body["locked"] == true, body["has_provider"] == true, body["settled"].as_str()).await,
        "account_change_plugins" => {
            let folders = body["folders"].as_array().map(|rows| rows.iter().map(pystr).collect()).unwrap_or_default();
            account_change_plugins(store, data_dir.join("uefn_plugins"), &text("before"), &text("after"), folders).await.map(|rows| json!(rows))
        }
        "purge_space" => purge_space(store, data_dir, &text("account"), &text("space")).await.map(|_| Value::Null),
        _ => Err(format!("unknown function: {function}")),
    };
    match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(state: &str, synced_at: f64, label: &str) -> Map<String, Value> {
        json!({"label": label, "state": state, "error": "", "synced_at": synced_at}).as_object().cloned().unwrap()
    }

    #[test]
    fn a_space_state_follows_pythons_rules() {
        let state = |s: &Map<String, Value>, locked, provider, settled| shared_scope_from("a", "t", s, locked, provider, settled)["state"].clone();
        assert_eq!(state(&sync("ok", 1.0, ""), false, true, None), "ok");
        assert_eq!(state(&sync("ok", 1.0, ""), true, true, None), "locked");
        assert_eq!(state(&sync("lost", 1.0, ""), true, true, None), "lost");
        assert_eq!(state(&sync("lost", 1.0, ""), false, true, Some("ok")), "ok");
        assert_eq!(state(&sync("ok", 0.0, ""), false, true, None), "waiting");
        assert_eq!(state(&sync("paused", 0.0, ""), false, false, None), "paused");
        assert_eq!(state(&sync("ok", 1.0, ""), false, false, None), "no_provider");
        let scope = shared_scope_from("a", "t", &sync("reset", 1.0, "Team"), false, true, None);
        assert_eq!(scope["readOnly"], true);
        assert_eq!(scope["label"], "Team");
        assert_eq!(shared_scope_from("a", "t", &sync("ok", 1.0, ""), false, true, None)["label"], "Shared");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn data_sharing_false_keeps_a_plugin_local() {
        let dir = std::env::temp_dir().join(format!("ducky-spaces-{}", std::process::id()));
        for (name, manifest) in [("local", r#"{"data_sharing": false}"#), ("shared", r#"{"data_sharing": true}"#)] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("plugin.json"), manifest).unwrap();
        }
        assert!(!sharing_allowed(&dir, "local") && sharing_allowed(&dir, "shared") && sharing_allowed(&dir, "missing"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
