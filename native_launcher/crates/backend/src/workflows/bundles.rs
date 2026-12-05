//! Folder bundles (`backend/automations/bundles.py`): a folder of workflows, nested and
//! empty folders included, as one value, so a tree can be exported, kept as a template
//! and made again with every Run workflow step pointing at the right workflow, and a
//! folder copied or moved between owners (Local, shared spaces).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::catalog::{node_specs, plugins};
use super::graph::{folder_of, normalize_folder, normalize_graph, stripped, text};
use super::store::{self, all_workflows, announce, db_save, discard, folders_of, has_code, is_local, listed_folders, owner_arg, owner_key, put_folders, refused, remember_folders, scope_for, LOCAL, SAVE, SHARED_REFUSAL};
use crate::api::{uuid4, Api};
use crate::store::pyjson::{py_eq, pystr, repr, truthy};

type Fields = Map<String, Value>;

const VERSION: i64 = 1;
const MAX_WORKFLOWS: usize = 500;
const MAX_FOLDERS: usize = 1000;

/// Node type → the settings that name another workflow (Run workflow, and any step with
/// a setting of type `workflow`).
pub type CallFields = HashMap<String, Vec<String>>;

pub async fn workflow_fields(api: &Api) -> CallFields {
    let mut out = CallFields::from([("workflow.call".to_string(), vec!["workflow_id".to_string()])]);
    for (ntype, spec) in node_specs(&plugins(api).await) {
        for f in spec.get("config_fields").and_then(Value::as_array).into_iter().flatten() {
            if f.get("type").and_then(Value::as_str) == Some("workflow") && f.get("id").is_some_and(truthy) {
                let ids = out.entry(ntype.clone()).or_default();
                let id = text(f.get("id"));
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    out
}

fn mapped(reference: &Value, idmap: &HashMap<String, String>) -> Option<String> {
    let reference = reference.as_str()?.trim();
    idmap.get(reference).or_else(|| reference.strip_prefix('@').and_then(|key| idmap.get(key))).cloned()
}

/// `remap_calls`: a copy of `graph` whose workflow references go through `idmap`.
pub fn remap_calls(graph: &Value, idmap: &HashMap<String, String>, fields: &CallFields) -> Value {
    let mut out = if graph.is_object() { graph.clone() } else { json!({"nodes": [], "edges": []}) };
    for node in out.get_mut("nodes").and_then(Value::as_array_mut).into_iter().flatten() {
        let ntype = text(node.get("type"));
        let Some(cfg) = node.get_mut("config").and_then(Value::as_object_mut) else { continue };
        for fid in fields.get(&ntype).into_iter().flatten() {
            if let Some(to) = cfg.get(fid).and_then(|r| mapped(r, idmap)) {
                cfg.insert(fid.clone(), json!(to));
            }
        }
    }
    out
}

/// `calls_of`: every workflow a graph names.
pub fn calls_of(graph: &Value, fields: &CallFields) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for node in graph.get("nodes").and_then(Value::as_array).into_iter().flatten() {
        let Some(cfg) = node.get("config").and_then(Value::as_object) else { continue };
        for fid in fields.get(&text(node.get("type"))).into_iter().flatten() {
            if let Some(reference) = cfg.get(fid).and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty()) {
                if !out.iter().any(|o| o == reference) {
                    out.push(reference.to_string());
                }
            }
        }
    }
    out
}

fn root_name(raw: Option<&Value>) -> String {
    folder_of(&text(raw).replace(['/', '\\'], " "))
}

pub(super) fn join(parent: &str, rel: &str) -> String {
    folder_of(&if !parent.is_empty() && !rel.is_empty() { format!("{parent}/{rel}") } else if parent.is_empty() { rel.to_string() } else { parent.to_string() })
}

fn relative(folder: &str, root: &str) -> Option<String> {
    if root.is_empty() {
        return Some(folder.to_string());
    }
    if folder == root {
        return Some(String::new());
    }
    folder.strip_prefix(&format!("{root}/")).map(str::to_string)
}

/// `clean_bundle`: a bundle checked and tidied, or why it can't be used.
pub fn clean_bundle(bundle: &Value) -> Result<Value, String> {
    let Some(bundle) = bundle.as_object() else { return Err("A folder bundle is a JSON object.".into()) };
    let version = bundle.get("version").cloned().unwrap_or(json!(VERSION));
    if !py_eq(&version, &json!(VERSION)) {
        return Err(format!("This folder bundle is version {}; this app reads version {VERSION}.", pystr(&version)));
    }
    let Some(raw_rows) = bundle.get("workflows").and_then(Value::as_array) else { return Err("A folder bundle needs a workflows list.".into()) };
    if raw_rows.len() > MAX_WORKFLOWS {
        return Err(format!("A folder bundle holds at most {MAX_WORKFLOWS} workflows."));
    }
    let raw_folders = bundle.get("folders").filter(|f| truthy(f)).cloned().unwrap_or(json!([]));
    let Some(raw_folders) = raw_folders.as_array() else { return Err("A folder bundle's folders is a list of paths.".into()) };
    let mut folders: Vec<String> = Vec::new();
    for path in raw_folders.iter().filter_map(Value::as_str).map(folder_of) {
        if !path.is_empty() && !folders.contains(&path) {
            folders.push(path);
        }
    }
    if folders.len() > MAX_FOLDERS {
        return Err(format!("A folder bundle holds at most {MAX_FOLDERS} folders."));
    }
    let mut rows = Vec::new();
    let mut keys = BTreeSet::new();
    for (index, row) in raw_rows.iter().enumerate() {
        let Some(row) = row.as_object() else { return Err(format!("Workflow {} of the bundle isn't an object.", index + 1)) };
        let key = Some(text(row.get("key").filter(|k| truthy(k)).or(row.get("id"))).trim().to_string()).filter(|k| !k.is_empty()).unwrap_or_else(|| format!("workflow-{}", index + 1));
        if !keys.insert(key.clone()) {
            return Err(format!("Two workflows in the bundle share the key {}.", repr(&json!(key))));
        }
        let graph = row.get("graph").filter(|g| g.is_object()).cloned().unwrap_or_else(|| json!({}));
        rows.push(json!({
            "key": key,
            "name": Some(stripped(row.get("name"))).filter(|n| !n.is_empty()).unwrap_or_else(|| "Untitled".into()),
            "description": text(row.get("description")),
            "enabled": !matches!(row.get("enabled"), Some(enabled) if !truthy(enabled)),
            "folder": normalize_folder(row.get("folder")),
            "graph": normalize_graph(&graph),
        }));
    }
    let root = Some(root_name(bundle.get("root"))).filter(|r| !r.is_empty()).unwrap_or_else(|| "Imported".into());
    Ok(json!({"version": VERSION, "root": root, "folders": folders, "workflows": rows}))
}

/// `export_folder`: everything under folder `path` of `owner` as a bundle (None: the
/// owner has no such folder).
pub async fn export_folder(api: &Api, owner: &str, path: &str) -> Result<Option<Value>, String> {
    let key = owner_arg(owner);
    let root = folder_of(path);
    scope_for(&key)?;
    let rows: Vec<Value> = all_workflows(api).await?.into_iter().filter(|wf| owner_key(wf) == key).collect();
    let known = folders_of(api, &key, &rows).await?;
    if !root.is_empty() && !known.contains(&root) {
        return Ok(None);
    }
    let folders: Vec<String> = known.iter().filter_map(|f| relative(f, &root)).filter(|r| !r.is_empty()).collect();
    let mut workflows: Vec<Value> = rows
        .iter()
        .filter_map(|wf| {
            let rel = relative(&normalize_folder(wf.get("folder")), &root)?;
            Some(json!({
                "key": text(wf.get("id")),
                "name": text(wf.get("name")),
                "description": text(wf.get("description")),
                "enabled": !matches!(wf.get("enabled"), Some(enabled) if !truthy(enabled)),
                "folder": rel,
                "graph": wf.get("graph").filter(|g| truthy(g)).cloned().unwrap_or_else(|| json!({"nodes": [], "edges": []})),
            }))
        })
        .collect();
    let order = |w: &Value| {
        let folder = text(w.get("folder"));
        let parts: Vec<String> = if folder.is_empty() { Vec::new() } else { folder.split('/').map(str::to_lowercase).collect() };
        (parts, text(w.get("name")).to_lowercase())
    };
    workflows.sort_by_key(order);
    let label = if root.is_empty() { "Local".to_string() } else { root.rsplit('/').next().unwrap_or_default().to_string() };
    Ok(Some(json!({"version": VERSION, "root": label, "folders": folders, "workflows": workflows})))
}

/// `free_folder`: `parent/name`, or `parent/name (2)` and so on when it is taken.
pub(super) async fn free_folder(api: &Api, owner: &str, parent: &str, name: &str) -> Result<String, String> {
    let taken = folders_of(api, owner, &all_workflows(api).await?).await?;
    let base = Some(root_name(Some(&json!(name)))).filter(|b| !b.is_empty()).unwrap_or_else(|| "Imported".into());
    let mut path = join(parent, &base);
    let mut n = 2;
    while taken.contains(&path) {
        let suffix = format!(" ({n})");
        let head: String = base.chars().take(64usize.saturating_sub(suffix.chars().count())).collect();
        path = join(parent, &format!("{}{suffix}", head.trim_end()));
        n += 1;
    }
    Ok(path)
}

/// `import_bundle`: the bundle's tree under `owner`/`parent_path`, every workflow under a
/// new id, Run workflow steps between them re-pointed. All or nothing.
pub async fn import_bundle(api: &Api, bundle: &Value, owner: &str, parent_path: &str, name: Option<&str>) -> Result<Value, String> {
    let clean = clean_bundle(bundle)?;
    let key = owner_arg(owner);
    let parent = folder_of(parent_path);
    scope_for(&key)?;
    let rows = clean["workflows"].as_array().cloned().unwrap_or_default();
    if !is_local(&key)? && rows.iter().any(|row| has_code(&row["graph"])) {
        return Err(SHARED_REFUSAL.into());
    }
    let idmap: HashMap<String, String> = rows.iter().map(|row| (text(row.get("key")), uuid4())).collect();
    let fields = workflow_fields(api).await;
    let outside: BTreeSet<String> = rows.iter().flat_map(|row| calls_of(&row["graph"], &fields)).filter(|r| mapped(&json!(r), &idmap).is_none()).collect();
    let root = {
        let _one = SAVE.lock().await;
        let root = free_folder(api, &key, &parent, name.unwrap_or(&text(clean.get("root")))).await?;
        let before = listed_folders(api, &key).await?;
        let wanted: Vec<String> = std::iter::once(root.clone()).chain(clean["folders"].as_array().into_iter().flatten().map(|f| join(&root, &text(Some(f))))).collect();
        remember_folders(api, &key, &wanted).await?;
        let mut made: Vec<String> = Vec::new();
        for row in &rows {
            let id = idmap[&text(row.get("key"))].clone();
            let doc = json!({
                "id": id, "name": row["name"], "description": row["description"], "enabled": row["enabled"],
                "folder": join(&root, &text(row.get("folder"))), "graph": remap_calls(&row["graph"], &idmap, &fields),
            });
            match db_save(api, doc.as_object().unwrap_or(&Map::new()), &key, true).await {
                Ok(_) => made.push(id),
                Err(why) => {
                    for id in &made {
                        discard(api, id).await;
                    }
                    let _ = put_folders(api, &key, before).await;
                    return Err(why);
                }
            }
        }
        root
    };
    announce(api);
    let made: Vec<Value> = rows.iter().map(|row| json!({"key": row["key"], "id": idmap[&text(row.get("key"))], "name": row["name"]})).collect();
    Ok(json!({"folder": root, "owner": key, "outside": outside, "workflows": made}))
}

/// `copy_folder`: folder `path` of `owner_from` with everything in it, nested as it is,
/// into `owner_to`/`parent_path`. A copy gets new ids with its Run workflow steps
/// re-pointed and its code approvals carried; a move to another owner keeps every id
/// ([`store::move_tree`]); inside one owner a move is a folder move. [`import_bundle`]'s
/// shape plus `moved`.
pub async fn copy_folder(api: &Arc<Api>, owner_from: &str, path: &str, owner_to: &str, parent_path: &str, moving: bool) -> Result<Value, String> {
    let (from, to) = (owner_arg(owner_from), owner_arg(owner_to));
    store::check_owner(api, &from).await?;
    store::check_owner(api, &to).await?;
    let src = folder_of(path);
    if src.is_empty() {
        return Err("Choose a folder to copy".into());
    }
    let parent = folder_of(parent_path);
    if moving && from == to {
        if parent == src.rsplit_once('/').map_or("", |(head, _)| head) {
            return Ok(json!({"folder": src, "owner": to, "outside": [], "workflows": [], "moved": 0}));
        }
        let dst = free_folder(api, &to, &parent, src.rsplit('/').next().unwrap_or_default()).await?;
        let args = json!({"path": src, "new_path": dst, "owner": from}).as_object().cloned().unwrap_or_default();
        let moved = store::move_workflow_folder(api.clone(), args).await?;
        if moved["ok"] != true {
            return Err(text(moved.get("error")));
        }
        return Ok(json!({"folder": dst, "owner": to, "outside": [], "workflows": [], "moved": moved["moved"]}));
    }
    let Some(bundle) = export_folder(api, &from, &src).await? else { return Err("folder not found".into()) };
    if moving {
        return store::move_tree(api, &bundle, &from, &src, &to, &parent).await;
    }
    let mut out = import_bundle(api, &bundle, &to, &parent, None).await?;
    for row in out["workflows"].as_array().cloned().unwrap_or_default() {
        let (old, new) = (text(row.get("key")), text(row.get("id")));
        let Some(copied) = store::get_workflow(api, &new).await? else { continue };
        for node in copied["graph"]["nodes"].as_array().into_iter().flatten().filter(|n| n["type"] == store::CODE_TYPE) {
            let (nid, sha) = (text(node.get("id")), text(node["config"].get("code_sha")));
            if !sha.is_empty() && store::code_approved(api, &old, &nid, &sha).await {
                store::approve_code(api, &new, &nid, &sha, "copy").await?;
            }
        }
    }
    out["moved"] = json!(0);
    Ok(out)
}

pub async fn export_workflow_folder(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    match export_folder(&api, &text(args.get("owner")), &text(args.get("path"))).await {
        Ok(Some(bundle)) => Ok(json!({"ok": true, "bundle": bundle})),
        Ok(None) => Ok(json!({"ok": false, "error": "folder not found"})),
        Err(why) => refused(why),
    }
}

pub async fn import_workflow_bundle(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let owner = args.get("owner").map_or_else(|| LOCAL.to_string(), |o| text(Some(o)));
    let name = text(args.get("name"));
    let bundle = args.get("bundle").cloned().unwrap_or(Value::Null);
    match import_bundle(&api, &bundle, &owner, &text(args.get("parent_path")), Some(name.as_str()).filter(|n| !n.is_empty())).await {
        Ok(Value::Object(out)) => {
            let mut reply = Map::from_iter([("ok".to_string(), json!(true))]);
            reply.extend(out);
            Ok(Value::Object(reply))
        }
        Ok(other) => Ok(other),
        Err(why) => refused(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_is_tidied_as_python_tidies_it() {
        let raw = json!({"root": "a/b", "folders": ["x", "x", " y / z ", 3], "workflows": [{"name": " ", "folder": "x"}, {"key": "k"}]});
        let clean = clean_bundle(&raw).unwrap();
        assert_eq!(clean["root"], "a b");
        assert_eq!(clean["folders"], json!(["x", "y/z"]));
        assert_eq!(clean["workflows"][0]["key"], "workflow-1");
        assert_eq!(clean["workflows"][0]["name"], "Untitled");
        assert_eq!(clean_bundle(&json!({"version": 2, "workflows": []})).unwrap_err(), "This folder bundle is version 2; this app reads version 1.");
        assert_eq!(clean_bundle(&json!({"workflows": [{"key": "a"}, {"id": "a"}]})).unwrap_err(), "Two workflows in the bundle share the key 'a'.");
        assert!(clean_bundle(&json!({"version": 1.0, "workflows": []})).is_ok());
    }

    #[test]
    fn calls_are_repointed_by_key_or_at_key() {
        let fields = CallFields::from([("workflow.call".to_string(), vec!["workflow_id".to_string()])]);
        let graph = json!({"nodes": [{"type": "workflow.call", "config": {"workflow_id": "@k"}}, {"type": "workflow.call", "config": {"workflow_id": "other"}}]});
        let idmap = HashMap::from([("k".to_string(), "new".to_string())]);
        let out = remap_calls(&graph, &idmap, &fields);
        assert_eq!(out["nodes"][0]["config"]["workflow_id"], "new");
        assert_eq!(out["nodes"][1]["config"]["workflow_id"], "other");
        assert_eq!(calls_of(&graph, &fields), ["@k", "other"]);
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("p", ""), "p");
        assert_eq!(relative("r/x", "r"), Some("x".into()));
        assert_eq!(relative("rx", "r"), None);
    }
}
