//! The Store, plugin data, scope, team and live panel methods that need the plugin host's
//! own state (loaded plugins, scope claims, the spaces provider, the sync scheduler, live
//! groups). Each is the sidecar's `panel_method` op (`plugin_host/panel_methods.py`), sent to
//! the host that runs its plugin; its pushes come back as the host's event lines.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
    if method == "get_uefn_plugin_contributions" {
        return Ok((*contributions().await).clone());
    }
    let answer = match route {
        Route::Plugin => pool.for_plugin(&plugin_id).call("panel_method", fields, PANEL_LIMIT).await,
        Route::Shared => pool.shared.call("panel_method", fields, PANEL_LIMIT).await,
        Route::Every => Ok(merge_contributions(pool.broadcast("panel_method", fields, PANEL_LIMIT).await)),
    };
    if changes_plugins(method) {
        plugins_changed();
    }
    Ok(answer.unwrap_or_else(|error| json!({"ok": false, "error": error})))
}

/// A call after which the hosts' plugins (so their contributions) may differ: install,
/// update, remove, enable, disable, reload, and the AI plugin drafts' own ops.
fn changes_plugins(method: &str) -> bool {
    matches!(method, "duckyos_store_download" | "install_uefn_plugin_bytes" | "set_uefn_plugin_enabled" | "uninstall_uefn_plugin" | "reload_uefn_plugin" | "update_agent_plugin")
        || method.starts_with("ai_plugin_")
}

/// Plugin changes seen since start; with the hosts' start counts it stamps the kept answer.
static CHANGES: AtomicU64 = AtomicU64::new(0);
static KEPT: Kept = Kept::new();

/// The next [`contributions`] asks the hosts again.
pub fn plugins_changed() {
    CHANGES.fetch_add(1, Ordering::SeqCst);
}

/// A host's own push. `uefn_plugins_changed` from a host means its rows changed after the
/// call that started it returned (an enable or reload finishes register() on a worker), so
/// the kept answer goes too. Without this a window that re-read mid-reload kept a list with
/// the plugin missing (its header button gone) until the next install or toggle.
pub fn host_event(event: &Value) {
    if event["type"] == "uefn_plugins_changed" {
        plugins_changed();
    }
}

/// One merged `get_uefn_plugin_contributions` answer, kept while its stamp holds. A plugin's
/// panel text (its css and js) is in it, so each caller asking for its own copy filled the
/// backend with them.
pub struct Kept {
    held: Mutex<Option<(u64, Arc<Value>)>>,
    sized: std::sync::Once,
}

impl Default for Kept {
    fn default() -> Self {
        Self::new()
    }
}

impl Kept {
    pub const fn new() -> Kept {
        Kept { held: Mutex::new(None), sized: std::sync::Once::new() }
    }

    /// The kept answer when `stamp` still matches, else `ask`'s, merged. Kept only when it
    /// is ok and no host still loads; the bool is "a host still loads".
    // ponytail: two callers racing a stale stamp both ask; one lock across the ask if that shows up.
    pub async fn get<F, Fut>(&self, stamp: u64, ask: F) -> (Arc<Value>, bool)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Vec<Result<Value, String>>>,
    {
        if let Some((at, value)) = self.held.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if *at == stamp {
                return (Arc::clone(value), false);
            }
        }
        let answers = ask().await;
        let loading = answers.iter().any(|a| matches!(a, Ok(v) if v.get("error").and_then(Value::as_str) == Some("plugins_loading")));
        let merged = Arc::new(merge_contributions(answers));
        if !loading && merged.get("ok") == Some(&Value::Bool(true)) {
            self.sized.call_once(|| eprintln!("plugin contributions: {} bytes, kept until a plugin changes", merged.to_string().len()));
            *self.held.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, Arc::clone(&merged)));
        }
        (merged, loading)
    }
}

/// Every host's `get_uefn_plugin_contributions`, merged, asked once per plugin change or host
/// start; `{}` with no host. May be a host's `plugins_loading` (never kept): [`loaded`] waits.
pub async fn contributions() -> Arc<Value> {
    contributions_now().await.0
}

async fn contributions_now() -> (Arc<Value>, bool) {
    let Some(pool) = pool() else { return (Arc::new(json!({})), false) };
    let starts = std::iter::once(&pool.shared).chain(pool.own.values()).map(|host| host.starts.load(Ordering::SeqCst)).sum::<u64>();
    let stamp = starts.wrapping_add(CHANGES.load(Ordering::SeqCst));
    let asked = json!({"method": "get_uefn_plugin_contributions", "args": {}});
    KEPT.get(stamp, || pool.broadcast("panel_method", asked, std::time::Duration::from_secs(10))).await
}

/// [`contributions`] once no host answers `plugins_loading` (Python's lookup waits for the
/// load with no time limit too).
pub async fn loaded() -> Arc<Value> {
    loop {
        let (value, loading) = contributions_now().await;
        if !loading {
            return value;
        }
        tokio::time::sleep(LOAD_POLL).await;
    }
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
    pick_panel(&*loaded().await, item_id)
}

/// How often a lookup asks again while a host still loads its plugins.
const LOAD_POLL: std::time::Duration = std::time::Duration::from_millis(250);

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
    async fn contributions_are_asked_once_per_plugin_change() {
        let kept = Kept::new();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let ok = json!({"ok": true, "llm_providers": [{"id": "openai"}], "ui_panels": [{"css": "x".repeat(1000)}]});
        let ask = |answer: Value| {
            asked.fetch_add(1, Ordering::SeqCst);
            async move { vec![Ok(answer)] }
        };
        let mut first = None;
        for _ in 0..100 {
            let (value, loading) = kept.get(7, || ask(ok.clone())).await;
            assert!(!loading);
            assert_eq!(value["llm_providers"][0]["id"], "openai");
            let first = first.get_or_insert_with(|| Arc::clone(&value));
            assert!(Arc::ptr_eq(first, &value), "one copy, shared");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1, "100 calls, 1 broadcast");
        // A plugin change (or a host start) moves the stamp: the next call asks again.
        kept.get(8, || ask(ok.clone())).await;
        kept.get(8, || ask(ok.clone())).await;
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // A loading answer is handed back, never kept.
        let fresh = Kept::new();
        let loading_answer = json!({"ok": false, "error": "plugins_loading"});
        for _ in 0..2 {
            let (value, loading) = fresh.get(1, || ask(loading_answer.clone())).await;
            assert!(loading);
            assert_eq!(*value, loading_answer);
        }
        // Nor is a shared answer while an isolated host still loads.
        let (_, loading) = fresh.get(1, || async { vec![Ok(json!({"ok": true})), Ok(json!({"ok": false, "error": "plugins_loading"}))] }).await;
        assert!(loading);
        assert_eq!(asked.load(Ordering::SeqCst), 4);
        assert!(changes_plugins("set_uefn_plugin_enabled") && changes_plugins("ai_plugin_install") && !changes_plugins("plugin_cache_get"));
    }

    #[test]
    fn a_host_saying_its_plugins_changed_drops_the_kept_answer() {
        let before = CHANGES.load(Ordering::SeqCst);
        host_event(&json!({"type": "chat.turn"}));
        assert_eq!(CHANGES.load(Ordering::SeqCst), before);
        host_event(&json!({"type": "uefn_plugins_changed"}));
        assert!(CHANGES.load(Ordering::SeqCst) > before);
    }
}
