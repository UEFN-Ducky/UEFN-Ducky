//! What a window keeps between runs (`panel_api_window.py` with `workspace_dock.py` and
//! `editor_workspace.py`): the side rails, the header buttons, each project's editor tabs,
//! and the editor's per-tab state. Docs in ducky.db's `workspace_state` table, as Python's.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::project_paths::project_slug;
use crate::api::settings::{self, failed};
use crate::api::Api;
use crate::store::kv;
use crate::store::pyjson::{pystr, truthy};
use crate::verse_editor::agent_sync;

/// The Sandbox tab's local method table (S8); every name in it is on the deny list below.
pub use crate::sandbox::panel as sandbox_panel;

type Fields = Map<String, Value>;
const TABLE: &str = "workspace_state";
const RAILS_KEY: &str = "_rails";
const VERSION: i64 = 1;

/// `_coerce_mapping(value, label=...)`.
fn mapping(value: Option<&Value>, label: &str) -> Result<Fields, String> {
    match value {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(Map::new()),
        Some(Value::String(text)) => match serde_json::from_str(text.trim()) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(format!("{label} must be a JSON object")),
            Err(err) => Err(err.to_string()),
        },
        Some(_) => Err(format!("{label} must be an object")),
    }
}

/// `(window_id or "main").strip() or "main"`.
fn window_key(value: Option<&Value>) -> String {
    let raw = value.filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "main".into());
    let key = raw.trim();
    if key.is_empty() { "main".into() } else { key.into() }
}

async fn load_window(api: &Api, key: &str) -> Result<Option<Fields>, String> {
    let store = api.repos.store().await.map_err(failed)?;
    let doc = kv::get_doc(store, TABLE, format!("dock:{key}")).await.map_err(failed)?;
    Ok(match doc {
        Some(Value::Object(doc)) => Some(doc),
        _ => None,
    })
}

async fn save_window(api: &Api, key: &str, mut snapshot: Fields) -> Result<(), String> {
    if key == RAILS_KEY {
        // Each Appearance switch sends only its own side: merged into the kept one.
        let mut kept = load_window(api, key).await?.unwrap_or_default();
        kept.append(&mut snapshot);
        snapshot = kept;
    }
    let store = api.repos.store().await.map_err(failed)?;
    kv::set_doc(store, TABLE, format!("dock:{key}"), snapshot.into()).await.map_err(failed)
}

/// Left/right rail layout (sides, widths, splits) of one window.
pub async fn get_workspace_dock(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(load_window(&api, &window_key(args.get("window_id"))).await?.unwrap_or_default().into())
}

pub async fn save_workspace_dock(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let data = mapping(args.get("payload"), "workspace dock")?;
    let key = window_key(data.get("window_id"));
    let snapshot = match data.get("snapshot") {
        Some(Value::Object(snapshot)) => snapshot.clone(),
        _ => data.iter().filter(|(k, _)| *k != "window_id").map(|(k, v)| (k.clone(), v.clone())).collect(),
    };
    if !snapshot.is_empty() {
        save_window(&api, &key, snapshot).await?;
    }
    Ok(Value::Null)
}

/// Which header buttons are hidden (for every window).
pub async fn get_header_visibility(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(load_window(&api, "_header").await?.unwrap_or_default().into())
}

pub async fn save_header_visibility(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let data = mapping(args.get("payload"), "header visibility")?;
    let ids = |key: &str| -> Vec<Value> {
        let Some(Value::Array(raw)) = data.get(key) else { return Vec::new() };
        raw.iter().map(pystr).filter(|id| !id.trim().is_empty()).map(Value::from).collect()
    };
    // applied: default-hidden buttons already hidden once, so turning one back on sticks.
    let snapshot = json!({"hidden": ids("hidden"), "applied": ids("applied")});
    save_window(&api, "_header", snapshot.as_object().cloned().unwrap_or_default()).await?;
    Ok(Value::Null)
}

/// What a Remote View viewer may not call (`sorted(REMOTE_DENY | OFF_PC_DENY)`), plus the
/// sandbox dashboard's methods: every one of them is this PC's alone.
pub async fn remote_deny_methods(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(remote_denied_names().into())
}

fn remote_denied_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = REMOTE_DENY_METHODS.iter().copied().chain(sandbox_panel::names()).collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// `duckyos_account.REMOTE_DENY | OFF_PC_DENY`, sorted. `test_panel_rest_workspace` holds
/// it against Python's sets.
const REMOTE_DENY_METHODS: &[&str] = &[
    "add_gateway_account", "adopt_tab_into_this_focus_window", "appdata_clear", "appdata_delete",
    "appdata_delete_project", "appdata_open", "apply_auto_update_now", "begin_native_window_move",
    "begin_native_window_resize", "browser_clear_browsing_data", "browser_pane_close", "browser_pane_command",
    "browser_pane_hide_all", "browser_pane_list", "browser_pane_logins", "browser_pane_navigate", "browser_pane_open",
    "browser_pane_set_bounds", "browser_pane_snapshot", "browser_pane_state", "browser_site_ask", "browser_site_remove",
    "browser_sites_list", "capture_list_shield",
    "chat_tool_view", "copy_text", "crash_report_send", "ducky_health_snapshot", "ducky_link_call", "ducky_link_list",
    "ducky_link_open", "ducky_link_rtc_connect", "ducky_self_care_run", "ducky_sync_copy", "ducky_sync_forget",
    "ducky_sync_list", "ducky_sync_now", "get_editor_state", "get_mcp_config", "get_verse_lsp_status", "get_window_bounds",
    "hide_window", "import_external_entries", "import_sound_file", "inspect_project_folder", "is_window_maximized",
    "launch_uninstall", "minimize_window", "move_to_linux", "native_capture_start",
    "native_capture_stop", "native_menu_pick", "open_devtools", "open_focus_window", "open_focus_window_at_point",
    "open_focus_window_group", "pick_project_path", "prepare_focus_window", "queue_file_pick", "raise_focus_window", "reload_uefn_plugin",
    "remote_device_remove", "remote_devices_list", "remote_pair_decide", "report_update_ui", "rtc_event",
    "rtc_reply", "rtc_signal", "sandbox_apps", "sandbox_call", "sandbox_delete", "sandbox_open_folder",
    "sandbox_relaunch", "sandbox_status", "sandbox_stop_program", "set_agent_allow_everything",
    "set_agent_permission_mode", "set_gateway_account", "set_gateway_account_key", "set_mcp_config",
    "set_uefn_plugin_allowed_models", "set_uefn_plugin_secret", "set_window_bounds", "snip_screen",
    "start_verse_lsp", "stop_verse_lsp", "store_action", "test_key", "test_uefn_plugin_secret", "toggle_maximize",
    "uses_native_window_chrome", "voice_open_windows_settings", "voice_win_stt_cancel", "voice_win_stt_poll",
    "voice_win_stt_prewarm", "voice_win_stt_start", "voice_win_stt_stop", "window_box", "window_input",
];

/// The editor's state of one tab (cursor, selection), for the agents' edits to land on.
pub async fn report_editor_state(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let path = args.get("relative_path").map(pystr).unwrap_or_default();
    agent_sync::report_state(&path, args.get("state").unwrap_or(&Value::Null));
    Ok(Value::Null)
}

/// The tab's last reported state, for the plugin host's `plugin_api.get_state` (the Vim
/// plugin's agent tool); null when no editor reported one.
pub async fn get_editor_state(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let path = args.get("relative_path").map(pystr).unwrap_or_default();
    Ok(agent_sync::get_state(&path).unwrap_or(Value::Null))
}

// ------------------------------------------------------------------ editor tabs per project

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn default_layout(tab_ids: &[String]) -> Value {
    let gid = "grp-default";
    json!({
        "root": {"type": "group", "groupId": gid},
        "groups": {gid: {"id": gid, "tabIds": tab_ids, "activeTabId": tab_ids.last()}},
        "focusedGroupId": gid,
    })
}

fn empty_snapshot() -> Value {
    json!({"version": VERSION, "openTabs": [], "layout": default_layout(&[]), "focusWindows": []})
}

fn normalize_tab(tab: &Value) -> Option<Value> {
    let kind = tab.get("kind")?.as_str().filter(|k| *k == "chat" || *k == "file")?;
    let id = nonblank(tab.get("id")?)?.trim();
    let name = nonblank(tab.get("name")?)?.trim();
    let mut out = json!({"id": id, "kind": kind, "name": name});
    if kind == "chat" {
        out["chatId"] = nonblank(tab.get("chatId")?)?.trim().into();
        if let Some(ducky) = tab.get("duckyStyle").and_then(nonblank) {
            out["duckyStyle"] = ducky.trim().into();
        }
    } else {
        out["path"] = nonblank(tab.get("path")?)?.replace('\\', "/").trim().into();
    }
    Some(out)
}

fn tab_from_id_and_title(tab_id: &str, title: &str) -> Option<Value> {
    let tid = tab_id.trim();
    let fallback = tid.split_once(':').map_or(tid, |(_, rest)| rest);
    let name = if title.is_empty() { fallback } else { title }.trim();
    let name = if name.is_empty() { tid } else { name };
    if let Some(chat) = tid.strip_prefix("chat:") {
        let chat = chat.trim();
        return (!chat.is_empty()).then(|| json!({"id": tid, "kind": "chat", "name": name, "chatId": chat}));
    }
    if let Some(path) = tid.strip_prefix("file:") {
        let path = path.replace('\\', "/");
        let path = path.trim();
        return (!path.is_empty()).then(|| json!({"id": tid, "kind": "file", "name": name, "path": path}));
    }
    None
}

fn normalize_layout(raw: &Value, tab_ids: &HashSet<String>) -> Value {
    let sorted = || {
        let mut ids: Vec<String> = tab_ids.iter().cloned().collect();
        ids.sort();
        default_layout(&ids)
    };
    let (Some(Value::Object(groups_raw)), Some(root)) = (raw.get("groups"), raw.get("root").filter(|r| r.is_object())) else {
        return sorted();
    };
    let mut groups = Map::new();
    for (gid, group) in groups_raw {
        let Some(Value::Array(ids)) = group.get("tabIds") else { continue };
        let filtered: Vec<String> = ids.iter().filter_map(Value::as_str).filter(|id| tab_ids.contains(*id)).map(String::from).collect();
        let active = group.get("activeTabId").and_then(Value::as_str).filter(|a| filtered.iter().any(|id| id == a));
        let active = active.map(String::from).or_else(|| filtered.last().cloned());
        groups.insert(gid.clone(), json!({"id": gid, "tabIds": filtered, "activeTabId": active}));
    }
    let Some(first) = groups.keys().next().cloned() else { return sorted() };
    let focused = raw.get("focusedGroupId").and_then(Value::as_str).filter(|f| groups.contains_key(*f)).map(String::from).unwrap_or(first);
    json!({"root": root, "groups": groups, "focusedGroupId": focused})
}

fn tab_id(tab: &Value) -> String {
    pystr(&tab["id"])
}

fn normalize_focus_windows(raw: Option<&Value>, open_tabs: &[Value]) -> Vec<Value> {
    let Some(Value::Array(raw)) = raw else { return Vec::new() };
    let tab_ids: HashSet<String> = open_tabs.iter().map(tab_id).collect();
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for item in raw {
        let Some(Value::Array(ids_raw)) = item.get("tabIds") else { continue };
        let ids: Vec<String> = ids_raw
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty() && (tab_ids.contains(*t) || t.starts_with("terminal:")))
            .map(String::from)
            .collect();
        if ids.is_empty() {
            continue;
        }
        let mut titles = Map::new();
        if let Some(Value::Object(raw_titles)) = item.get("titles") {
            for (k, v) in raw_titles {
                if let Some(v) = nonblank(v).filter(|_| ids.contains(k)) {
                    titles.insert(k.clone(), v.trim().into());
                }
            }
        }
        let birth = item.get("birthTabId").and_then(Value::as_str).map(str::trim).filter(|b| ids.iter().any(|id| id == b));
        let birth = birth.map(String::from).unwrap_or_else(|| ids[0].clone());
        if !seen.insert(birth.clone()) {
            continue;
        }
        let mut entry = json!({"birthTabId": birth, "tabIds": ids, "titles": titles});
        if let Some(layout) = item.get("layout").filter(|l| l.is_object()) {
            entry["layout"] = normalize_layout(layout, &ids.iter().cloned().collect());
        }
        out.push(entry);
    }
    out
}

fn normalize_snapshot(data: &Value) -> Value {
    let mut open_tabs: Vec<Value> = data.get("openTabs").and_then(Value::as_array).into_iter().flatten().filter_map(normalize_tab).collect();
    let mut tab_ids: Vec<String> = open_tabs.iter().map(tab_id).collect();
    // Tabs a focus window holds that the main list lost: made back from their ids.
    for item in data.get("focusWindows").and_then(Value::as_array).into_iter().flatten() {
        let titles = item.get("titles").filter(|t| t.is_object());
        let Some(Value::Array(ids)) = item.get("tabIds") else { continue };
        for tid in ids.iter().filter_map(Value::as_str).map(str::trim) {
            if tid.is_empty() || tab_ids.iter().any(|t| t == tid) {
                continue;
            }
            let title = titles.and_then(|t| t.get(tid)).and_then(Value::as_str).unwrap_or("");
            if let Some(tab) = tab_from_id_and_title(tid, title) {
                open_tabs.push(tab);
                tab_ids.push(tid.into());
            }
        }
    }
    let mut focused_ids: Vec<String> = Vec::new();
    for tid in data.get("focusedTabIds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::trim) {
        if !tid.is_empty() && tab_ids.iter().any(|t| t == tid) && !focused_ids.iter().any(|f| f == tid) {
            focused_ids.push(tid.into());
        }
    }
    let mut focus_windows = normalize_focus_windows(data.get("focusWindows"), &open_tabs);
    if focus_windows.is_empty() && !focused_ids.is_empty() {
        let name = |tid: &str| open_tabs.iter().find(|t| tab_id(t) == tid).map(|t| t["name"].clone()).unwrap_or("".into());
        focus_windows = focused_ids.iter().map(|tid| json!({"birthTabId": tid, "tabIds": [tid], "titles": {tid.as_str(): name(tid)}})).collect();
    }
    let in_focus: HashSet<String> = focus_windows.iter().flat_map(|fw| fw["tabIds"].as_array().cloned().unwrap_or_default()).map(|t| pystr(&t)).collect();
    let main: HashSet<String> = tab_ids.into_iter().filter(|t| !in_focus.contains(t)).collect();
    let main_tabs: Vec<Value> = open_tabs.into_iter().filter(|t| main.contains(&tab_id(t))).collect();
    let layout = normalize_layout(data.get("layout").unwrap_or(&Value::Null), &main);
    json!({"version": VERSION, "openTabs": main_tabs, "layout": layout, "focusWindows": focus_windows})
}

async fn project_root(api: &Api) -> Result<String, String> {
    Ok(pystr(settings::load(api).await?.get("uefn_project_root")))
}

/// The open tabs, splits and focus windows of one project (the selected one by default).
pub async fn get_editor_workspace(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mut slug = args.get("slug").map(pystr).unwrap_or_default().trim().to_string();
    if slug.is_empty() {
        let root = project_root(&api).await?;
        if root.trim().is_empty() {
            return Ok(empty_snapshot());
        }
        slug = project_slug(&root);
    }
    let store = api.repos.store().await.map_err(failed)?;
    Ok(match kv::get_doc(store, TABLE, format!("editor:{slug}")).await.map_err(failed)? {
        Some(doc) if doc.is_object() => normalize_snapshot(&doc),
        _ => empty_snapshot(),
    })
}

/// Save the tabs, then tell every other page (the PC window, a phone) to reload them.
/// The live focus windows (`port_window::focus`) replace the page's, as `_merge_live_focus_windows`.
pub async fn save_editor_workspace(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mut data = match args.get("payload") {
        Some(Value::Object(data)) => data.clone(),
        _ => Map::new(),
    };
    let origin = data.shift_remove("origin").filter(truthy).map(|o| pystr(&o)).unwrap_or_default();
    let slug = project_slug(&project_root(&api).await?);
    if slug != "_no_project" {
        let live = crate::port_window::focus::export_snapshot();
        let none_live = live.is_empty();
        if !none_live {
            data.insert("focusWindows".into(), live.into());
        }
        let mut snapshot = normalize_snapshot(&Value::Object(data));
        if none_live {
            snapshot["focusWindows"] = json!([]);
        }
        let store = api.repos.store().await.map_err(failed)?;
        kv::set_doc(store, TABLE, format!("editor:{slug}"), snapshot).await.map_err(failed)?;
    }
    if !origin.is_empty() {
        api.publish(vec![json!({"type": "editor_workspace_changed", "origin": origin})]);
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_viewer_is_denied_every_sandbox_dashboard_method() {
        let denied = remote_denied_names();
        for name in sandbox_panel::names().chain(["sandbox_call", "sandbox_status", "start_verse_lsp"]) {
            assert!(denied.contains(&name), "{name} is reachable by a remote viewer");
        }
        assert!(denied.windows(2).all(|pair| pair[0] < pair[1]), "the deny list is not sorted and unique");
        assert!(!denied.contains(&"get_workspace_dock"));
    }

    #[tokio::test]
    async fn a_reported_editor_state_comes_back_and_an_unknown_tab_has_none() {
        let api = Api::new(Arc::new(crate::store::http::Repos::new(std::env::temp_dir())), std::collections::HashMap::new());
        let path = format!("Content/Vim-{}.verse", crate::api::uuid4());
        let state = json!({"line": 3, "column": 7, "vimMode": "insert"});
        let report = Fields::from_iter([("relative_path".to_string(), json!(path)), ("state".to_string(), state.clone())]);
        report_editor_state(Arc::clone(&api), report).await.unwrap();
        // The path as another caller spells it: case and slashes don't matter.
        let asked = Fields::from_iter([("relative_path".to_string(), json!(path.to_lowercase().replace('/', "\\")))]);
        assert_eq!(get_editor_state(Arc::clone(&api), asked).await.unwrap(), state);
        let unknown = Fields::from_iter([("relative_path".to_string(), json!("Content/never-open.verse"))]);
        assert_eq!(get_editor_state(Arc::clone(&api), unknown).await.unwrap(), Value::Null);
        assert_eq!(get_editor_state(api, Fields::new()).await.unwrap(), Value::Null);
        assert_eq!(crate::api::methods()["get_editor_state"].reach, crate::api::Reach::ThisPc);
    }

    #[test]
    fn only_this_pcs_window_lets_agents_use_a_site_or_reads_the_logins() {
        let denied = remote_denied_names();
        for name in ["browser_pane_logins", "browser_site_ask", "browser_site_remove", "browser_sites_list"] {
            assert!(denied.contains(&name), "{name} is reachable by a remote viewer");
        }
        for (name, method) in crate::api::browser_sites::methods() {
            assert_eq!(method.reach, crate::api::Reach::Window, "{name}");
            assert!(denied.contains(&name), "{name} is reachable by a remote viewer");
        }
    }

    #[test]
    fn keys_exports_and_approval_switches_stay_on_this_pc() {
        let methods = crate::api::methods();
        let denied = remote_denied_names();
        let deletes_and_reads = ["store_action", "appdata_clear", "appdata_delete", "appdata_delete_project", "launch_uninstall", "crash_report_send", "import_sound_file", "import_external_entries"];
        for name in ["move_to_linux", "set_agent_allow_everything", "set_agent_permission_mode", "add_gateway_account", "set_gateway_account", "set_gateway_account_key"].into_iter().chain(deletes_and_reads) {
            assert_eq!(methods[name].reach, crate::api::Reach::ThisPc, "{name}");
            assert!(denied.contains(&name), "{name}: the remote page still shows it");
        }
    }
}
