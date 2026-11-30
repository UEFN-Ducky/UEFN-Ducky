//! The Duckies library panel methods (`panel_chats/profiles.py` over `agent_profiles.py`):
//! list, save, archive, copy and delete duckies, and rename the chats a renamed ducky still
//! names. Profiles are read through `api/chats/for_teams.rs` and written with
//! `store/duckies.rs`.
//!
//! ponytail: `get_agent_profile_editor_catalog` stays Python (skill packs, MCP plugins and
//! the plugin host's tool rows). The shipped templates are read here from the same file
//! `for_teams.rs` reads (Hand-off: its `SHIPPED` as `pub(crate)`, then use that).

use std::sync::{Arc, LazyLock};

use serde_json::{json, Map, Value};

use crate::api::chats::for_teams::{agent_profile, list_agent_profiles_available, normalize_profile};
use crate::api::{uuid4, Api};
use crate::store::chat_messages::Save;
use crate::store::duckies;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

pub const BLANK_PROFILE_ID: &str = "__blank__";
const PROFILE_FIELDS: [&str; 10] =
    ["name", "ducky_style", "ducky_personality", "when_to_use", "disabled_packs", "enabled_subskills", "disabled_tool_ids", "favorite_models", "tts_voice", "tts_speed"];

/// `_load_bundled_raw`: the shipped duckies as their templates (no edits).
static SHIPPED: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../ducky_app/frontend/bundled_agent_profiles.json")).unwrap_or_default();
    file["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = pystr(item.get("id")?).trim().to_string();
            let mut raw = item.as_object()?.clone();
            raw.extend([("id".to_string(), json!(id)), ("kind".into(), json!("bundled"))]);
            (!id.is_empty()).then(|| normalize_profile(&Value::Object(raw), true))
        })
        .collect()
});

fn shipped(id: &str) -> bool {
    SHIPPED.iter().any(|t| t["id"] == id)
}

fn kind(id: &str) -> String {
    if shipped(id) { "bundled" } else { "custom" }.into()
}

fn failed(e: crate::store::Error) -> String {
    e.0
}

fn id_arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

/// `_library`: (profile, archived), shipped first, then custom in the order made.
async fn library(api: &Api) -> Result<Vec<(Value, bool)>, String> {
    let (store, who) = (api.repos.store().await.map_err(failed)?, api.repos.who().await.map_err(failed)?);
    let rows = duckies::list_all(store, who, true).await.map_err(failed)?;
    let archived = |id: &Value| rows.iter().rfind(|row| row["id"] == *id).is_some_and(|row| truthy(&row["archived"]));
    Ok(list_agent_profiles_available(api).await?.into_iter().map(|p| {
        let a = archived(&p["id"]);
        (p, a)
    }).collect())
}

async fn archived_ids(api: &Api) -> Result<Vec<Value>, String> {
    Ok(library(api).await?.into_iter().filter(|(_, archived)| *archived).map(|(p, _)| p["id"].clone()).collect())
}

/// `list_agent_profiles` (the panel's): the library, its Archive and the shipped templates.
pub async fn list_agent_profiles(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let (archived, kept): (Vec<_>, Vec<_>) = library(&api).await?.into_iter().partition(|(_, archived)| *archived);
    Ok(json!({
        "profiles": kept.into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
        "archived_profiles": archived.into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
        "template_profiles": *SHIPPED,
        "blank_profile_id": BLANK_PROFILE_ID,
    }))
}

/// Move a library ducky into Archive; its chats stay where they are.
pub async fn archive_agent_profile(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = id_arg(&args, "profile_id");
    if pid.is_empty() || pid == BLANK_PROFILE_ID {
        return Err("profile_id is required".into());
    }
    let Some((profile, archived)) = library(&api).await?.into_iter().find(|(p, _)| p["id"] == pid.as_str()) else {
        return Err(format!("Profile not found: {}", pystr(args.get("profile_id").unwrap_or(&Value::Null))));
    };
    if !archived {
        let (store, who) = (api.repos.store().await.map_err(failed)?, api.repos.who().await.map_err(failed)?);
        duckies::set_archived(store, who, pid.clone(), kind(&pid), true).await.map_err(failed)?;
    }
    Ok(json!({"ok": true, "profile": profile}))
}

pub async fn unarchive_agent_profile(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = id_arg(&args, "profile_id");
    let shown = pystr(args.get("profile_id").unwrap_or(&Value::Null));
    if pid.is_empty() {
        return Err("profile_id is required".into());
    }
    if !archived_ids(&api).await?.contains(&json!(pid)) {
        return Err(format!("Profile is not archived: {shown}"));
    }
    let (store, who) = (api.repos.store().await.map_err(failed)?, api.repos.who().await.map_err(failed)?);
    duckies::set_archived(store, who, pid.clone(), kind(&pid), false).await.map_err(failed)?;
    let profile = agent_profile(&api, &pid).await?.ok_or_else(|| format!("Profile not found: {shown}"))?;
    Ok(json!({"ok": true, "profile": profile}))
}

/// `delete_agent_profile`: a shipped ducky goes to Archive first and only a second delete
/// takes it out; a custom one is marked deleted. The row always stays.
pub async fn delete_agent_profile(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = id_arg(&args, "profile_id");
    if pid.is_empty() {
        return Err("profile_id is required".into());
    }
    if shipped(&pid) && !archived_ids(&api).await?.contains(&json!(pid)) {
        archive_agent_profile(Arc::clone(&api), args).await?;
        return Ok(json!({"ok": true}));
    }
    let (store, who) = (api.repos.store().await.map_err(failed)?, api.repos.who().await.map_err(failed)?);
    if !duckies::set_deleted(store, who, pid.clone(), true, kind(&pid)).await.map_err(failed)? && !shipped(&pid) {
        return Err(format!("Profile not found: {}", pystr(args.get("profile_id").unwrap_or(&Value::Null))));
    }
    Ok(json!({"ok": true}))
}

/// `save_agent_profile` (agent_profiles.py): a custom ducky, a new id when it has none.
async fn save_custom(api: &Api, profile: &Value) -> Result<Value, String> {
    let mut raw = normalize_profile(profile, false);
    let mut pid = pystr(&raw["id"]).trim().to_string();
    if shipped(&pid) {
        return Err("Bundled profiles cannot be saved as custom — use save_agent_profile_override".into());
    }
    if pid.is_empty() {
        pid = uuid4();
        raw["id"] = json!(pid);
    }
    raw["kind"] = json!("custom");
    let (store, who) = (api.repos.store().await.map_err(failed)?, api.repos.who().await.map_err(failed)?);
    duckies::save(store, who, pid, "custom".into(), raw.clone()).await.map_err(failed)?;
    Ok(raw)
}

/// `_profile_name`: the ducky's name before an edit ('' for a new one).
async fn profile_name(api: &Api, id: &str) -> String {
    if id.is_empty() {
        return String::new();
    }
    agent_profile(api, id).await.ok().flatten().map(|p| pystr(&p["name"]).trim().to_string()).unwrap_or_default()
}

pub async fn save_agent_profile(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some(profile) = args.get("profile").filter(|p| p.is_object()) else { return Err("profile must be an object".into()) };
    let old = profile_name(&api, pystr(profile.get("id").unwrap_or(&Value::Null)).as_str()).await;
    let saved = save_custom(&api, profile).await?;
    sync_chats_for_profile(&api, &saved, &old).await;
    Ok(json!({"ok": true, "profile": saved}))
}

/// The person's edits to a shipped ducky, over the ones it had.
pub async fn save_agent_profile_override(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some(patch) = args.get("patch").and_then(Value::as_object) else { return Err("patch must be an object".into()) };
    let raw_id = args.get("bundled_id").map(pystr).unwrap_or_default();
    let bid = raw_id.trim().to_string();
    let old = profile_name(&api, &raw_id).await;
    if !shipped(&bid) {
        return Err(format!("Not a bundled profile: {raw_id}"));
    }
    let (store, who) = (api.repos.store().await.map_err(failed)?, api.repos.who().await.map_err(failed)?);
    let row = duckies::get(store, who.clone(), bid.clone()).await.map_err(failed)?;
    let mut merged = row.filter(|row| row["kind"] == "bundled").and_then(|row| row["data"].as_object().cloned()).unwrap_or_default();
    merged.extend(patch.iter().filter(|(k, _)| PROFILE_FIELDS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())));
    // A bloated list heals itself on the next save.
    for key in ["enabled_packs", "tool_ids", "favorite_models"] {
        if let Some(Value::Array(items)) = merged.get(key) {
            let mut kept: Vec<String> = Vec::new();
            for item in items.iter().map(pystr) {
                if !kept.contains(&item) {
                    kept.push(item);
                }
            }
            merged.insert(key.into(), json!(kept));
        }
    }
    duckies::save(store, who, bid.clone(), "bundled".into(), Value::Object(merged)).await.map_err(failed)?;
    let saved = agent_profile(&api, &bid).await?.ok_or_else(|| format!("Not a bundled profile: {raw_id}"))?;
    sync_chats_for_profile(&api, &saved, &old).await;
    Ok(json!({"ok": true, "profile": saved}))
}

/// `_dedupe_profile_name`: "X Copy", "X Copy 2", … against the library (Archive left out).
async fn free_name(api: &Api, base: &str) -> Result<String, String> {
    let taken: Vec<String> = library(api).await?.into_iter().filter(|(_, a)| !a).map(|(p, _)| pystr(&p["name"]).trim().to_lowercase()).collect();
    let base = Some(base.trim()).filter(|b| !b.is_empty()).unwrap_or("Untitled");
    if !taken.contains(&base.to_lowercase()) {
        return Ok(base.to_string());
    }
    let n = (2..).find(|n| !taken.contains(&format!("{base} {n}").to_lowercase())).unwrap_or(2);
    Ok(format!("{base} {n}"))
}

/// A copy of any ducky (edits applied) as a new custom one.
pub async fn duplicate_agent_profile(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let raw_id = args.get("profile_id").map(pystr).unwrap_or_default();
    let Some(source) = agent_profile(&api, &raw_id).await? else { return Err(format!("Profile not found: {raw_id}")) };
    let mut raw: Fields = PROFILE_FIELDS.iter().map(|k| (k.to_string(), source[*k].clone())).collect();
    let name = if truthy(&source["name"]) { pystr(&source["name"]) } else { "Untitled".into() };
    raw.insert("name".into(), json!(free_name(&api, &format!("{name} Copy")).await?));
    raw.insert("id".into(), json!(uuid4()));
    raw.insert("kind".into(), json!("custom"));
    Ok(json!({"ok": true, "profile": save_custom(&api, &Value::Object(raw)).await?}))
}

/// `_sync_chats_for_profile`: a renamed ducky renames the chats still called by its old
/// name (and its numbered copies, "Verse Coder 2"); seats named by role keep theirs.
async fn sync_chats_for_profile(api: &Api, profile: &Value, old: &str) {
    let (pid, name, old) = (pystr(&profile["id"]).trim().to_string(), pystr(&profile["name"]).trim().to_string(), old.trim());
    if pid.is_empty() || name.is_empty() || old.is_empty() || old == name {
        return;
    }
    let renamed = async {
        let (who, chats) = (api.repos.who().await?, api.repos.chats().await?);
        let mut events = Vec::new();
        for (project_id, chat) in chats.conv_list_all_projects(who.clone(), false).await? {
            let Some(mut doc) = chat.as_object().cloned() else { continue };
            if doc.get("profile_id").map(pystr).unwrap_or_default().trim() != pid {
                continue;
            }
            let current = doc.get("ducky_name").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
            let Some(suffix) = current.strip_prefix(old).map(str::to_string) else { continue };
            if !suffix.is_empty() && !(suffix.trim().chars().all(|c| c.is_numeric()) && !suffix.trim().is_empty()) {
                continue;
            }
            doc.remove("messages");
            doc.insert("ducky_name".into(), json!(format!("{name}{suffix}")));
            let save = Save { project_id, doc: doc.clone(), messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
            chats.conv_save(who.clone(), save).await?;
            events.push(json!({"type": "chats_changed", "conv_id": doc["id"], "title": doc["title"], "folder_id": doc["folder_id"], "open": false}));
        }
        Ok::<_, crate::store::Error>(events)
    };
    match renamed.await {
        Ok(events) => api.publish(events),
        Err(error) => eprintln!("sync chats for profile {pid} failed: {}", error.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_templates_load() {
        assert!(!SHIPPED.is_empty() && SHIPPED.iter().all(|t| t["kind"] == "bundled"));
        assert_eq!(kind(&pystr(&SHIPPED[0]["id"])), "bundled");
        assert_eq!(kind("mine"), "custom");
    }
}
