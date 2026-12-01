//! The Store, plugin data, scope, team and live panel methods that need the plugin host's
//! own state (loaded plugins, scope claims, the spaces provider, the sync scheduler, live
//! groups). Each is the sidecar's `panel_method` op (`plugin_host/panel_methods.py`), sent to
//! the host that runs its plugin; its pushes come back as the host's event lines.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{pool, PANEL_LIMIT};
use crate::api::{Api, Method, Reach};

/// Which host answers a method.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    /// The host running `args.plugin_id` (an isolated plugin's own, else the shared one).
    Plugin,
    /// The shared host: app-wide calls (Store installs, the scope switch, live teams).
    Shared,
    /// Every host, answers merged: each knows only its own plugins.
    Every,
}

macro_rules! forwarded {
    ($($name:literal => $route:ident $(, $reach:ident)?;)*) => {
        /// Every forwarded method, its route and who may call it.
        pub const TABLE: &[(&str, Route, Reach)] = &[$(($name, Route::$route, forwarded!(@reach $($reach)?))),*];

        pub fn methods() -> HashMap<&'static str, Method> {
            HashMap::from([$(
                ($name, Method {
                    run: |api, args| Box::pin(forward(api, $name, Route::$route, args)),
                    reach: forwarded!(@reach $($reach)?),
                }),
            )*])
        }
    };
    (@reach) => { Reach::Anyone };
    (@reach $reach:ident) => { Reach::$reach };
}

forwarded! {
    // The Store: install, update, remove, enable.
    "duckyos_store_download" => Shared;
    "install_uefn_plugin_bytes" => Shared;
    "get_uefn_plugin_contributions" => Every;
    "set_uefn_plugin_enabled" => Plugin;
    "get_uefn_plugin_secret_labels" => Plugin;
    // Settings only: Ducky's own window, never over HTTP (Python's `REMOTE_DENY`).
    "set_uefn_plugin_secret" => Plugin, Window;
    "set_uefn_plugin_allowed_models" => Plugin, Window;
    "test_uefn_plugin_secret" => Plugin, Window;
    "uninstall_uefn_plugin" => Plugin;
    "reload_uefn_plugin" => Plugin, ThisPc;
    // A plugin's cache, prefs and data service.
    "plugin_cache_get" => Plugin;
    "plugin_cache_set" => Plugin;
    "plugin_cache_clear" => Plugin;
    "plugin_prefs_get_all" => Shared;
    "plugin_prefs_set" => Plugin;
    "plugin_data" => Plugin;
    // Live editing on a team copy.
    "plugin_live_join" => Plugin;
    "plugin_live_leave" => Plugin;
    "plugin_live_send" => Plugin;
    "plugin_live_hold" => Plugin;
    "plugin_live_holds" => Plugin;
    "plugin_live_set_my_state" => Plugin;
    "plugin_live_share" => Plugin;
    "plugin_live_shared" => Plugin;
    "plugin_live_member_states" => Plugin;
    "plugin_live_status" => Plugin;
    "live_overview" => Shared;
    "live_team_join" => Shared;
    "live_team_invite" => Shared;
    "live_team_leave" => Shared;
    // Scopes, spaces and team copies.
    "plugin_scope_status" => Plugin;
    "plugin_scope_choices" => Shared;
    "plugin_team_overview" => Shared;
    // ponytail: the app-wide switch runs in the shared host, so an isolated plugin restarts
    // on its next call, not at once; broadcast it if an isolated plugin keeps data.
    "plugin_scope_set_all" => Shared;
    "plugin_scope_set" => Plugin;
    "plugin_scope_sync" => Plugin;
    "plugin_scope_retry" => Plugin;
    "plugin_scope_drop" => Plugin;
    "space_reset_settle" => Shared;
    "plugin_scope_activity" => Plugin;
    "plugin_scope_lock" => Plugin;
    "plugin_scope_unlock" => Plugin;
    "plugin_scope_break" => Plugin;
    "plugin_scope_ask" => Plugin;
    "plugin_scope_resolve" => Plugin;
    "plugin_scope_restore" => Plugin;
    "plugin_scope_history" => Plugin;
    "plugin_scope_mode" => Plugin;
    "plugin_scope_push" => Plugin;
    "plugin_scope_pull" => Plugin;
    "plugin_scope_save_unsent" => Plugin;
    "plugin_data_copy_to_space" => Plugin;
    "plugin_data_open_web" => Plugin;
}

const NOT_RUNNING: &str = "the plugin host is not running";

/// One forwarded call. A host that fails or stopped answers `{ok: false, error}`.
pub async fn forward(_api: Arc<Api>, method: &str, route: Route, args: Map<String, Value>) -> Result<Value, String> {
    let Some(pool) = pool() else { return Ok(json!({"ok": false, "error": NOT_RUNNING})) };
    let plugin_id = args.get("plugin_id").and_then(Value::as_str).unwrap_or_default().to_string();
    let fields = json!({"method": method, "args": args});
    let answer = match route {
        Route::Plugin => pool.for_plugin(&plugin_id).call("panel_method", fields, PANEL_LIMIT).await,
        Route::Shared => pool.shared.call("panel_method", fields, PANEL_LIMIT).await,
        Route::Every => Ok(merge_contributions(pool.broadcast("panel_method", fields, PANEL_LIMIT).await)),
    };
    Ok(answer.unwrap_or_else(|error| json!({"ok": false, "error": error})))
}

/// `update_agent_plugin`: the permissions pop-up's Update. The shared host installs the
/// Store's newest copy of the plugin that adds the agent (the composer's pick, else the
/// chat's own); the answer is the pop-up again, with that agent's new modes.
pub async fn update_agent_plugin(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    use crate::panel_chats::permissions::get_agent_permissions;
    let text = |name: &str| args.get(name).filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default();
    let conv = text("conv_id");
    let mut agent = text("agent");
    if agent.is_empty() {
        let state = get_agent_permissions(api.clone(), Map::from_iter([("conv_id".to_string(), json!(conv))])).await?;
        agent = crate::store::pyjson::pystr(&state["agent"]);
    }
    let asked = Map::from_iter([("agent".to_string(), json!(agent))]);
    let done = forward(api.clone(), "update_agent_plugin", Route::Shared, asked).await?;
    if done.get("ok") != Some(&Value::Bool(true)) {
        return Err(done.get("error").map(crate::store::pyjson::pystr).unwrap_or_default());
    }
    get_agent_permissions(api, Map::from_iter([("conv_id".to_string(), json!(conv)), ("agent".to_string(), json!(agent))])).await
}

fn invalid(plugin: &str) -> Value {
    json!({"ok": false, "error": format!("invalid plugin id: {}", crate::store::pyjson::repr(&json!(plugin)))})
}

/// `ducky_team_status`: a plugin's copy and state; for a team copy also who is in it, its
/// locks, what waits to go out or come in, and conflicts (`panel_plugin_data._team_summary`).
pub async fn team_status(api: Arc<Api>, plugin: &str) -> Result<Value, String> {
    let pid = plugin.trim();
    if !super::scopes::valid_plugin_id(pid) {
        return Ok(invalid(plugin));
    }
    forward(api, "ai_plugin_team_status", Route::Plugin, Map::from_iter([("plugin_id".to_string(), json!(pid))])).await
}

/// `ducky_team_lock`: take (`acquire`) or give back (`release`) one unit of a plugin's
/// team copy (`spaces.team_lock`); someone else's lock answers who holds it.
pub async fn team_lock(api: Arc<Api>, plugin: &str, unit: &str, action: &str) -> Result<Value, String> {
    let pid = plugin.trim();
    if !super::scopes::valid_plugin_id(pid) {
        return Ok(invalid(plugin));
    }
    if !matches!(action, "acquire" | "release") {
        return Ok(json!({"ok": false, "error": "action must be acquire or release"}));
    }
    let args = [("plugin_id", json!(pid)), ("unit", json!(unit)), ("action", json!(action))];
    forward(api, "ai_plugin_team_lock", Route::Plugin, args.into_iter().map(|(name, value)| (name.to_string(), value)).collect()).await
}

/// `get_uefn_plugin_contributions` of every host: the shared host's answer (first), with
/// each other host's lists and maps added when both are ok.
pub fn merge_contributions(answers: Vec<Result<Value, String>>) -> Value {
    let mut answers = answers.into_iter();
    let mut out = match answers.next() {
        Some(Ok(Value::Object(first))) => first,
        Some(Err(error)) => return json!({"ok": false, "error": error}),
        _ => return json!({"ok": false, "error": NOT_RUNNING}),
    };
    if out.get("ok") != Some(&Value::Bool(true)) {
        return Value::Object(out);
    }
    for answer in answers {
        let Ok(Value::Object(more)) = answer else { continue };
        if more.get("ok") != Some(&Value::Bool(true)) {
            continue;
        }
        for (key, value) in more {
            match (out.get_mut(&key), value) {
                (Some(Value::Array(have)), Value::Array(add)) => {
                    for row in add {
                        if key != "enabled_ids" || !have.contains(&row) {
                            have.push(row);
                        }
                    }
                }
                (Some(Value::Object(have)), Value::Object(add)) => have.extend(add),
                (None, value) => drop(out.insert(key, value)),
                _ => {}
            }
        }
    }
    Value::Object(out)
}

/// `panel_ui._plugin_panel` for `ducky_ui_navigate` to a `plugin_panel`: `item_id` is
/// `<plugin_id>` or `<plugin_id>:<panel_id>`; the answer is `{plugin_id, panel_id, title}`
/// or `{error}`. The panels are every host's `ui_panels` (enabled plugins only, as the
/// hosts list them), read once the hosts have loaded them ([`loaded_contributions`]).
pub async fn plugin_panel(item_id: &str) -> Value {
    let ask = || async {
        let pool = pool()?;
        let asked = json!({"method": "get_uefn_plugin_contributions", "args": {}});
        Some(pool.broadcast("panel_method", asked, std::time::Duration::from_secs(10)).await)
    };
    pick_panel(&loaded_contributions(ask, LOAD_POLL).await, item_id)
}

/// How often a lookup asks again while a host still loads its plugins.
const LOAD_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Every host's contributions, merged, once none answers `plugins_loading`. Python's
/// lookup (`get_contributions` → `ensure_plugins_loaded()`) waits for the load with no
/// time limit; this waits the same. A host that stops or fails answers an error, not
/// `plugins_loading`, so it ends the wait; no host running is `{}`.
pub async fn loaded_contributions<F, Fut>(mut ask: F, every: std::time::Duration) -> Value
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Vec<Result<Value, String>>>>,
{
    loop {
        let Some(answers) = ask().await else { return json!({}) };
        if !answers.iter().any(|a| matches!(a, Ok(v) if v.get("error").and_then(Value::as_str) == Some("plugins_loading"))) {
            return merge_contributions(answers);
        }
        tokio::time::sleep(every).await;
    }
}

/// The tick gate's plugin checks (`plugin_host/tick_checks.plugin_issues`: hidden
/// characters, the `backend/*.py` import scan, the `plugin.json` rules and refs) on these
/// full paths, as the shared host runs them. A host that is down, fails or times out is an
/// `Err`: the caller refuses the tick, never passes it.
pub async fn tick_plugin_checks(files: &[std::path::PathBuf]) -> Result<Vec<String>, String> {
    let pool = pool().ok_or_else(|| NOT_RUNNING.to_string())?;
    let files: Vec<String> = files.iter().map(|f| f.to_string_lossy().replace('\\', "/")).collect();
    let asked = json!({"method": "tick_plugin_checks", "args": {"files": files}});
    tick_issues(&pool.shared.call("panel_method", asked, PANEL_LIMIT).await?)
}

/// The issue lines of a `tick_plugin_checks` answer; `{ok: false}` or a bad shape is an `Err`.
pub fn tick_issues(answer: &Value) -> Result<Vec<String>, String> {
    if answer.get("ok") != Some(&Value::Bool(true)) {
        return Err(answer.get("error").and_then(Value::as_str).unwrap_or("the plugin checks did not answer").to_string());
    }
    let rows = answer.get("issues").and_then(Value::as_array).ok_or("the plugin checks did not answer")?;
    Ok(rows.iter().map(crate::store::pyjson::pystr).collect())
}

/// The lookup itself: the plugin's panel by id, else its first one.
pub fn pick_panel(contrib: &Value, item_id: &str) -> Value {
    let (plugin_id, panel_id) = item_id.split_once(':').unwrap_or((item_id, ""));
    let plugin_id = plugin_id.trim().to_lowercase();
    let rows = contrib.get("ui_panels").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let panels: Vec<&Map<String, Value>> = rows.iter().filter_map(Value::as_object).filter(|r| r.get("plugin_id").and_then(Value::as_str) == Some(plugin_id.as_str())).collect();
    let Some(first) = panels.first() else {
        return json!({"error": format!("plugin {} has no panel", crate::files::paths::pyrepr(&plugin_id))});
    };
    let panel = panels.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(panel_id.trim())).unwrap_or(first);
    let text = |key: &str| panel.get(key).filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr);
    json!({"plugin_id": plugin_id, "panel_id": text("id").unwrap_or_default(),
           "title": text("title").or_else(|| text("id")).unwrap_or_default()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_is_listed_once_and_reload_stays_on_this_pc() {
        let names: std::collections::HashSet<_> = TABLE.iter().map(|(name, ..)| *name).collect();
        assert_eq!(names.len(), TABLE.len());
        assert_eq!(methods().len(), TABLE.len());
        assert_eq!(methods()["reload_uefn_plugin"].reach, Reach::ThisPc);
        for name in ["set_uefn_plugin_secret", "set_uefn_plugin_allowed_models", "test_uefn_plugin_secret"] {
            assert_eq!(methods()[name].reach, Reach::Window, "{name}");
        }
        assert_eq!(methods()["plugin_scope_set"].reach, Reach::Anyone);
    }

    #[test]
    fn contributions_add_up_across_hosts() {
        let shared = json!({"ok": true, "dock_panels": [{"id": "a"}], "agent_tools": {"a": 1}, "enabled_ids": ["a", "b"]});
        let own = json!({"ok": true, "dock_panels": [{"id": "b"}], "agent_tools": {"b": 2}, "enabled_ids": ["b"], "sounds": []});
        let merged = merge_contributions(vec![Ok(shared.clone()), Ok(own), Ok(json!({"ok": false, "error": "plugins_loading"})), Err("stopped".into())]);
        assert_eq!(merged, json!({"ok": true, "dock_panels": [{"id": "a"}, {"id": "b"}], "agent_tools": {"a": 1, "b": 2}, "enabled_ids": ["a", "b"], "sounds": []}));
        let loading = json!({"ok": false, "error": "plugins_loading"});
        assert_eq!(merge_contributions(vec![Ok(loading.clone()), Ok(shared)]), loading);
        assert_eq!(merge_contributions(vec![Err("stopped".into())]), json!({"ok": false, "error": "stopped"}));
    }

    #[test]
    fn a_plugin_panel_is_found_by_id_else_its_first() {
        let contrib = json!({"ui_panels": [{"plugin_id": "kit", "id": "main", "title": "Kit"}, {"plugin_id": "kit", "id": "side"}, "junk"]});
        assert_eq!(pick_panel(&contrib, " KIT :side"), json!({"plugin_id": "kit", "panel_id": "side", "title": "side"}));
        assert_eq!(pick_panel(&contrib, "kit:nope"), json!({"plugin_id": "kit", "panel_id": "main", "title": "Kit"}));
        assert_eq!(pick_panel(&contrib, "gone"), json!({"error": "plugin 'gone' has no panel"}));
    }

    #[test]
    fn a_tick_check_that_fails_is_an_error_never_a_pass() {
        assert_eq!(tick_issues(&json!({"ok": true, "issues": ["a.py:1: hidden character U+200B; delete it (it changes how the code reads)."]})).unwrap().len(), 1);
        assert_eq!(tick_issues(&json!({"ok": true, "issues": []})), Ok(vec![]));
        assert_eq!(tick_issues(&json!({"ok": false, "error": "boom"})), Err("boom".to_string()));
        assert!(tick_issues(&json!({"ok": true})).is_err());
        assert!(tick_issues(&json!({})).is_err());
    }

    #[tokio::test]
    async fn a_lookup_made_while_the_hosts_load_answers_once_they_have() {
        let loading = json!({"ok": false, "error": "plugins_loading"});
        let loaded = json!({"ok": true, "ui_panels": [{"plugin_id": "kit", "id": "main", "title": "Kit"}]});
        let mut asked = 0;
        let ask = || {
            asked += 1;
            let answers = if asked < 3 { vec![Ok(json!({"ok": true, "ui_panels": []})), Ok(loading.clone())] } else { vec![Ok(loaded.clone())] };
            async move { Some(answers) }
        };
        let contrib = loaded_contributions(ask, std::time::Duration::ZERO).await;
        assert_eq!(asked, 3);
        assert_eq!(pick_panel(&contrib, "kit"), json!({"plugin_id": "kit", "panel_id": "main", "title": "Kit"}));
        // No host running: nothing to wait for, the refusal.
        assert_eq!(pick_panel(&loaded_contributions(|| async { None }, std::time::Duration::ZERO).await, "kit"), json!({"error": "plugin 'kit' has no panel"}));
        // A stopped host ends the wait too.
        assert_eq!(loaded_contributions(|| async { Some(vec![Err("stopped".to_string())]) }, std::time::Duration::ZERO).await, json!({"ok": false, "error": "stopped"}));
    }
}
