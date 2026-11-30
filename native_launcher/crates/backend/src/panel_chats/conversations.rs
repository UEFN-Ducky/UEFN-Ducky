//! `panel_chats/conversations.py` methods that need no running turn.
//! ponytail: only `set_muted` so far; create/apply-config/save-file stay Python until their
//! skills and catalog helpers move.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::store::chat_messages::Save;

/// Mute or unmute a chat or a group hub. Only stores the flag: its agent keeps running.
pub(super) async fn set_muted(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = args.get("conv_id").map(pystr).unwrap_or_default().trim().to_string();
    let muted = args.get("muted").is_some_and(truthy);
    let saved = async {
        let (who, chats) = (api.repos.who().await?, api.repos.chats().await?);
        let Some(project_id) = chats.conv_project_id(who.id.clone(), cid.clone()).await? else { return Ok(None) };
        let Some(Value::Object(mut doc)) = chats.conv_get(who.clone(), cid.clone(), Some(project_id.clone()), false).await? else {
            return Ok(None);
        };
        doc.remove("messages");
        doc.insert("muted".into(), json!(muted));
        let save = Save { project_id, doc: doc.clone(), messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who, save).await?;
        Ok::<_, crate::store::Error>(Some(doc))
    };
    let Some(doc) = saved.await.map_err(|e| e.0)? else { return Ok(json!({"ok": false, "error": "Conversation not found"})) };
    api.publish(vec![json!({"type": "chats_changed", "conv_id": doc["id"], "title": doc["title"], "folder_id": doc["folder_id"], "open": false})]);
    Ok(json!({"ok": true, "id": doc["id"], "muted": muted, "is_group": doc.get("is_group").is_some_and(truthy)}))
}
