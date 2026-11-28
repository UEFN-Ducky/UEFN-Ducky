//! The agents' chat tools (`backend/tools/panel/ducky_panel.py`): list, read, create,
//! rename, move and archive chats, on the sidebar's own methods.
//!
//! ponytail: `project` is not looked up: every chat is in one list, so another project's
//! chats are these. They need the app in this process (`island_host::app`); a bare tool
//! server answers that it isn't here.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::moves::subtree;
use super::{
    delete_conversation, delete_folder, for_teams, is_archive, list_conversations, list_folders, move_conversation, pystr, rename_conversation, sidebar, text, truthy, Api,
    Fields, Sidebar, ARCHIVE,
};
use crate::agent::turn::questions;
use crate::bridge::island_host;
use crate::store::pyjson::repr;
use crate::tools::core::{arg_bool, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

const MAX_MESSAGE_CHARS: usize = 8000;
const MAX_READ_MESSAGES: i64 = 80;

type Out = Result<Value, String>;

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

/// What the tool returned as JSON, or the error it raised.
fn answered(tool: &str, args: &Value, out: Out) -> Value {
    match out {
        Ok(value) => shown(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            })
        }) as Run)
    };
}

/// Register: the chat tools that run here.
pub fn tools() -> std::collections::HashMap<&'static str, Run> {
    std::collections::HashMap::from([
        tool!("ducky_list_chats", list_chats),
        tool!("ducky_read_chat", read_chat),
        tool!("ducky_create_chat", create_chat),
        tool!("ducky_rename_chat", rename_chat),
        tool!("ducky_move_chat", move_chat),
        tool!("ducky_archive_chats", archive_chats),
    ])
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
}

fn not_found(args: &Value) -> String {
    format!("Conversation not found: {}", repr(&json!(arg_str(args, "conv_id"))))
}

async fn message_count(sb: &Sidebar<'_>, conv_id: &str) -> Result<i64, String> {
    Ok(sb.chats.messages_range(sb.who.clone(), conv_id.to_string(), 0, Some(0)).await.map_err(super::failed)?.1)
}

async fn list_chats(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let folders: Vec<Value> = list_folders(api.clone(), Fields::new()).await?.as_array().into_iter().flatten()
        .map(|f| json!({"id": f["id"], "name": f["name"], "parent_id": f["parent_id"], "sort_order": f["sort_order"]}))
        .collect();
    let pick = fields([("folder_id", args.get("folder_id").cloned().unwrap_or(Value::Null))]);
    let rows = list_conversations(api.clone(), pick).await?;
    let sb = sidebar(&api).await?;
    let mut conversations = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        let id = pystr(&row["id"]);
        let count = message_count(&sb, &id).await?;
        conversations.push(json!({
            "id": id, "title": row["title"], "folder_id": row["folder_id"], "sort_order": row["sort_order"], "updated": row["updated"],
            "message_count": count, "ducky": row["ducky_name"], "parent_conv_id": row["parent_conv_id"], "archived": is_archive(&text(&row["folder_id"])),
        }));
    }
    Ok(json!({"folders": folders, "conversations": conversations}))
}

fn truncate(said: &str) -> String {
    if said.chars().count() <= MAX_MESSAGE_CHARS {
        return said.to_string();
    }
    said.chars().take(MAX_MESSAGE_CHARS - 1).collect::<String>() + "…"
}

/// `_serialize_messages`: what was said, and each tool call's name and status.
fn serialize<'a>(messages: impl Iterator<Item = &'a Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        let role = message.get("role").map(pystr).unwrap_or_default();
        let ts = message.get("ts").cloned().unwrap_or(Value::Null);
        if let Some(said) = message["content"].as_str().filter(|said| !said.trim().is_empty()) {
            out.push(json!({"role": role, "content": truncate(said), "ts": ts}));
            continue;
        }
        for block in message["blocks"].as_array().into_iter().flatten().filter(|block| block["type"] == "tool_call") {
            let named = |name: &str| block.get(name).cloned().unwrap_or(json!("?"));
            out.push(json!({"role": "tool", "name": named("name"), "status": named("status"), "ts": ts}));
        }
    }
    out
}

async fn read_chat(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let sb = sidebar(&api).await?;
    let conv_id = arg_str(args, "conv_id").trim().to_string();
    let Some(chat) = sb.chat(&conv_id).await? else { return Err(not_found(args)) };
    let count = message_count(&sb, &conv_id).await?;
    let (newest, _) = sb.chats.messages_range(sb.who.clone(), conv_id, (count - MAX_READ_MESSAGES).max(0), None).await.map_err(super::failed)?;
    let chat = Value::Object(chat);
    Ok(json!({"id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"], "messages": serialize(newest.iter().map(|(_, m)| m))}))
}

async fn create_chat(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let asked = fields([("folder_id", json!(arg_str(args, "folder_id"))), ("title", json!(arg_str(args, "title").trim()))]);
    let chat = Value::Object(for_teams::create_conversation(&api, &asked).await?);
    Ok(json!({"id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"]}))
}

async fn rename_chat(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let conv_id = arg_str(args, "conv_id").trim().to_string();
    rename_conversation(api.clone(), fields([("conv_id", json!(conv_id)), ("title", json!(arg_str(args, "title")))])).await?;
    let sb = sidebar(&api).await?;
    let Some(mut chat) = sb.chat(&conv_id).await? else { return Err(not_found(args)) };
    let seat = arg_str(args, "seat_name").trim().to_string();
    if !seat.is_empty() {
        chat.insert("ducky_name".into(), json!(seat));
        chat = sb.save_chat(chat, true).await?;
        // The group's roster shows the seat's new name too.
        let hub_id = text(chat.get("parent_conv_id").unwrap_or(&Value::Null)).trim().to_string();
        let hub = if hub_id.is_empty() { None } else { sb.chat(&hub_id).await? };
        if let Some(mut hub) = hub.filter(|hub| hub.get("is_group").is_some_and(truthy)) {
            let mut rows: Vec<Value> = hub.get("group_members").and_then(Value::as_array).into_iter().flatten().filter(|row| row.is_object()).cloned().collect();
            for row in rows.iter_mut().filter(|row| row["member_conv_id"] == conv_id.as_str()) {
                row["name"] = json!(seat);
                row["ducky_name"] = json!(seat);
            }
            hub.insert("group_members".into(), json!(rows));
            sb.save_chat(hub, true).await?;
        }
    }
    let chat = Value::Object(chat);
    Ok(json!({"id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"], "ducky_name": text(&chat["ducky_name"])}))
}

async fn move_chat(args: &Value, _who: &Value) -> Out {
    let folder_id = arg_str(args, "folder_id").trim().to_string();
    if is_archive(&folder_id) {
        return Err("Archiving asks the person first: use ducky_archive_chats.".into());
    }
    let api = app()?;
    let conv_id = arg_str(args, "conv_id").trim().to_string();
    // Its team, leader and parent follow the move (`sync_teams` inside).
    move_conversation(api.clone(), fields([("conv_id", json!(conv_id)), ("folder_id", json!(folder_id))])).await?;
    let Some(chat) = sidebar(&api).await?.chat(&conv_id).await? else { return Err(not_found(args)) };
    let chat = Value::Object(chat);
    Ok(json!({"id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"]}))
}

/// One Yes/No card in the caller's chat (`panel_plugin_data._confirm`): true only on an
/// explicit Yes. It waits as long as the person takes; a stop or a card that can't be
/// asked is a No.
pub(crate) async fn confirm(api: &Api, conv_id: &str, prompt: &str, title: &str) -> bool {
    let Ok(store) = api.repos.store().await else { return false };
    let question = json!({"id": "ok", "prompt": prompt, "options": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}], "required": true});
    let params: Map<String, Value> = fields([("questions", json!([question])), ("title", json!(title)), ("conv_id", json!(conv_id))]);
    let Ok((_, event, mut answer)) = questions::ask(store, api.repos.data_dir(), params).await else { return false };
    api.publish(vec![event]);
    let said = answer.wait_for(Option::is_some).await.ok().and_then(|said| said.clone()).unwrap_or_default();
    said_yes(&said)
}

fn said_yes(said: &Value) -> bool {
    !truthy(&said["skipped_all"]) && said["answers"]["ok"]["selected"].as_array().is_some_and(|picked| picked.iter().any(|id| id == "yes"))
}

fn ids(args: &Value, name: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let each = args.get(name).and_then(Value::as_array).into_iter().flatten().map(|id| pystr(id).trim().to_string());
    each.filter(|id| !id.is_empty() && seen.insert(id.clone())).collect()
}

/// The chats filed in these folders.
async fn held(sb: &Sidebar<'_>, inside: &HashSet<String>) -> Result<HashSet<String>, String> {
    Ok(sb.chats().await?.iter().filter(|chat| inside.contains(&text(&chat["folder_id"]))).map(|chat| pystr(&chat["id"])).collect())
}

/// `_chats_leaving_with`: the chat, what it started, and for a group all in its folder.
async fn leaving_with(sb: &Sidebar<'_>, chat: &Value) -> Result<HashSet<String>, String> {
    let id = pystr(&chat["id"]);
    let mut out: HashSet<String> = sb.descendants(&id).await?.into_iter().collect();
    out.insert(id.clone());
    if truthy(&chat["is_group"]) {
        let folders = sb.folders().await?;
        if let Some(own) = folders.iter().find(|folder| folder.group_hub_id == id) {
            out.extend(held(sb, &subtree(&folders, &own.id).into_iter().collect()).await?);
        }
    }
    Ok(out)
}

fn refused(message: String) -> Out {
    Ok(json!({"ok": false, "error": message}))
}

async fn archive_chats(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let sb = sidebar(&api).await?;
    let me = text(&who["conv_id"]).trim().to_string();
    let mut targets = Vec::new();
    for cid in ids(args, "conv_ids") {
        let Some(chat) = sb.chat(&cid).await? else { return refused(format!("Chat not found: {}", repr(&json!(cid)))) };
        let chat = Value::Object(chat);
        if !me.is_empty() && leaving_with(&sb, &chat).await?.contains(&me) {
            let name = Some(pystr(&chat["title"])).filter(|t| !t.is_empty()).unwrap_or(cid);
            return refused(format!("“{name}” holds this chat; archive it from the sidebar or move this chat out first."));
        }
        targets.push(chat);
    }
    let folder_ids = ids(args, "folder_ids");
    let folders = if folder_ids.is_empty() { Vec::new() } else { sb.folders().await? };
    let mut folder_targets = Vec::new();
    for fid in folder_ids {
        let Some(folder) = folders.iter().find(|folder| folder.id == fid).filter(|_| !is_archive(&fid)) else {
            return refused(format!("Folder not found: {}", repr(&json!(fid))));
        };
        let inside = held(&sb, &subtree(&folders, &fid).into_iter().collect()).await?;
        if !me.is_empty() && inside.contains(&me) {
            return refused(format!("“{}” holds this chat; move this chat out first.", folder.name));
        }
        folder_targets.push((folder.clone(), inside));
    }
    if targets.is_empty() && folder_targets.is_empty() {
        return refused("conv_ids and folder_ids are empty".into());
    }
    let mut names: Vec<String> = targets
        .iter()
        .map(|chat| {
            let title = Some(pystr(&chat["title"])).filter(|t| !t.is_empty()).unwrap_or_else(|| pystr(&chat["id"]).chars().take(8).collect());
            format!("“{title}”{}", if truthy(&chat["is_group"]) { " (group, with its duckies)" } else { "" })
        })
        .collect();
    names.extend(folder_targets.iter().map(|(folder, _)| format!("folder “{}” (with everything in it)", folder.name)));
    let delete = arg_bool(args, "delete");
    let (verb, note) = if delete { ("Delete", " This can't be undone.") } else { ("Archive", " You can restore them from Archive.") };
    if !confirm(&api, &me, &format!("{verb} {}?{note}", names.join(", ")), &format!("{verb} chats")).await {
        return refused(format!("The person said no: nothing was {}d.", verb.to_lowercase()));
    }
    for chat in &targets {
        let conv_id = json!(pystr(&chat["id"]));
        if delete {
            delete_conversation(api.clone(), fields([("conv_id", conv_id)])).await?;
        } else {
            move_conversation(api.clone(), fields([("conv_id", conv_id), ("folder_id", json!(ARCHIVE))])).await?;
        }
    }
    for (folder, inside) in &folder_targets {
        if !sb.folders().await?.iter().any(|known| known.id == folder.id) {
            continue; // already went with a folder or group above
        }
        delete_folder(api.clone(), fields([("folder_id", json!(folder.id)), ("archive_members", json!(true))])).await?;
        if delete {
            for cid in inside {
                if sb.chat(cid).await?.is_some() {
                    delete_conversation(api.clone(), fields([("conv_id", json!(cid))])).await?;
                }
            }
        }
    }
    let gone: Vec<Value> = targets.iter().map(|chat| json!(pystr(&chat["id"]))).collect();
    let mut out = json!({"ok": true});
    out[if delete { "deleted" } else { "archived" }] = json!(gone);
    if !folder_targets.is_empty() {
        out["folders"] = folder_targets.iter().map(|(folder, _)| json!(folder.id)).collect();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_yes_counts() {
        assert!(said_yes(&json!({"ok": true, "answers": {"ok": {"selected": ["yes"]}}})));
        assert!(!said_yes(&json!({"ok": true, "answers": {"ok": {"selected": ["no"]}}})));
        assert!(!said_yes(&json!({"ok": false, "skipped_all": true, "answers": {"ok": {"selected": ["yes"]}}})));
        assert!(!said_yes(&json!({"ok": false, "error": "Stopped by the person."})));
    }

    #[test]
    fn messages_read_as_pythons() {
        let long = "x".repeat(MAX_MESSAGE_CHARS + 5);
        let messages = [
            json!({"role": "user", "content": "hi", "ts": 1.5}),
            json!({"role": "assistant", "content": " ", "blocks": [{"type": "text", "text": "a"}, {"type": "tool_call", "name": "t"}]}),
            json!({"role": "assistant", "content": long}),
        ];
        let out = serialize(messages.iter());
        assert_eq!(out[0], json!({"role": "user", "content": "hi", "ts": 1.5}));
        assert_eq!(out[1], json!({"role": "tool", "name": "t", "status": "?", "ts": null}));
        let cut = out[2]["content"].as_str().unwrap();
        assert_eq!(cut.chars().count(), MAX_MESSAGE_CHARS);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn ids_are_trimmed_and_once_each() {
        assert_eq!(ids(&json!({"conv_ids": [" a", "a", "", "b"]}), "conv_ids"), vec!["a", "b"]);
        assert!(ids(&json!({}), "conv_ids").is_empty());
    }
}
