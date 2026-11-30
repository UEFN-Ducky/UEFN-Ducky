//! `panel_chats/conversations.py`: the methods whose helpers Rust has.
//! ponytail: create_conversation, apply_ducky_config, the skills selection, the ducky
//! catalog and custom Verse templates stay Python: their helpers (style normalizing,
//! `merge_selection`, the skill snapshot, the catalog, the template store's answers) are
//! not public in Rust yet.

use std::sync::Arc;

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::chat_messages::Save;
use crate::store::pyjson::{pystr, truthy};

fn store_err(e: crate::store::Error) -> String {
    e.0
}

/// The chat and its project, None when there is no such chat (`load_conversation`).
pub(super) async fn load(api: &Api, conv_id: &str, with_messages: bool) -> Result<Option<(String, Map<String, Value>)>, String> {
    let (who, chats) = (api.repos.who().await.map_err(store_err)?, api.repos.chats().await.map_err(store_err)?);
    let Some(project_id) = chats.conv_project_id(who.id.clone(), conv_id.to_string()).await.map_err(store_err)? else { return Ok(None) };
    let doc = chats.conv_get(who, conv_id.to_string(), Some(project_id.clone()), with_messages).await.map_err(store_err)?;
    Ok(doc.and_then(|d| d.as_object().cloned()).map(|d| (project_id, d)))
}

/// `save_conversation`: the chat's fields, and with `messages` its whole transcript.
pub(super) async fn save(api: &Api, project_id: &str, mut doc: Map<String, Value>, messages: Option<Vec<Value>>) -> Result<(), String> {
    let (who, chats) = (api.repos.who().await.map_err(store_err)?, api.repos.chats().await.map_err(store_err)?);
    doc.remove("messages");
    let save = Save { project_id: project_id.to_string(), doc, messages, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.map(|_| ()).map_err(store_err)
}

/// `notify_chats_changed(..., open_tab=False)`.
pub(super) fn chats_changed(api: &Api, doc: &Map<String, Value>) {
    let field = |k: &str| doc.get(k).cloned().unwrap_or(Value::Null);
    api.publish(vec![json!({"type": "chats_changed", "conv_id": field("id"), "title": field("title"), "folder_id": field("folder_id"), "open": false})]);
}

/// Mute or unmute a chat or a group hub. Only stores the flag: its agent keeps running.
pub(super) async fn set_muted(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = args.get("conv_id").map(pystr).unwrap_or_default().trim().to_string();
    let muted = args.get("muted").is_some_and(truthy);
    let Some((project_id, mut doc)) = load(&api, &cid, false).await? else { return Ok(json!({"ok": false, "error": "Conversation not found"})) };
    doc.insert("muted".into(), json!(muted));
    save(&api, &project_id, doc.clone(), None).await?;
    chats_changed(&api, &doc);
    Ok(json!({"ok": true, "id": doc["id"], "muted": muted, "is_group": doc.get("is_group").is_some_and(truthy)}))
}

/// A file attached to an answer on an agent's question card, saved in that chat.
pub(super) async fn save_chat_file(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let s = |k: &str| args.get(k).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let data = s("data_base64");
    let encoded = data.split_once(',').map_or(data.as_str(), |(_, rest)| rest);
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return Ok(json!({"ok": false, "error": "The file could not be read."}));
    };
    let fields = api.repos.settings().await.map_err(store_err)?.load_fields().await.map_err(store_err)?;
    let policy = match crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new()) {
        Ok(policy) => policy,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let name = if s("name").is_empty() { "file".to_string() } else { s("name") };
    Ok(crate::files::media::save_chat_file(&s("conv_id"), &name, &raw, &policy))
}
