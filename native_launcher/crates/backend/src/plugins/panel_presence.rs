//! Which plugin panels are open and on screen (`plugin_host/panel_presence.py`): the window
//! reports each panel tab as it is shown, hidden or closed, into `workspace_state`, and
//! agents' tools read it back. Also a plugin's rebuildable folder on this PC.
//!
//! ponytail: `panel_note_once` (the once-per-chat note on a tool call) reads the host's
//! panel registry and stays in the sidecar; it reads the state this file writes.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::store::{kv, Store};

const TABLE: &str = "workspace_state";
const PREFIX: &str = "plugin_panel:";

fn key(plugin_id: &str) -> String {
    format!("{PREFIX}{plugin_id}")
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// `plugin:<plugin_id>:<panel_id>` (an editor tab id) -> (plugin_id, panel_id).
fn parse_tab(tab_id: &str) -> (String, String) {
    let parts: Vec<&str> = tab_id.split(':').collect();
    if parts.len() < 3 || parts[0] != "plugin" {
        return (String::new(), String::new());
    }
    (parts[1].trim().to_lowercase(), parts[2].split('~').next().unwrap_or("").trim().to_string())
}

/// The plugin a panel tab belongs to ('' for any other tab).
pub fn tab_plugin(tab_id: &str) -> String {
    parse_tab(tab_id).0
}

fn as_f64(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default()
}

/// The window says one plugin panel tab was shown, hidden or closed.
pub async fn note_panel(store: &Store, window_id: &str, tab_id: &str, visible: bool, open: bool) -> Result<(), String> {
    let (plugin_id, panel_id) = parse_tab(tab_id);
    if plugin_id.is_empty() || panel_id.is_empty() {
        return Ok(());
    }
    let doc = kv::get_doc(store, TABLE, key(&plugin_id)).await.map_err(|e| e.to_string())?.unwrap_or(Value::Null);
    let mut tabs: Map<String, Value> = doc["tabs"].as_object().cloned().unwrap_or_default();
    let mut closed = as_f64(&doc["closed"]);
    let slot = format!("{}|{tab_id}", if window_id.is_empty() { "main" } else { window_id });
    if open {
        tabs.insert(slot, json!({"panel": panel_id, "visible": visible, "at": now()}));
    } else if tabs.remove(&slot).is_some() {
        closed = now();
    }
    kv::set_doc(store, TABLE, key(&plugin_id), json!({"tabs": tabs, "closed": closed})).await.map_err(|e| e.to_string())
}

/// At app start: no panel of the run before is open (a crash may have left its rows). What the
/// window reported since `before`, this run's start, stays: it can come first. How many plugins
/// had old rows.
pub async fn forget_all(store: &Store, before: f64) -> Result<usize, String> {
    let rows = kv::list_docs(store, TABLE, PREFIX.to_string()).await.map_err(|e| e.to_string())?;
    let mut forgotten = 0;
    for (key, doc) in rows {
        let old = doc["tabs"].as_object().cloned().unwrap_or_default();
        let tabs: Map<String, Value> = old.iter().filter(|(_, row)| as_f64(&row["at"]) >= before).map(|(slot, row)| (slot.clone(), row.clone())).collect();
        let closed = Some(as_f64(&doc["closed"])).filter(|at| *at >= before).unwrap_or_default();
        if tabs.is_empty() && closed == 0.0 {
            kv::delete_doc(store, TABLE, key).await.map_err(|e| e.to_string())?;
        } else if tabs.len() < old.len() || closed != as_f64(&doc["closed"]) {
            kv::set_doc(store, TABLE, key, json!({"tabs": tabs, "closed": closed})).await.map_err(|e| e.to_string())?;
        } else {
            continue;
        }
        forgotten += 1;
    }
    Ok(forgotten)
}

/// `{open, visible, since, closed, panels}`: `since` is when the last panel tab changed
/// (0 = never opened), `closed` when a tab of it last closed (0 = none since app start).
pub async fn panel_state(store: &Store, plugin_id: &str) -> Value {
    let doc = kv::get_doc(store, TABLE, key(&plugin_id.trim().to_lowercase())).await.ok().flatten().unwrap_or(Value::Null);
    let rows: Vec<&Value> = doc["tabs"].as_object().map(|tabs| tabs.values().filter(|row| row.is_object()).collect()).unwrap_or_default();
    let mut panels: Vec<String> = rows.iter().filter_map(|row| row["panel"].as_str()).filter(|p| !p.is_empty()).map(str::to_string).collect();
    panels.sort();
    panels.dedup();
    json!({
        "open": !rows.is_empty(),
        "visible": rows.iter().any(|row| crate::store::pyjson::truthy(&row["visible"])),
        "since": rows.iter().map(|row| as_f64(&row["at"])).fold(0.0, f64::max),
        "closed": as_f64(&doc["closed"]),
        "panels": panels,
    })
}

/// Python's `re.sub(r"[^A-Za-z0-9_-]+", with, text)`.
fn local_name(text: &str, with: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            gap = false;
        } else if !gap {
            out.push_str(with);
            gap = true;
        }
    }
    out
}

/// `<AppData>/plugin_local/<plugin>/<name>`: a plugin's rebuildable files on this PC (made).
pub fn plugin_local_dir(data_dir: &Path, plugin_id: &str, name: &str) -> Result<PathBuf, String> {
    let pid = local_name(&plugin_id.trim().to_lowercase(), "");
    if pid.is_empty() {
        return Err("plugin id required".into());
    }
    let sub = local_name(name.trim(), "_").trim_matches('_').to_string();
    let mut folder = data_dir.join("plugin_local").join(pid);
    if !sub.is_empty() {
        folder = folder.join(sub);
    }
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    Ok(folder)
}

#[allow(clippy::disallowed_methods)] // sync: `probe` runs it in spawn_blocking
pub fn erase_plugin_local(data_dir: &Path, plugin_id: &str) {
    let pid = local_name(&plugin_id.trim().to_lowercase(), "");
    if !pid.is_empty() {
        let _ = std::fs::remove_dir_all(data_dir.join("plugin_local").join(pid));
    }
}

/// For the parity tests (`/__rs/plugins/panel_presence/{function}`).
pub async fn probe(store: &Store, data_dir: &Path, function: &str, body: &Value) -> Value {
    let text = |name: &str| body[name].as_str().unwrap_or("").to_string();
    let answer: Result<Value, String> = match function {
        "tab_plugin" => Ok(json!(tab_plugin(&text("tab_id")))),
        "note_panel" => {
            let open = body["open"] != Value::Bool(false);
            note_panel(store, &text("window_id"), &text("tab_id"), body["visible"] == Value::Bool(true), open).await.map(|()| Value::Null)
        }
        "forget_all" => forget_all(store, f64::INFINITY).await.map(|n| json!(n)),
        "panel_state" => Ok(panel_state(store, &text("plugin_id")).await),
        "plugin_local_dir" => plugin_local_dir(data_dir, &text("plugin_id"), &text("name")).map(|p| json!(p.to_string_lossy())),
        "erase_plugin_local" => {
            let (dir, id) = (data_dir.to_path_buf(), text("plugin_id"));
            let _ = tokio::task::spawn_blocking(move || erase_plugin_local(&dir, &id)).await;
            Ok(Value::Null)
        }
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

    #[test]
    fn tab_ids_parse_as_python() {
        assert_eq!(parse_tab("plugin:Forge:main~2"), ("forge".into(), "main".into()));
        assert_eq!(parse_tab("plugin:forge"), (String::new(), String::new()));
        assert_eq!(tab_plugin("chat:abc:def"), "");
    }

    #[tokio::test]
    async fn a_start_forgets_the_last_runs_panels_and_keeps_one_opened_in_this_run() {
        let dir = std::env::temp_dir().join(format!("pp-forget-{}", crate::api::uuid4()));
        let repos = crate::store::http::Repos::new(dir.clone());
        let store = repos.store().await.unwrap();
        let old = json!({"tabs": {"main|plugin:forge:main": {"panel": "main", "visible": true, "at": 100.0}}, "closed": 50.0});
        kv::set_doc(store, TABLE, key("forge"), old.clone()).await.unwrap();
        kv::set_doc(store, TABLE, key("vim"), old).await.unwrap();
        // The window shows a panel of this run before the start got here.
        note_panel(store, "main", "plugin:forge:tools", true, true).await.unwrap();
        assert_eq!(forget_all(store, 200.0).await, Ok(2));
        let forge = panel_state(store, "forge").await;
        assert_eq!((forge["open"].clone(), forge["panels"].clone(), forge["closed"].clone()), (json!(true), json!(["tools"]), json!(0.0)));
        assert_eq!(panel_state(store, "vim").await["open"], false);
        assert_eq!(forget_all(store, 200.0).await, Ok(0), "nothing old is left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_names_strip_like_the_regex() {
        assert_eq!(local_name("my plugin!!", ""), "myplugin");
        assert_eq!(local_name(" cache / v2 ", "_").trim_matches('_'), "cache_v2");
        let dir = std::env::temp_dir().join(format!("pp-{}", crate::api::uuid4()));
        assert_eq!(plugin_local_dir(&dir, "  ", "x"), Err("plugin id required".into()));
        let made = plugin_local_dir(&dir, "Forge", "thumbs").unwrap();
        assert!(made.ends_with("plugin_local/forge/thumbs") && made.is_dir());
        erase_plugin_local(&dir, "forge");
        assert!(!dir.join("plugin_local/forge").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
