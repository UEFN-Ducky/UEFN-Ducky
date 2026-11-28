//! The agents' Store tools (`backend/tools/panel/panel_store.py`): search and read the
//! catalog, install, update, enable and remove. Installs and removals are the plugin host's
//! own panel methods ([`super::panel_methods`]), so a tool and the Store tab do the same.
//!
//! They need the app in this process (`island_host::app`); a bare tool server answers that
//! it isn't here.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::panel_methods::{forward, Route};
use super::store::{normalize_plugin_id, read_manifest};
use crate::api::Api;
use crate::bridge::island_host;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

type Fields = Map<String, Value>;
type Out = Result<Value, String>;

/// Dropped from tool answers: base64 icons blow up the context.
const STRIP_KEYS: [&str; 3] = ["icon_data_url", "icon_mime", "has_icon"];

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

fn answered(tool: &str, args: &Value, out: Out) -> Value {
    match out {
        Ok(value) => shown(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, _who: Value| -> Called {
            Box::pin(async move {
                let out = $run(&args).await;
                answered($name, &args, out)
            })
        }) as Run)
    };
}

/// Register: the Store, AI-plugin (`ducky_plugin_*`), MCP-settings (`ducky_mcp_*`),
/// General storage (`ducky_storage_*`), `ducky_find` and `ducky_generate_image` tools.
pub fn tools() -> HashMap<&'static str, Run> {
    let mut out = store_tools();
    out.extend(super::ai_drafts::tools());
    out.extend(super::mcp_tools::tools());
    out.extend(super::general_tools::tools());
    out
}

fn store_tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        tool!("ducky_store_categories", store_categories),
        tool!("ducky_store_search", store_search),
        tool!("ducky_store_get", store_get),
        tool!("ducky_store_install", store_install),
        tool!("ducky_store_update", store_update),
        tool!("ducky_store_set_enabled", store_set_enabled),
        tool!("ducky_store_remove", store_remove),
    ])
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
}

/// `str(raw.get(name) or "")`.
fn or_text(raw: &Value, name: &str) -> String {
    raw.get(name).filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

fn words(raw: &Value, name: &str) -> Vec<String> {
    raw.get(name).filter(|value| truthy(value)).and_then(Value::as_array).into_iter().flatten().map(pystr).collect()
}

fn slim(raw: &Value) -> Value {
    let mut item = raw.clone();
    if let Some(item) = item.as_object_mut() {
        STRIP_KEYS.iter().for_each(|key| {
            item.remove(*key);
        });
    }
    item
}

/// `filter_catalog_items`.
pub fn filter_items(items: &[Value], query: &str, category: &str, kind: &str, state: &str) -> Vec<Value> {
    let [q, cat, kind, state] = [query, category, kind, state].map(|f| f.trim().to_lowercase());
    let mut out = Vec::new();
    for raw in items.iter().filter(|raw| raw.is_object()) {
        if !kind.is_empty() && or_text(raw, "kind").to_lowercase() != kind {
            continue;
        }
        if !state.is_empty() && or_text(raw, "state").to_lowercase() != state {
            continue;
        }
        let cats: Vec<String> = words(raw, "categories").iter().map(|c| c.to_lowercase()).collect();
        if !cat.is_empty() && !cats.contains(&cat) && or_text(raw, "category").to_lowercase() != cat {
            continue;
        }
        if !q.is_empty() {
            let hay = [or_text(raw, "slug"), or_text(raw, "name"), or_text(raw, "description"), words(raw, "tags").join(" "), cats.join(" ")].join(" ").to_lowercase();
            if !hay.contains(&q) {
                continue;
            }
        }
        out.push(slim(raw));
    }
    out
}

/// `_categories_from_items`: `[{id, count}]` by id.
pub fn categories(items: &[Value]) -> Vec<Value> {
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for raw in items.iter().filter(|raw| raw.is_object()) {
        let mut cats: Vec<String> = words(raw, "categories").iter().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()).collect();
        if cats.is_empty() {
            let primary = Some(or_text(raw, "category")).filter(|c| !c.is_empty()).unwrap_or_else(|| or_text(raw, "kind"));
            let primary = primary.trim().to_lowercase();
            if !primary.is_empty() {
                cats.push(primary);
            }
        }
        for c in cats {
            *counts.entry(c).or_default() += 1;
        }
    }
    counts.into_iter().map(|(id, count)| json!({"id": id, "count": count})).collect()
}

/// The catalog, or `{ok: false, error, code, items: []}`.
async fn catalog(api: &Arc<Api>) -> Value {
    match crate::api::plugin_store::duckyos_store_catalog(api.clone(), Fields::new()).await {
        Ok(found) => found,
        Err(error) => json!({"ok": false, "error": error, "code": "error", "items": []}),
    }
}

fn failed(found: &Value) -> bool {
    found.get("ok") == Some(&Value::Bool(false))
}

fn items(found: &Value) -> &[Value] {
    found["items"].as_array().map(Vec::as_slice).unwrap_or_default()
}

async fn store_categories(_args: &Value) -> Out {
    let found = catalog(&app()?).await;
    if failed(&found) {
        return Ok(found);
    }
    Ok(json!({"ok": true, "categories": categories(items(&found))}))
}

async fn store_search(args: &Value) -> Out {
    let found = catalog(&app()?).await;
    if failed(&found) {
        return Ok(found);
    }
    let [query, category, kind, state] = ["query", "category", "kind", "state"].map(|name| arg_str(args, name));
    let filtered = filter_items(items(&found), &query, &category, &kind, &state);
    let asked = arg_int(args, "limit")?;
    let limit = (if asked == 0 { 40 } else { asked }).clamp(1, 200) as usize;
    let returned: Vec<Value> = filtered.iter().take(limit).cloned().collect();
    Ok(json!({"ok": true, "count": filtered.len(), "returned": returned.len(), "items": returned}))
}

fn slug_of(args: &Value) -> String {
    arg_str(args, "slug").trim().to_string()
}

fn no_slug() -> Out {
    Ok(json!({"ok": false, "error": "slug required"}))
}

async fn store_get(args: &Value) -> Out {
    let sid = slug_of(args);
    if sid.is_empty() {
        return no_slug();
    }
    let found = catalog(&app()?).await;
    if failed(&found) {
        return Ok(found);
    }
    Ok(match items(&found).iter().find(|raw| raw.is_object() && or_text(raw, "slug") == sid) {
        Some(raw) => json!({"ok": true, "item": slim(raw)}),
        None => json!({"ok": false, "error": format!("not found: {sid}")}),
    })
}

/// The installed plugin's `plugin.json`, None when it isn't installed.
async fn manifest(api: &Api, sid: &str) -> Option<Map<String, Value>> {
    let dir = api.repos.data_dir().join("uefn_plugins").join(normalize_plugin_id(sid).ok()?);
    tokio::task::spawn_blocking(move || read_manifest(&dir)).await.ok().flatten()
}

fn changed(api: &Api, result: &Value) {
    let event = match result["kind"].as_str() {
        Some("plugin") => "uefn_plugins_changed",
        Some("skill") => "skills_changed",
        _ => return,
    };
    if truthy(&result["ok"]) {
        api.publish(vec![json!({"type": event})]);
    }
}

/// Install or update: the Store tab's download, which may replace the plugins it takes over.
async fn download(args: &Value, is_update: bool) -> Out {
    let sid = slug_of(args);
    if sid.is_empty() {
        return no_slug();
    }
    let api = app()?;
    let asked = fields([("slug", json!(sid)), ("version", json!(arg_str(args, "version").trim())), ("is_update", json!(is_update))]);
    let mut result = forward(api.clone(), "duckyos_store_download", Route::Shared, asked).await?;
    let imported_enabled = truthy(&result["import"]["enabled"]);
    if !is_update && truthy(&result["ok"]) && result["kind"] == "plugin" && !imported_enabled {
        // A new plugin that is on by default is turned on (older builds didn't).
        let on = manifest(&api, &sid).await.is_some_and(|m| m.get("default_enabled").is_none_or(truthy));
        if on {
            let asked = fields([("plugin_id", json!(sid)), ("enabled", json!(true))]);
            let enabled = forward(api.clone(), "set_uefn_plugin_enabled", Route::Plugin, asked).await?;
            result["enabled"] = json!(truthy(&enabled["ok"]));
        }
    }
    changed(&api, &result);
    Ok(result)
}

async fn store_install(args: &Value) -> Out {
    download(args, false).await
}

async fn store_update(args: &Value) -> Out {
    download(args, true).await
}

async fn store_set_enabled(args: &Value) -> Out {
    let sid = slug_of(args);
    if sid.is_empty() {
        return no_slug();
    }
    let api = app()?;
    // An agent never trusts an AI-made plugin: the person confirms that in Settings → Store.
    let mut trust = arg_bool(args, "trust_local");
    if trust && manifest(&api, &sid).await.is_some_and(|m| m.get("source").and_then(Value::as_str) == Some("ai")) {
        trust = false;
    }
    let asked = fields([("plugin_id", json!(sid)), ("enabled", json!(arg_bool(args, "enabled"))), ("trust_local", json!(trust))]);
    let result = forward(api.clone(), "set_uefn_plugin_enabled", Route::Plugin, asked).await?;
    if truthy(&result["ok"]) {
        api.publish(vec![json!({"type": "uefn_plugins_changed"})]);
    } else if truthy(&result["needs_trust"]) {
        let plugin_id = Some(or_text(&result, "plugin_id")).filter(|id| !id.is_empty()).unwrap_or_else(|| sid.clone());
        api.publish(vec![json!({"type": "uefn_plugin_trust_request", "plugin_id": plugin_id, "source": or_text(&result, "source"), "detail": or_text(&result, "error")})]);
    }
    Ok(result)
}

/// Uninstall a plugin, else a standalone skill pack. Python's rule: `confirm=true` first.
async fn store_remove(args: &Value) -> Out {
    let sid = slug_of(args);
    if sid.is_empty() {
        return no_slug();
    }
    if !arg_bool(args, "confirm") {
        return Ok(json!({"ok": false, "error": "confirm=true required to uninstall", "slug": sid}));
    }
    let api = app()?;
    if manifest(&api, &sid).await.is_some() {
        let asked = fields([("plugin_id", json!(sid)), ("erase_data", json!(arg_bool(args, "erase_data")))]);
        let result = forward(api.clone(), "uninstall_uefn_plugin", Route::Plugin, asked).await?;
        if truthy(&result["ok"]) {
            api.publish(vec![json!({"type": "uefn_plugins_changed"})]);
        }
        return Ok(result);
    }
    // The skills area's own delete refuses bundled and plugin-owned packs, and says so.
    let gone = crate::skills::panel::delete_skill_pack(api.clone(), fields([("pack_id", json!(sid))])).await.map_err(|e| e.to_string())?;
    Ok(if truthy(&gone["ok"]) {
        json!({"ok": true, "slug": sid, "kind": "skill"})
    } else if gone.get("error").is_some_and(truthy) {
        json!({"ok": false, "error": gone["error"], "slug": sid})
    } else {
        json!({"ok": false, "error": format!("not installed as plugin or skill: {sid}")})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Value> {
        vec![
            json!({"slug": "blender", "name": "Blender", "kind": "plugin", "state": "installed", "categories": ["3D", "Plugins"], "tags": ["mesh"], "icon_data_url": "data:x"}),
            json!({"slug": "verse", "name": "Verse", "kind": "skill", "state": "available", "category": "skills", "description": "Write Verse"}),
            json!("not a row"),
        ]
    }

    #[test]
    fn search_filters_as_python_and_drops_icons() {
        let all = filter_items(&rows(), "", "", "", "");
        assert_eq!(all.len(), 2);
        assert!(all[0].get("icon_data_url").is_none());
        assert_eq!(filter_items(&rows(), "MESH", "", "", "")[0]["slug"], "blender");
        assert_eq!(filter_items(&rows(), "", "skills", "", "")[0]["slug"], "verse");
        assert_eq!(filter_items(&rows(), "", "3d", "plugin", "installed").len(), 1);
        assert!(filter_items(&rows(), "write", "", "plugin", "").is_empty());
    }

    #[test]
    fn categories_count_each_lowercased_and_sorted() {
        assert_eq!(categories(&rows()), vec![json!({"id": "3d", "count": 1}), json!({"id": "plugins", "count": 1}), json!({"id": "skills", "count": 1})]);
        assert_eq!(categories(&[json!({"kind": "Skill"})]), vec![json!({"id": "skill", "count": 1})]);
    }
}
