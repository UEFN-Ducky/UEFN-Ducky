//! The workflow node catalog (`backend/automations/catalog.py`): the builtin nodes, then
//! what enabled plugins contribute (`automations_triggers`, `automations_nodes`).
//!
//! `builtin_nodes.json` is Python's `BUILTIN_NODES + DATA_NODES + LIBRARY`, dumped as is;
//! the parity test `test_workflow_store.py::test_builtin_catalog_is_pythons` fails the day
//! the two differ.
//! Plugin contributions come from the plugin hosts (`get_uefn_plugin_contributions` of
//! every host, merged); their icons and live dropdowns (`options_from`) stay the hosts'.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use serde_json::{json, Map, Value};

use super::graph::{clean_pins, stripped, text};
use crate::api::settings::load;
use crate::api::Api;
use crate::store::pyjson::truthy;

type Doc = Map<String, Value>;

pub static BUILTIN: LazyLock<Vec<Value>> = LazyLock::new(|| serde_json::from_str(include_str!("builtin_nodes.json")).unwrap_or_default());

/// What the enabled plugins add: `get_ui_contributions()` and `get_enabled_plugin_ids()`.
#[derive(Default, Clone)]
pub struct Plugins {
    pub contrib: Arc<Value>,
    pub enabled: HashSet<String>,
}

/// The plugins turned on here (`get_enabled_plugin_ids`): `settings.enabled_uefn_plugins`, or
/// on a PC that never saved the list every installed plugin that doesn't say
/// `default_enabled: false` (the ones Setup installed, before anyone opened Plugins).
pub async fn plugins(api: &Api) -> Plugins {
    let setting = load(api).await.ok().map(|settings| settings.get("enabled_uefn_plugins").clone()).filter(|v| !v.is_null());
    let data_dir = api.repos.data_dir().to_path_buf();
    let enabled = tokio::task::spawn_blocking(move || enabled_here(&data_dir, setting.as_ref())).await.unwrap_or_default();
    Plugins { contrib: contributions().await, enabled }
}

/// Blocking (it may read each installed plugin's manifest).
fn enabled_here(data_dir: &std::path::Path, setting: Option<&Value>) -> HashSet<String> {
    crate::skills::discovery::enabled_plugins(data_dir, setting)
}

/// Every plugin host's contributions, merged (`{}` while no host runs or answers).
async fn contributions() -> Arc<Value> {
    let merged = crate::plugins::panel_methods::contributions().await;
    if merged.get("ok") == Some(&Value::Bool(true)) { merged } else { Arc::new(json!({})) }
}

fn rows<'a>(contrib: &'a Value, key: &str) -> &'a [Value] {
    contrib.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// `_fields`: a plugin node's settings.
pub fn fields(raw: Option<&Value>) -> Value {
    let mut out = Vec::new();
    for f in raw.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        let fid = stripped(f.get("id"));
        if fid.is_empty() {
            continue;
        }
        let or = |key: &str, fallback: &str| Some(text(f.get(key))).filter(|t| !t.is_empty()).unwrap_or_else(|| fallback.to_string());
        let mut row = Doc::new();
        row.insert("id".into(), json!(fid));
        row.insert("label".into(), json!(or("label", &fid)));
        let kind = or("type", "string");
        row.insert("type".into(), json!(kind));
        for key in ["provider", "accept"] {
            if f.get(key).is_some_and(truthy) {
                row.insert(key.into(), json!(text(f.get(key))));
            }
        }
        if kind == "backend" {
            row.insert("node_type".into(), json!(Some(stripped(f.get("node_type"))).filter(|t| !t.is_empty()).unwrap_or_else(|| "image.generate".into())));
        }
        if let Some(opts) = f.get("options").and_then(Value::as_array) {
            let mut clean = Vec::new();
            for opt in opts {
                match opt {
                    Value::Object(o) if o.get("id").is_some_and(truthy) || o.get("value").is_some_and(truthy) => {
                        // `o["value"]` on a Map panics when the key is missing (1.2.538).
                        let oid = text(o.get("id").filter(|v| truthy(v)).or(o.get("value")));
                        let label = Some(text(o.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| oid.clone());
                        clean.push(json!({"id": oid, "label": label}));
                    }
                    Value::String(s) if !s.trim().is_empty() => clean.push(json!({"id": s, "label": s})),
                    _ => {}
                }
            }
            if !clean.is_empty() {
                row.insert("options".into(), Value::Array(clean));
            }
        }
        out.push(Value::Object(row));
    }
    Value::Array(out)
}

/// `_plugin_node`: one contributed node or trigger as a catalog row (None: not usable).
pub fn plugin_node(row: &Value, enabled: &HashSet<String>, role: &str, default_group: &str) -> Option<Value> {
    let row = row.as_object()?;
    let pid = text(row.get("plugin_id"));
    if !pid.is_empty() && !enabled.contains(&pid) {
        return None;
    }
    let ntype = text(Some(row.get("id").filter(|v| truthy(v)).or(row.get("type")).unwrap_or(&Value::Null))).trim().to_string();
    if ntype.is_empty() {
        return None;
    }
    let group = [text(row.get("group")), default_group.to_string(), pid.clone()].into_iter().find(|g| !g.is_empty()).unwrap_or_else(|| "Plugins".into());
    let mut out = json!({
        "type": ntype,
        "label": Some(text(row.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| ntype.clone()),
        "group": group,
        "role": role,
        "description": text(row.get("description")),
        "plugin_id": pid,
        "icon": text(row.get("icon")),
        "config_fields": fields(row.get("config_fields").filter(|v| truthy(v)).or(row.get("fields"))),
    });
    if row.get("exec") == Some(&Value::Bool(false)) {
        out["exec"] = json!(false);
    }
    for key in ["inputs", "outputs"] {
        if row.get(key).is_some_and(truthy) {
            out[key] = clean_pins(row.get(key));
        }
    }
    Some(out)
}

const KINDS: [(&str, &str, &str); 2] = [("automations_triggers", "starter", "Triggers"), ("automations_nodes", "action", "")];

/// `node_specs`: every node type the runner knows, type → catalog row.
pub fn node_specs(plugins: &Plugins) -> Doc {
    let mut out: Doc = BUILTIN.iter().map(|n| (text(n.get("type")), n.clone())).collect();
    for (key, role, group) in KINDS {
        for row in rows(&plugins.contrib, key) {
            if let Some(parsed) = plugin_node(row, &plugins.enabled, role, group) {
                out.entry(text(parsed.get("type"))).or_insert(parsed);
            }
        }
    }
    out
}

/// `list_nodes`: the palette, builtin first, then plugin triggers and nodes.
pub fn list_nodes(plugins: &Plugins) -> Vec<Value> {
    let mut out = BUILTIN.clone();
    for (key, role, group) in KINDS {
        out.extend(rows(&plugins.contrib, key).iter().filter_map(|row| plugin_node(row, &plugins.enabled, role, group)));
    }
    out
}

pub fn trigger_types(plugins: &Plugins) -> HashSet<String> {
    rows(&plugins.contrib, "automations_triggers").iter().filter_map(|row| plugin_node(row, &plugins.enabled, "starter", "Triggers")).map(|n| text(n.get("type"))).collect()
}

fn node_kind(node: &Value) -> &'static str {
    if node.get("role").and_then(Value::as_str) == Some("starter") {
        return if node.get("plugin_id").is_some_and(truthy) { "trigger" } else { "starter" };
    }
    "node"
}

/// `panel_automations.filter_nodes`: one plugin's rows, compact unless `fields` asks.
pub fn filter_nodes(nodes: Vec<Value>, plugin: &str, fields: &str) -> Vec<Value> {
    let pid = plugin.trim();
    let nodes: Vec<Value> = if pid.is_empty() { nodes } else { nodes.into_iter().filter(|n| text(n.get("plugin_id")) == pid).collect() };
    let want: Vec<&str> = fields.split(',').map(str::trim).filter(|f| !f.is_empty()).collect();
    if want.contains(&"all") || (pid.is_empty() && want.is_empty()) {
        return nodes;
    }
    nodes
        .iter()
        .map(|n| {
            let mut row = json!({"id": n.get("type"), "kind": node_kind(n), "label": n.get("label"), "group": n.get("group")});
            for key in &want {
                if let Some(value) = n.get(*key) {
                    row[*key] = value.clone();
                }
            }
            row
        })
        .collect()
}

/// The node type whose backends a node's details dropdown lists: a media node's own, or the
/// `node_type` of a plugin node's Backend field.
fn picker_of(node: &Value) -> Option<String> {
    let ntype = text(node.get("type"));
    if !node.get("plugin_id").is_some_and(truthy) {
        return super::runner::media::is_media(&ntype).then_some(ntype);
    }
    if node.get("role").and_then(Value::as_str) != Some("action") {
        return None;
    }
    let fields = node.get("config_fields").and_then(Value::as_array)?;
    fields.iter().find(|f| f.get("type").and_then(Value::as_str) == Some("backend")).map(|f| text(f.get("node_type")))
}

/// `list_nodes`' dropdowns: each backend, what it costs, and whether it can run here or why not.
async fn with_backends(api: &Api, plugins: &Plugins, nodes: Vec<Value>) -> Vec<Value> {
    let (image, mesh) = match load(api).await {
        Ok(settings) => (text(Some(settings.get("default_image_provider"))).trim().to_string(), text(Some(settings.get("default_mesh_provider"))).trim().to_string()),
        Err(_) => (String::new(), String::new()),
    };
    let (plugins, data_dir, kept) = (plugins.clone(), api.repos.data_dir().to_path_buf(), nodes.clone());
    let filled = tokio::task::spawn_blocking(move || {
        let specs = node_specs(&plugins);
        nodes
            .into_iter()
            .map(|mut node| {
                if let Some(ntype) = picker_of(&node) {
                    let mine = if ntype.starts_with("image.") { image.as_str() } else if ntype.starts_with("mesh.") { mesh.as_str() } else { "" };
                    node["backends"] = json!(super::runner::media::backends_for(&ntype, &plugins, &specs, mine, &data_dir));
                }
                node
            })
            .collect()
    });
    filled.await.unwrap_or(kept)
}

/// `list_workflow_nodes`: the catalog, each plugin's data-URL icon once in `icons`.
pub async fn list_workflow_nodes(api: std::sync::Arc<Api>, args: Doc) -> Result<Value, String> {
    let plugins = plugins(&api).await;
    let all = with_backends(&api, &plugins, list_nodes(&plugins)).await;
    let mut nodes = filter_nodes(all, &text(args.get("plugin")), &text(args.get("fields")));
    let mut icons = Doc::new();
    for node in &mut nodes {
        let (pid, icon) = (text(node.get("plugin_id")), text(node.get("icon")));
        if !pid.is_empty() && icon.starts_with("data:") {
            let kept = icons.entry(pid).or_insert_with(|| json!(icon));
            if kept.as_str() == Some(icon.as_str()) {
                node["icon"] = json!("");
            }
        }
    }
    Ok(json!({"ok": true, "nodes": nodes, "icons": icons}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_catalog_loads() {
        assert!(BUILTIN.len() > 50, "builtin_nodes.json did not parse");
        assert!(BUILTIN.iter().any(|n| n["type"] == "input.text"));
    }

    #[test]
    fn a_plugin_node_is_read_as_python_reads_it() {
        let enabled = HashSet::from(["disc".to_string()]);
        let row = json!({"plugin_id": "disc", "id": "disc.send", "fields": [
            {"id": "to", "options": ["a", {"value": "b"}, {"label": "no id"}, " "]},
            {"id": "pick", "type": "backend"}, {"label": "no id"}],
            "exec": false, "outputs": [{"id": "x", "type": "IMAGE"}]});
        let node = plugin_node(&row, &enabled, "action", "").unwrap();
        assert_eq!(node["group"], "disc");
        assert_eq!(node["label"], "disc.send");
        assert_eq!(node["config_fields"][0]["options"], json!([{"id": "a", "label": "a"}, {"id": "b", "label": "b"}]));
        assert_eq!(node["config_fields"][1]["node_type"], "image.generate");
        assert_eq!(node["config_fields"].as_array().unwrap().len(), 2);
        assert_eq!(node["exec"], false);
        assert_eq!(node["outputs"], json!([{"id": "x", "label": "x", "type": "image"}]));
        assert!(plugin_node(&row, &HashSet::new(), "action", "").is_none());
    }

    #[test]
    fn an_option_with_an_id_and_no_value_is_read() {
        let out = fields(Some(&json!([{"id": "size", "options": [{"id": "1024x1024", "label": "1024×1024"}, {"id": "", "value": "v"}]}])));
        assert_eq!(out[0]["options"], json!([{"id": "1024x1024", "label": "1024×1024"}, {"id": "v", "label": "v"}]));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_new_pc_sees_the_steps_of_plugins_that_are_on_by_default() {
        let dir = std::env::temp_dir().join(format!("ducky-catalog-{}", crate::api::uuid4()));
        for (pid, manifest) in [("disc", r#"{"id": "disc"}"#), ("quiet", r#"{"id": "quiet", "default_enabled": false}"#)] {
            std::fs::create_dir_all(dir.join("uefn_plugins").join(pid)).unwrap();
            std::fs::write(dir.join("uefn_plugins").join(pid).join("plugin.json"), manifest).unwrap();
        }
        let row = json!({"plugin_id": "disc", "id": "disc.send"});
        // Never saved: the installed plugins that are on by default.
        let fresh = enabled_here(&dir, None);
        assert_eq!(fresh, HashSet::from(["disc".to_string()]));
        assert!(plugin_node(&row, &fresh, "action", "").is_some(), "its step shows on a new PC");
        // Saved: exactly that list.
        let saved = enabled_here(&dir, Some(&json!(["quiet"])));
        assert_eq!(saved, HashSet::from(["quiet".to_string()]));
        assert!(plugin_node(&row, &saved, "action", "").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn media_nodes_and_plugin_backend_fields_get_a_dropdown() {
        assert_eq!(picker_of(&json!({"type": "mesh.generate", "role": "action"})), Some("mesh.generate".into()));
        assert_eq!(picker_of(&json!({"type": "image.generate", "role": "action"})), Some("image.generate".into()));
        assert_eq!(picker_of(&json!({"type": "text.join", "role": "action"})), None);
        let plugin = json!({"type": "disc.art", "role": "action", "plugin_id": "disc", "config_fields": [{"id": "pick", "type": "backend", "node_type": "image.edit"}]});
        assert_eq!(picker_of(&plugin), Some("image.edit".into()));
        assert_eq!(picker_of(&json!({"type": "disc.on", "role": "starter", "plugin_id": "disc", "config_fields": [{"id": "pick", "type": "backend", "node_type": "image.edit"}]})), None);
        assert_eq!(picker_of(&json!({"type": "mesh.generate", "role": "action", "plugin_id": "disc", "config_fields": []})), None);
    }

    #[test]
    fn a_plugin_filter_gives_compact_rows() {
        let rows = vec![json!({"type": "t", "role": "starter", "plugin_id": "p", "label": "T", "group": "G", "inputs": []})];
        assert_eq!(filter_nodes(rows.clone(), "p", "inputs"), vec![json!({"id": "t", "kind": "trigger", "label": "T", "group": "G", "inputs": []})]);
        assert_eq!(filter_nodes(rows.clone(), "", ""), rows);
        assert!(filter_nodes(rows, "q", "").is_empty());
    }
}
