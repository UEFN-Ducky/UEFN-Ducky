//! Workflow templates (`backend/automations/templates.py`): the builtin ones and the
//! ready-made pipelines, then the ones the plugins turned on here add (`automations_templates`
//! in the plugin hosts' contributions), then the person's own (`automation_templates/<id>.json`).
//!
//! `builtin_templates.json` is Python's `PIPELINE_TEMPLATES + BUILTIN_TEMPLATES` as
//! `list_templates` shapes them, before the per-PC `missing_plugins` / `ready`; the
//! parity test fails the day the two differ.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde_json::{json, Map, Value};

use super::bundles::{clean_bundle, export_folder, import_bundle};
use super::catalog::{node_specs, plugins, Plugins};
use super::graph::{normalize_graph, stripped, text};
use super::store::{refused, save_workflow};
use crate::api::{uuid4, Api};
use crate::store::pyjson::truthy;

type Fields = Map<String, Value>;

const PREFIX: &str = "custom:";

pub static BUILTIN: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("builtin_templates.json")).unwrap_or(Value::Null));

fn empty_graph() -> Value {
    json!({"nodes": [], "edges": []})
}

/// `^custom:[a-z0-9]{8,32}$`.
fn custom_id(tid: &str) -> bool {
    tid.strip_prefix(PREFIX).is_some_and(|rest| (8..=32).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

fn category(raw: Option<&Value>, fallback: &str) -> String {
    let words: String = text(raw).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
    if words.is_empty() { fallback.into() } else { words }
}

/// `bundle_of`: the folder bundle a template row carries, None for a one-workflow
/// template, or why its bundle can't be used.
pub fn bundle_of(row: &Value) -> Result<Option<Value>, String> {
    let raw = match row.get("bundle").filter(|b| b.is_object()) {
        Some(bundle) => bundle,
        None if row.get("kind").and_then(Value::as_str) != Some("bundle") && !row.get("workflows").is_some_and(Value::is_array) => return Ok(None),
        None => row,
    };
    let root = [raw.get("root"), row.get("label"), row.get("name")].into_iter().flatten().find(|v| truthy(v)).cloned().unwrap_or(Value::Null);
    let clean = clean_bundle(&json!({
        "version": raw.get("version").cloned().unwrap_or(json!(1)),
        "root": root,
        "folders": raw.get("folders").filter(|f| truthy(f)).cloned().unwrap_or(json!([])),
        "workflows": raw.get("workflows").cloned().unwrap_or(Value::Null),
    }))?;
    if clean["workflows"].as_array().is_none_or(Vec::is_empty) {
        return Err("A folder template needs at least one workflow.".into());
    }
    Ok(Some(clean))
}

/// `_shaped`: a listed template with its shape.
fn shaped(mut out: Map<String, Value>, bundle: Option<Value>, graph: Value) -> Value {
    match bundle {
        None => {
            out.insert("shape".into(), json!("workflow"));
            out.insert("graph".into(), graph);
            out.insert("workflow_count".into(), json!(1));
        }
        Some(bundle) => {
            out.insert("shape".into(), json!("bundle"));
            out.insert("graph".into(), empty_graph());
            out.insert("root".into(), bundle["root"].clone());
            out.insert("workflow_count".into(), json!(bundle["workflows"].as_array().map_or(0, Vec::len)));
            out.insert("folder_count".into(), json!(bundle["folders"].as_array().map_or(0, Vec::len)));
            out.insert("bundle".into(), bundle);
        }
    }
    Value::Object(out)
}

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("automation_templates")
}

/// `_read`: one custom template file (None: not one).
fn read(path: &Path) -> Option<Value> {
    #[allow(clippy::disallowed_methods)] // callers run this on a blocking thread
    let data: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let tid = stripped(data.get("id"));
    if !data.is_object() || !custom_id(&tid) {
        return None;
    }
    let name = stripped(data.get("name").filter(|n| truthy(n)).or(data.get("label")));
    if name.is_empty() {
        return None;
    }
    let bundle = bundle_of(&data).ok()?;
    let icon = Some(text(data.get("icon"))).filter(|i| !i.is_empty()).unwrap_or_else(|| if bundle.is_some() { "📁" } else { "⚡" }.into());
    let out = json!({"id": tid, "name": name, "label": name, "description": text(data.get("description")), "icon": icon, "kind": "custom", "category": category(data.get("category"), "Yours")});
    Some(shaped(out.as_object().cloned().unwrap_or_default(), bundle, normalize_graph(data.get("graph").unwrap_or(&Value::Null))))
}

/// `list_custom`: the person's templates, by file name.
fn list_custom(data_dir: &Path) -> Vec<Value> {
    #[allow(clippy::disallowed_methods)] // callers run this on a blocking thread
    let Ok(entries) = std::fs::read_dir(folder(data_dir)) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "json") && p.is_file()).collect();
    paths.sort();
    paths.iter().filter_map(|p| read(p)).collect()
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|stopped| stopped.to_string())
}

/// Node types that need one plugin whatever their details say.
const NODE_PLUGIN: [(&str, &str); 2] = [("discord.send", "discord"), ("discord.message", "discord")];
/// A Call tool step's plugin, by its tool's name.
const TOOL_PLUGIN: [(&str, &str); 4] = [("meshy_", "meshy"), ("blender_", "blender"), ("studio3d_", "studio3d"), ("discord_", "discord")];

/// `_template_requires`: the plugins a template names, then the ones its steps run on.
fn template_requires(row: &Value, graphs: &[Value], plugins: &Plugins, specs: &Fields) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut add = |pid: String| {
        if !pid.is_empty() && !seen.contains(&pid) {
            seen.push(pid);
        }
    };
    for raw in row.get("requires_plugins").and_then(Value::as_array).into_iter().flatten() {
        add(text(Some(raw)).trim().to_string());
    }
    for node in graphs.iter().flat_map(|g| g.get("nodes").and_then(Value::as_array).into_iter().flatten()).filter(|n| n.is_object()) {
        let ntype = text(node.get("type"));
        let mut pid = NODE_PLUGIN.iter().find(|(t, _)| *t == ntype).map(|(_, p)| p.to_string()).unwrap_or_else(|| super::runner::media::media_plugin(node, plugins, specs));
        if pid.is_empty() && ntype == "tool.call" {
            let name = text(node.get("config").and_then(|c| c.get("name")));
            pid = TOOL_PLUGIN.iter().find(|(prefix, _)| name.starts_with(prefix)).map(|(_, p)| p.to_string()).unwrap_or_default();
        }
        add(pid);
    }
    seen
}

/// `list_templates`' plugin part: each template a plugin turned on here adds, with what
/// this PC lacks to run it.
fn plugin_templates(plugins: &Plugins) -> Vec<Value> {
    let specs = node_specs(plugins);
    let mut out = Vec::new();
    for row in plugins.contrib.get("automations_templates").and_then(Value::as_array).into_iter().flatten().filter(|r| r.is_object()) {
        let pid = text(row.get("plugin_id"));
        if !pid.is_empty() && !plugins.enabled.contains(&pid) {
            continue;
        }
        let tid = stripped(row.get("id"));
        if tid.is_empty() {
            continue;
        }
        let name = text([row.get("label"), row.get("name")].into_iter().flatten().find(|v| truthy(v)));
        let name = if name.is_empty() { tid.clone() } else { name };
        let Ok(bundle) = bundle_of(row) else { continue };
        let graph = normalize_graph(row.get("graph").unwrap_or(&Value::Null));
        let graphs: Vec<Value> = match &bundle {
            Some(b) => b["workflows"].as_array().into_iter().flatten().map(|w| w["graph"].clone()).collect(),
            None => vec![graph.clone()],
        };
        let required = template_requires(row, &graphs, plugins, &specs);
        let missing: Vec<&String> = required.iter().filter(|p| !plugins.enabled.contains(*p)).collect();
        let icon = Some(text(row.get("icon"))).filter(|i| !i.is_empty()).unwrap_or_else(|| if bundle.is_some() { "📁" } else { "⚡" }.into());
        let listed = json!({
            "id": if pid.is_empty() { tid.clone() } else { format!("plugin:{pid}:{tid}") },
            "name": name, "label": name, "description": text(row.get("description")), "icon": icon,
            "kind": "plugin", "plugin_id": pid, "category": category(row.get("category"), "Plugins"),
            "requires_plugins": required, "missing_plugins": missing, "ready": missing.is_empty(),
        });
        out.push(shaped(listed.as_object().cloned().unwrap_or_default(), bundle, graph));
    }
    out
}

/// `list_templates`: builtin (with what this PC lacks), the plugins', then the person's own.
pub async fn list_templates(api: &Api) -> Result<Vec<Value>, String> {
    let plugins = plugins(api).await;
    let enabled = &plugins.enabled;
    let mut out = Vec::new();
    for row in BUILTIN["templates"].as_array().into_iter().flatten().filter_map(Value::as_object) {
        let mut listed = Map::new();
        for (key, value) in row {
            listed.insert(key.clone(), value.clone());
            if key == "requires_plugins" {
                let missing: Vec<Value> = value.as_array().into_iter().flatten().filter(|p| !enabled.contains(&text(Some(p)))).cloned().collect();
                let ready = missing.is_empty();
                listed.insert("missing_plugins".into(), Value::Array(missing));
                listed.insert("ready".into(), json!(ready));
            }
        }
        out.push(Value::Object(listed));
    }
    out.extend(plugin_templates(&plugins));
    let dir = api.repos.data_dir().to_path_buf();
    out.extend(blocking(move || list_custom(&dir)).await?);
    Ok(out)
}

pub async fn list_workflow_templates(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(json!({"ok": true, "templates": list_templates(&api).await?}))
}

fn announce(api: &Api) {
    api.publish(vec![json!({"type": "templates_changed"})]);
}

/// `save_custom`: one workflow (`graph`) or a folder `bundle` as the person's template.
async fn save_custom(api: &Api, name: &str, description: &str, icon: &str, graph: &Value, template_id: &str, category_raw: &str, bundle: Option<&Value>) -> Result<Value, String> {
    let cleaned = name.trim().to_string();
    if cleaned.is_empty() {
        return Err("Template name is required".into());
    }
    let data_dir = api.repos.data_dir().to_path_buf();
    let mut tid = template_id.trim().to_string();
    let mut kept: Option<Value> = None;
    if !tid.is_empty() {
        if !custom_id(&tid) {
            return Err("Only custom:… templates can be edited".into());
        }
        let path = folder(&data_dir).join(format!("{}.json", &tid[PREFIX.len()..]));
        kept = blocking(move || read(&path)).await?.and_then(|before| before.get("bundle").cloned());
    } else {
        tid = format!("{PREFIX}{}", &uuid4().replace('-', "")[..12]);
    }
    if let Some(bundle) = bundle {
        let raw = if bundle.is_object() { bundle.clone() } else { json!({"workflows": null}) };
        kept = bundle_of(&json!({"bundle": raw, "name": cleaned}))?;
    }
    let short = |text: &str, n: usize| text.chars().take(n).collect::<String>();
    let icon = Some(short(Some(icon).filter(|i| !i.is_empty()).unwrap_or("⚡").trim(), 16)).filter(|i| !i.is_empty()).unwrap_or_else(|| "⚡".into());
    let mut row = json!({
        "id": tid, "name": short(&cleaned, 64), "label": short(&cleaned, 64), "description": short(description, 240),
        "icon": icon, "kind": "custom", "category": category(Some(&json!(category_raw)), "Yours"),
    });
    match &kept {
        Some(bundle) => row["bundle"] = bundle.clone(),
        None => row["graph"] = normalize_graph(graph),
    }
    let dest = folder(&data_dir).join(format!("{}.json", &tid[PREFIX.len()..]));
    let body = serde_json::to_string_pretty(&row).map_err(|e| e.to_string())?;
    blocking(move || {
        #[allow(clippy::disallowed_methods)] // on a blocking thread
        let written = dest.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&dest, body));
        written
    })
    .await?
    .map_err(|e| e.to_string())?;
    announce(api);
    let listed: Map<String, Value> = row.as_object().into_iter().flatten().filter(|(k, _)| *k != "graph" && *k != "bundle").map(|(k, v)| (k.clone(), v.clone())).collect();
    let graph = row.get("graph").filter(|g| truthy(g)).cloned().unwrap_or_else(empty_graph);
    Ok(shaped(listed, kept, graph))
}

pub async fn save_workflow_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let arg = |name: &str| text(args.get(name));
    let icon = args.get("icon").map_or_else(|| "⚡".to_string(), |i| text(Some(i)));
    if !arg("folder").trim().is_empty() {
        let owner = Some(arg("owner")).filter(|o| !o.is_empty()).unwrap_or_else(|| "local".into());
        let saved = async {
            let Some(bundle) = export_folder(&api, &owner, &arg("folder")).await? else { return Ok(None) };
            if bundle["workflows"].as_array().is_none_or(Vec::is_empty) {
                return Err("That folder has no workflows to keep as a template".to_string());
            }
            let name = Some(arg("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| text(bundle.get("root")));
            let icon = Some(icon.clone()).filter(|i| !i.is_empty()).unwrap_or_else(|| "📁".into());
            save_custom(&api, &name, &arg("description"), &icon, &Value::Null, &arg("template_id"), &arg("category"), Some(&bundle)).await.map(Some)
        }
        .await;
        return match saved {
            Ok(Some(row)) => Ok(json!({"ok": true, "template": row})),
            Ok(None) => Ok(json!({"ok": false, "error": "folder not found"})),
            Err(why) => refused(why),
        };
    }
    let raw = arg("graph_json").trim().to_string();
    let graph = if raw.is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&raw) {
            Ok(graph) => graph,
            Err(err) => return Ok(json!({"ok": false, "error": format!("bad graph_json: {err}")})),
        }
    };
    match save_custom(&api, &arg("name"), &arg("description"), &icon, &graph, &arg("template_id"), &arg("category"), None).await {
        Ok(row) => Ok(json!({"ok": true, "template": row})),
        Err(why) => Ok(json!({"ok": false, "error": why})),
    }
}

/// `use_template`: what a template holds, made under `owner`/`parent_path`.
pub async fn use_workflow_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let tid = stripped(args.get("template_id"));
    let owner = args.get("owner").map_or_else(|| "local".to_string(), |o| text(Some(o)));
    let (folder, name) = (text(args.get("parent_path")), text(args.get("name")));
    let row = if tid.is_empty() { None } else { list_templates(&api).await?.into_iter().find(|row| row["id"] == tid.as_str()) };
    let Some(row) = row else { return Ok(json!({"ok": false, "error": "template not found"})) };
    if row.get("ready") == Some(&Value::Bool(false)) {
        let missing: Vec<String> = row["missing_plugins"].as_array().into_iter().flatten().map(|p| text(Some(p))).collect();
        return refused(format!("{} needs the {} plugin(s); install them from the Store first.", text(row.get("name")), missing.join(", ")));
    }
    if row["shape"] == "bundle" {
        let name = name.trim();
        let out = match import_bundle(&api, &row["bundle"], &owner, &folder, Some(name).filter(|n| !n.is_empty())).await {
            Ok(out) => out,
            Err(why) => return refused(why),
        };
        let rows = row["bundle"]["workflows"].as_array().cloned().unwrap_or_default();
        let first = rows.iter().find(|r| !truthy(&r["folder"])).or(rows.first());
        let main = out["workflows"].as_array().into_iter().flatten().find(|w| first.is_some_and(|f| w["key"] == f["key"])).map_or(json!(""), |w| w["id"].clone());
        let mut reply = json!({"ok": true, "shape": "bundle", "template": row["id"], "main": main});
        for (key, value) in out.as_object().into_iter().flatten() {
            reply[key.as_str()] = value.clone();
        }
        return Ok(reply);
    }
    let named = [name.clone(), text(row.get("name"))].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| "Untitled".into());
    let mut doc = json!({"name": named.trim(), "description": text(row.get("description")), "enabled": true, "graph": row.get("graph").filter(|g| truthy(g)).cloned().unwrap_or_else(empty_graph)});
    if !folder.is_empty() {
        doc["folder"] = json!(folder);
    }
    let saved = save_workflow(Arc::clone(&api), Map::from_iter([("doc".to_string(), doc), ("owner".to_string(), json!(owner))])).await?;
    if saved["ok"] != true {
        return Ok(json!({"ok": false, "error": saved["error"]}));
    }
    Ok(json!({"ok": true, "shape": "workflow", "template": row["id"], "workflow": saved["workflow"]}))
}

pub async fn delete_workflow_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let tid = stripped(args.get("template_id"));
    if !custom_id(&tid) {
        return Ok(json!({"ok": false, "error": "template not found"}));
    }
    let path = folder(api.repos.data_dir()).join(format!("{}.json", &tid[PREFIX.len()..]));
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    let gone = blocking(move || path.is_file() && std::fs::remove_file(&path).is_ok()).await?;
    if !gone {
        return Ok(json!({"ok": false, "error": "template not found"}));
    }
    announce(&api);
    Ok(json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_templates_load() {
        let rows = BUILTIN["templates"].as_array().expect("builtin_templates.json did not parse");
        assert!(rows.iter().all(|r| r["requires_plugins"].is_array() && r["shape"].is_string()));
    }

    #[test]
    fn custom_ids_and_categories_are_pythons() {
        assert!(custom_id("custom:abcdef12"));
        assert!(!custom_id("custom:ABCDEF12"));
        assert!(!custom_id("custom:abc"));
        assert!(!custom_id("builtin:abcdef12"));
        assert_eq!(category(Some(&json!("  a   b ")), "Yours"), "a b");
        assert_eq!(category(None, "Yours"), "Yours");
    }

    #[test]
    fn a_bundle_template_needs_workflows() {
        assert_eq!(bundle_of(&json!({"graph": {}})), Ok(None));
        assert_eq!(bundle_of(&json!({"kind": "bundle", "workflows": []})), Err("A folder template needs at least one workflow.".into()));
        let one = bundle_of(&json!({"name": "T", "workflows": [{"name": "w"}]})).unwrap().unwrap();
        assert_eq!(one["root"], "T");
        assert_eq!(one["root"], "T");
    }

    /// What a host answers for a Meshy plugin that adds one template, and one with no plugin.
    fn meshy(enabled: &[&str]) -> Plugins {
        let graph = json!({"nodes": [{"id": "n1", "type": "mesh.generate", "config": {}}, {"id": "n2", "type": "discord.send"}], "edges": []});
        Plugins {
            contrib: Arc::new(json!({"automations_templates": [
                {"plugin_id": "meshy", "id": "prop", "label": "Make a prop", "graph": graph},
                {"plugin_id": "", "id": "loose", "name": "Loose", "graph": {"nodes": [], "edges": []}},
                {"plugin_id": "meshy", "id": " ", "label": "No id"},
            ]})),
            enabled: enabled.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn a_plugins_template_is_listed_with_what_this_pc_lacks() {
        let rows = plugin_templates(&meshy(&["meshy"]));
        assert_eq!(rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(), vec![json!("plugin:meshy:prop"), json!("loose")]);
        let prop = &rows[0];
        assert_eq!((prop["kind"].clone(), prop["category"].clone(), prop["shape"].clone(), prop["icon"].clone()), (json!("plugin"), json!("Plugins"), json!("workflow"), json!("⚡")));
        assert_eq!(prop["requires_plugins"], json!(["meshy", "discord"]));
        assert_eq!((prop["missing_plugins"].clone(), prop["ready"].clone()), (json!(["discord"]), json!(false)));
        assert_eq!(plugin_templates(&meshy(&["meshy", "discord"]))[0]["ready"], true);

        // Turned off: its template is not listed.
        let off = plugin_templates(&meshy(&[]));
        assert_eq!(off.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(), vec![json!("loose")]);
    }
}
