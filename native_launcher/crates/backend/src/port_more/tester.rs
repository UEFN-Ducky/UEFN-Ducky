//! The Tester dock (`panel_api_project.py` `tester_*`): the device outliner, the offline
//! simulator, the Verse harness and its results, and a Tester chat. Each needs the Store
//! UEFN plugin switched on, as in Python.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use serde_json::{json, Map, Value};

use super::{flag, plugin_on, project_root, text, Fields, Out};
use crate::api::project_paths::project_root_path;
use crate::api::Api;
use crate::bridge::listener::{listener, REQUEST_TIMEOUT_S};
use crate::store::pyjson::{int, pystr, truthy};
use crate::tools::tester::device_sim::simulate_device_event;
use crate::tools::tester::harness::{list_harness_tests, parse_test_results, HARNESS_REL, SCAFFOLD_TEMPLATE};
use crate::tools::tester::live::list_tester_devices;
use crate::workflows::services::method;

const PLUGIN_OFF: &str = "UEFN plugin is disabled — enable it in Settings → Store";
const NO_ROOT: &str = "No UEFN project root configured";
const SIM_EVENT: &str = "InteractedWithEvent";

/// `_require_tester_plugin`, with `extra` added to the refusal.
async fn blocked(api: &Api, extra: Value) -> Option<Value> {
    if plugin_on(api, "uefn").await {
        return None;
    }
    let mut out = json!({"ok": false, "error": PLUGIN_OFF});
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        out[key] = value;
    }
    Some(out)
}

/// `_tester_project_root`: the selected project's folder.
async fn root(api: &Api) -> String {
    let raw = project_root(api).await;
    if raw.is_empty() {
        return raw;
    }
    project_root_path(&raw).map(|p| p.to_string_lossy().into_owned()).unwrap_or(raw)
}

async fn devices(api: &Api) -> Value {
    list_tester_devices(&json!({}), &root(api).await, &Map::new()).await
}

pub(super) async fn tester_list_devices(api: Arc<Api>, _args: Fields) -> Out {
    if let Some(off) = blocked(&api, json!({})).await {
        return Ok(off);
    }
    Ok(devices(&api).await)
}

pub(super) async fn tester_list_tests(api: Arc<Api>, _args: Fields) -> Out {
    if let Some(off) = blocked(&api, json!({"tests": []})).await {
        return Ok(off);
    }
    let root = root(&api).await;
    if root.is_empty() {
        return Ok(json!({"ok": false, "error": NO_ROOT, "tests": []}));
    }
    let tests = tokio::task::spawn_blocking(move || list_harness_tests(&root)).await.map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "count": tests.len(), "tests": tests}))
}

fn nodes(snapshot: &Value) -> bool {
    snapshot["nodes"].as_array().is_some_and(|n| !n.is_empty())
}

fn online(snapshot: &Value) -> bool {
    ["uefn_online", "epic_mcp_online", "listener_online"].iter().any(|k| truthy(&snapshot[*k]))
}

/// `tester_simulate`: the given snapshot (no listener hop), else the device list's.
pub(super) async fn tester_simulate(api: Arc<Api>, args: Fields) -> Out {
    let none = json!({"trace": [], "effects": []});
    if let Some(off) = blocked(&api, none).await {
        return Ok(off);
    }
    let raw = text(&args, "snapshot_json").trim().to_string();
    let mut snapshot = None;
    let (mut listener_online, mut uefn_online) = (false, false);
    if !raw.is_empty() {
        match serde_json::from_str::<Value>(&raw) {
            Ok(parsed) if parsed.is_object() => {
                listener_online = truthy(&parsed["listener_online"]);
                uefn_online = online(&parsed);
                snapshot = Some(parsed);
            }
            Ok(_) => {}
            Err(e) => return Ok(json!({"ok": false, "error": format!("invalid snapshot_json: {e}"), "trace": [], "effects": []})),
        }
    }
    let mut snapshot = match snapshot {
        Some(snapshot) => snapshot,
        None => {
            let listed = devices(&api).await;
            let mut snap = if truthy(&listed["live"]) { listed["live"].clone() } else { json!({"nodes": [], "edges": []}) };
            if !nodes(&snap) {
                if truthy(&listed["workspace"]) {
                    snap = listed["workspace"].clone();
                }
            }
            listener_online = truthy(&listed["listener_online"]);
            uefn_online = online(&listed);
            snap
        }
    };
    // The page may send {live, workspace} or a flat {nodes, edges}.
    let has = |key: &str, s: &Value| s.get(key).is_some_and(|v| !v.is_null());
    if !nodes(&snapshot) && (has("live", &snapshot) || has("workspace", &snapshot)) {
        let live = snapshot["live"].as_object().map(|o| Value::Object(o.clone()));
        let workspace = snapshot["workspace"].as_object().map(|o| Value::Object(o.clone()));
        let live_on = live.as_ref().is_some_and(truthy);
        listener_online = truthy(&snapshot["listener_online"]) || live_on;
        uefn_online = truthy(&snapshot["uefn_online"]) || truthy(&snapshot["epic_mcp_online"]) || listener_online || live_on;
        snapshot = match live {
            Some(live) if nodes(&live) => live,
            _ => workspace.filter(truthy).unwrap_or_else(|| json!({"nodes": [], "edges": []})),
        };
    }
    let event = args.get("event").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| SIM_EVENT.into());
    let mut result = simulate_device_event(&snapshot, &text(&args, "device"), &event, 12);
    result["listener_online"] = json!(listener_online);
    result["uefn_online"] = json!(uefn_online);
    Ok(result)
}

/// `tester_scaffold`: the Verse/DuckyTests harness file in the project.
#[allow(clippy::disallowed_methods)] // run by spawn_blocking
pub(super) async fn tester_scaffold(api: Arc<Api>, args: Fields) -> Out {
    if let Some(off) = blocked(&api, json!({})).await {
        return Ok(off);
    }
    let root = root(&api).await;
    if root.is_empty() {
        return Ok(json!({"ok": false, "error": NO_ROOT}));
    }
    let overwrite = flag(&args, "overwrite");
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&root).join(HARNESS_REL);
        if path.is_file() && !overwrite {
            return Ok(json!({"ok": true, "path": HARNESS_REL, "created": false, "note": "already exists — pass overwrite to replace"}));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, SCAFFOLD_TEMPLATE).map_err(|e| e.to_string())?;
        Ok(json!({"ok": true, "path": HARNESS_REL, "created": true}))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `tester_run_tests`: build and push the Verse, then maybe start a play session.
pub(super) async fn tester_run_tests(api: Arc<Api>, args: Fields) -> Out {
    if let Some(off) = blocked(&api, json!({})).await {
        return Ok(off);
    }
    let compile = method(&api, "compile_verse_project", json!({})).await?;
    let push = method(&api, "push_verse_changes", json!({"verse_only": true})).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    let session = if flag(&args, "start_session") {
        match listener().send("", "play_in_editor", &json!({}), REQUEST_TIMEOUT_S).await {
            Ok(mut session) => {
                session["started"] = json!(true);
                session
            }
            Err(e) => json!({"started": false, "error": e.message()}),
        }
    } else {
        json!({"started": false})
    };
    Ok(json!({"ok": true, "compile": compile, "push": push, "session": session}))
}

/// `tester_results`: the `[DUCKY-TEST]` lines of the editor log.
pub(super) async fn tester_results(api: Arc<Api>, args: Fields) -> Out {
    if let Some(off) = blocked(&api, json!({"results": []})).await {
        return Ok(off);
    }
    let or = |name: &str, default: i64| args.get(name).filter(|v| truthy(v)).map(int).unwrap_or(default);
    let params = json!({"last_n": or("last_n", 500), "since_offset": or("since_offset", 0), "regex": r"\[DUCKY-TEST\]"});
    let log = match listener().send("", "get_editor_log", &params, REQUEST_TIMEOUT_S).await {
        Ok(log) => log,
        Err(e) => return Ok(json!({"ok": false, "error": e.message(), "results": []})),
    };
    let lines: Vec<String> = log["lines"].as_array().into_iter().flatten().map(pystr).collect();
    let mut parsed = parse_test_results(&lines);
    parsed["log_offset"] = log.get("offset").cloned().unwrap_or(Value::Null);
    parsed["log_file"] = log.get("file").cloned().unwrap_or(Value::Null);
    if truthy(&log["error"]) {
        parsed["log_error"] = log["error"].clone();
    }
    Ok(parsed)
}

/// The shipped Tester ducky (`list_bundled_agent_profile_templates`, id `tester`).
static TESTER: LazyLock<Value> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../ducky_app/frontend/bundled_agent_profiles.json")).unwrap_or_default();
    file["profiles"].as_array().into_iter().flatten().find(|p| p["id"] == "tester").cloned().unwrap_or_else(|| json!({}))
});

/// `tester_create_chat`: a Tester chat and the prompt the dock sends it.
pub(super) async fn tester_create_chat(api: Arc<Api>, args: Fields) -> Out {
    if let Some(off) = blocked(&api, json!({})).await {
        return Ok(off);
    }
    let profile = &*TESTER;
    let field = |key: &str, default: &str| profile.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| default.to_string());
    let list = |key: &str| profile[key].as_array().cloned().unwrap_or_default();
    let label = text(&args, "device_label").trim().to_string();
    let title = if label.is_empty() { "Tester".to_string() } else { format!("Test {label}") };
    let prompt = if label.is_empty() {
        "Audit the level device graph, simulate key interaction chains, and scaffold/run Verse harness tests for leveling and movement.".to_string()
    } else {
        format!(
            "Create and run tests for device `{label}`. Start with tester_list_devices (live graph + audit in one call), then simulate_device_event, then verse_test_scaffold / verse_test_run as needed."
        )
    };
    let style = field("ducky_style", "hacker");
    let config = json!({
        "title": title,
        "ducky_name": field("name", "Tester"),
        "ducky_personality": field("ducky_personality", ""),
        "ducky_style": style,
        "disabled_packs": list("disabled_packs"),
        "disabled_tool_ids": list("disabled_tool_ids"),
    });
    let conv = method(&api, "create_conversation", json!({"folder_id": "", "ducky_style": style, "file_path": null, "config": config})).await?;
    Ok(json!({"ok": true, "conversation": conv, "prompt": prompt, "device": label}))
}
