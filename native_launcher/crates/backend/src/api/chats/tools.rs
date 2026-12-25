//! The agents' chat tools (`backend/tools/panel/ducky_panel.py`): list, read, create,
//! rename, move and archive chats, on the sidebar's own methods; what is in the Archive;
//! and every project Ducky knows.
//!
//! ponytail: `project` is not looked up: every chat is in one list, so another project's
//! chats are these. They need the app in this process (`island_host::app`); a bare tool
//! server answers that it isn't here.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use super::for_teams::archived_profiles;
use super::moves::subtree;
use crate::agent::teams::seat_accounts;
use crate::api::project_paths::{documents_dir, normalize, project_slug, Known, UEFN};
use super::{
    delete_conversation, delete_folder, for_teams, is_archive, list_conversations, list_folders, move_conversation, pystr, rename_conversation, sidebar, text, truthy, Api,
    Fields, Sidebar, ARCHIVE,
};
use crate::bridge::island_host;
use crate::store::pyjson::{dumps, repr};
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

const MAX_MESSAGE_CHARS: usize = 8000;
const MAX_READ_MESSAGES: i64 = 80;
const MAX_TOOL_ARGS_CHARS: usize = 2000;
/// A search answers this many hits, newest first, each this many characters each side of it.
const MAX_HITS: usize = 30;
const SNIPPET_CHARS: usize = 300;
/// Rows a search decodes at a time, and how long it may take: `ducky_read_chat` is a quick
/// read (`mcp::limits`); a longer chat answers where it stopped (`searched_to`).
const SEARCH_BATCH: i64 = 200;
const SEARCH_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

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
        tool!("ducky_list_archive", list_archive),
        tool!("ducky_list_projects", list_projects),
        tool!("ducky_memory_overview", memory_overview),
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
    clip(said, MAX_MESSAGE_CHARS)
}

/// `_truncate_text(text, limit)`.
fn clip(said: &str, max: usize) -> String {
    if said.chars().count() <= max {
        return said.to_string();
    }
    said.chars().take(max - 1).collect::<String>() + "…"
}

/// `_tool_result_text`: what a tool call answered, as text.
fn tool_result(block: &Value) -> String {
    match &block["result"]["data"] {
        Value::String(data) if !data.is_empty() => data.clone(),
        _ => block["llm_content"].as_str().map(str::to_string).filter(|t| !t.is_empty()).unwrap_or_else(|| dumps(&block["result"])),
    }
}

/// `_serialize_rows`: paging back, each row with its `index`, its text, and each tool call with
/// its arguments and result.
fn serialize_rows(rows: &[(i64, Value)]) -> Vec<Value> {
    let mut out = Vec::new();
    for (index, message) in rows {
        let ts = message.get("ts").cloned().unwrap_or(Value::Null);
        if let Some(said) = message["content"].as_str().filter(|said| !said.trim().is_empty()) {
            out.push(json!({"index": index, "role": message.get("role").map(pystr).unwrap_or_default(), "content": truncate(said), "ts": ts}));
        }
        for block in message["blocks"].as_array().into_iter().flatten().filter(|block| block["type"] == "tool_call") {
            let named = |name: &str| block.get(name).cloned().unwrap_or(json!("?"));
            out.push(json!({
                "index": index, "role": "tool", "name": named("name"), "status": named("status"),
                "arguments": clip(&dumps(&block["arguments"]), MAX_TOOL_ARGS_CHARS), "result": clip(&tool_result(block), MAX_MESSAGE_CHARS), "ts": ts,
            }));
        }
    }
    out
}

/// `_message_fields`: what a search reads of one message, `(where, text)`.
fn message_fields(message: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(said) = message["content"].as_str().filter(|said| !said.is_empty()) {
        out.push(("content".to_string(), said.to_string()));
    }
    for block in message["blocks"].as_array().into_iter().flatten() {
        let kind = block["type"].as_str().unwrap_or_default().to_string();
        if kind == "tool_call" {
            let name = block["name"].as_str().unwrap_or_default();
            out.push((format!("tool {name} arguments"), format!("{name} {}", dumps(&block["arguments"]))));
            out.push((format!("tool {name} result"), tool_result(block)));
        } else if let Some(text) = block["text"].as_str().filter(|text| !text.is_empty()) {
            out.push((kind, text.to_string()));
        }
    }
    out
}

/// `_snippet`: the first case-insensitive `needle` in `text`, with [`SNIPPET_CHARS`] each side.
fn snippet(text: &str, needle: &[char]) -> Option<String> {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let chars: Vec<char> = text.chars().collect();
    if needle.is_empty() || needle.len() > chars.len() {
        return None;
    }
    let at = (0..=chars.len() - needle.len()).find(|&i| chars[i..i + needle.len()].iter().zip(needle).all(|(a, b)| lower(*a) == *b))?;
    let (from, to) = (at.saturating_sub(SNIPPET_CHARS), (at + needle.len() + SNIPPET_CHARS).min(chars.len()));
    let (head, tail) = (if from > 0 { "…" } else { "" }, if to < chars.len() { "…" } else { "" });
    Some(format!("{head}{}{tail}", chars[from..to].iter().collect::<String>()))
}

/// `_search_rows`: the messages before `before` that say `query`, newest first, and the lowest
/// index searched (the search stops at [`MAX_HITS`] or [`SEARCH_BUDGET`]).
async fn search_rows(sb: &Sidebar<'_>, conv_id: &str, query: &str, before: i64) -> Result<(Vec<Value>, i64), String> {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let needle: Vec<char> = query.chars().map(lower).collect();
    let began = std::time::Instant::now();
    let (mut hits, mut stop) = (Vec::new(), before);
    while stop > 0 && hits.len() < MAX_HITS && began.elapsed() < SEARCH_BUDGET {
        let start = (stop - SEARCH_BATCH).max(0);
        let (rows, _) = sb.chats.messages_range(sb.who.clone(), conv_id.to_string(), start, Some(stop)).await.map_err(super::failed)?;
        for (index, message) in rows.iter().rev() {
            if hits.len() == MAX_HITS {
                return Ok((hits, index + 1));
            }
            for (place, text) in message_fields(message) {
                if let Some(found) = snippet(&text, &needle) {
                    let role = if place.starts_with("tool ") { "tool".to_string() } else { message.get("role").map(pystr).unwrap_or_default() };
                    hits.push(json!({"index": index, "role": role, "where": place, "snippet": found, "ts": message.get("ts").cloned().unwrap_or(Value::Null)}));
                    break;
                }
            }
        }
        stop = start;
    }
    Ok((hits, stop.max(0)))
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

/// The newest messages; `before`: the ones before that index, with their tool calls' arguments
/// and results; `query`: a search of the whole chat (`ducky_panel.ducky_read_chat`).
async fn read_chat(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let sb = sidebar(&api).await?;
    let conv_id = arg_str(args, "conv_id").trim().to_string();
    let Some(chat) = sb.chat(&conv_id).await? else { return Err(not_found(args)) };
    let count = message_count(&sb, &conv_id).await?;
    let chat = Value::Object(chat);
    let mut out = json!({"id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"]});
    let query = arg_str(args, "query").trim().to_string();
    let before = if args.get("before").is_some_and(|v| !v.is_null()) { arg_int(args, "before")? } else { -1 };
    if query.is_empty() && before < 0 {
        let (newest, _) = sb.chats.messages_range(sb.who.clone(), conv_id, (count - MAX_READ_MESSAGES).max(0), None).await.map_err(super::failed)?;
        out["messages"] = json!(serialize(newest.iter().map(|(_, m)| m)));
        return Ok(out);
    }
    let before = if before < 0 { count } else { before.min(count) };
    out["total"] = json!(count);
    if query.is_empty() {
        let (rows, _) = sb.chats.messages_range(sb.who.clone(), conv_id, (before - MAX_READ_MESSAGES).max(0), Some(before)).await.map_err(super::failed)?;
        out["messages"] = json!(serialize_rows(&rows));
        return Ok(out);
    }
    let (hits, searched_to) = search_rows(&sb, &conv_id, &query, before).await?;
    out["hits"] = json!(hits);
    out["searched_to"] = json!(searched_to);
    Ok(out)
}

async fn create_chat(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let mut asked = fields([("folder_id", json!(arg_str(args, "folder_id"))), ("title", json!(arg_str(args, "title").trim()))]);
    let (ducky, model, account) = (arg_str(args, "ducky").trim().to_string(), arg_str(args, "model").trim().to_string(), arg_str(args, "account").trim().to_string());
    let thinking = {
        let t = arg_str(args, "thinking").trim().to_string();
        if t.is_empty() { arg_str(args, "effort").trim().to_string() } else { t }
    };
    if ducky.is_empty() && model.is_empty() && account.is_empty() && thinking.is_empty() {
        let chat = Value::Object(for_teams::create_conversation(&api, &asked).await?);
        return Ok(json!({"id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"]}));
    }
    // A chat for a ducky, model, or thinking level never starts bare: an unknown one is refused before any chat exists.
    let profile = if ducky.is_empty() {
        None
    } else {
        Some(crate::agent::teams::tools::resolve_ducky_profile(&api, &ducky).await?.ok_or_else(|| format!("No ducky named {}. Call ducky_list_duckies to see available duckies.", crate::store::pyjson::repr(&json!(ducky))))?)
    };
    asked.extend(crate::agent::teams::seats::chat_fields(&api, profile.as_ref(), &model, &thinking).await?);
    let named = |key: &str| asked.get(key).map(text).unwrap_or_default();
    let backend = seat_accounts::provider(&named("coding_agent"), &named("provider"));
    let account = seat_accounts::choose(&backend, &account).await?;
    let chat = Value::Object(for_teams::create_conversation(&api, &asked).await?);
    let mut out = json!({
        "id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"],
        "ducky_name": chat.get("ducky_name").cloned().unwrap_or(json!("")), "coding_agent": chat["coding_agent"], "model": chat["model"],
    });
    if !thinking.is_empty() {
        out["thinking"] = json!(crate::agent::turn::extras::normalize_thinking_effort(&named("thinking_effort")));
    }
    if let Some((id, name)) = account {
        seat_accounts::assign(&api, &backend, &pystr(&chat["id"]), &id).await?;
        out["account"] = json!(name);
    }
    Ok(out)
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
    let question = json!({"id": "ok", "prompt": prompt, "options": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}], "required": true});
    let Ok(cleaned) = crate::tools::panel::ask::normalize(&json!([question])) else { return false };
    // The windows' broker: the one the panel answers.
    said_yes(&crate::tools::panel::ask::ask(api, cleaned, title, conv_id).await)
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

/// `archive_tree`: archived chats as a tree, each group with what was archived with it
/// under `inside`.
fn archive_tree(rows: &[Value]) -> Vec<Value> {
    let ids: HashSet<String> = rows.iter().map(|row| pystr(&row["id"])).collect();
    let mut kids: HashMap<String, Vec<&Value>> = HashMap::new();
    for row in rows {
        let parent = pystr(&row["parent_conv_id"]);
        if !parent.is_empty() && parent != pystr(&row["id"]) && ids.contains(&parent) {
            kids.entry(parent).or_default().push(row);
        }
    }
    fn node(row: &Value, kids: &HashMap<String, Vec<&Value>>, seen: &mut HashSet<String>) -> Value {
        let id = pystr(&row["id"]);
        seen.insert(id.clone());
        let mut inside = Vec::new();
        for kid in kids.get(&id).into_iter().flatten() {
            if !seen.contains(&pystr(&kid["id"])) {
                inside.push(node(kid, kids, seen));
            }
        }
        let count: i64 = inside.iter().map(|n| 1 + n["inside_count"].as_i64().unwrap_or(0)).sum();
        let mut out = row.clone();
        out["inside_count"] = json!(count);
        out["inside"] = json!(inside);
        out
    }
    let children: HashSet<String> = kids.values().flatten().map(|kid| pystr(&kid["id"])).collect();
    let mut seen = HashSet::new();
    let mut out: Vec<Value> = rows.iter().filter(|row| !children.contains(&pystr(&row["id"]))).map(|row| node(row, &kids, &mut seen)).collect();
    // A parent loop (a group archived inside its own ducky) has no root: list it anyway,
    // or the badge counts chats the Archive never shows.
    for row in rows {
        if !seen.contains(&pystr(&row["id"])) {
            out.push(node(row, &kids, &mut seen));
        }
    }
    out
}

/// What is in the Archive: its chats as a tree and the archived ducky profiles.
/// ponytail: newest first, as the sidebar lists chats.
async fn list_archive(_args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let sb = sidebar(&api).await?;
    let mut chats: Vec<Value> = sb.chats().await?.into_iter().filter(|chat| is_archive(&text(&chat["folder_id"]))).collect();
    chats.sort_by(|a, b| b["updated"].as_f64().unwrap_or(0.0).total_cmp(&a["updated"].as_f64().unwrap_or(0.0)));
    let rows: Vec<Value> = chats
        .iter()
        .map(|chat| json!({"id": chat["id"], "title": chat["title"], "is_group": truthy(&chat["is_group"]), "updated": chat["updated"], "parent_conv_id": text(&chat["parent_conv_id"]).trim()}))
        .collect();
    let profiles: Vec<Value> = archived_profiles(&api).await?.iter().map(|p| json!({"id": p["id"], "name": p["name"], "kind": p["kind"]})).collect();
    Ok(json!({"chat_count": rows.len(), "chats": archive_tree(&rows), "profiles": profiles}))
}

/// `project_flavor`: what a project is, for its icon.
// ponytail: one top-level listing per project on the async worker; spawn_blocking if lists grow
#[allow(clippy::disallowed_methods)]
pub(crate) fn flavor(known: &Known, root: &str) -> &'static str {
    if root.trim().is_empty() {
        return "";
    }
    if known.kind(root) == UEFN {
        return UEFN;
    }
    let path = Path::new(root);
    let names: Vec<String> = std::fs::read_dir(path).into_iter().flatten().flatten().filter(|e| e.path().is_file()).map(|e| e.file_name().to_string_lossy().to_lowercase()).collect();
    let ends = |suffix: &str| names.iter().any(|name| name.ends_with(suffix));
    let markers = ["default.project.json", "wally.toml", "aftman.toml", "rokit.toml", "foreman.toml"];
    if markers.iter().any(|m| path.join(m).is_file()) || ends(".rbxl") || ends(".rbxlx") {
        "roblox"
    } else if ends(".uproject") {
        "unreal"
    } else if path.join("Assets").is_dir() && path.join("ProjectSettings").is_dir() {
        "unity"
    } else if path.join("project.godot").is_file() {
        "godot"
    } else {
        "folder"
    }
}

fn project_row(known: &Known, path: &str, active: bool) -> Value {
    let name = Some(crate::api::file_kinds::file_name(path)).filter(|n| !n.is_empty()).unwrap_or_else(|| path.to_string());
    // ponytail: no `mount` yet: `project_paths::island_mount_name` is private there.
    json!({"path": path, "name": name, "slug": project_slug(path), "active": active, "kind": known.kind(path), "flavor": flavor(known, path)})
}

/// `list_panel_projects`: the opened projects newest first, then the islands on disk; the
/// selected one first when it is neither.
pub(crate) fn project_rows(known: &Known, current: &str) -> Vec<Value> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for path in known.roots() {
        let norm = normalize(&path);
        if norm.is_empty() || seen.contains(&norm) {
            continue;
        }
        out.push(project_row(known, &norm, norm == current));
        seen.push(norm);
    }
    if !current.is_empty() && !seen.iter().any(|s| s == current) {
        out.insert(0, project_row(known, current, true));
    }
    out
}

async fn list_projects(_args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let (settings, mut known) = crate::api::project_files::known(&api).await?;
    let root = if truthy(settings.get("uefn_project_root")) { pystr(settings.get("uefn_project_root")) } else { String::new() };
    let rows = tokio::task::spawn_blocking(move || {
        known.documents = documents_dir();
        project_rows(&known, &normalize(&root))
    });
    Ok(json!({"projects": rows.await.map_err(|stopped| stopped.to_string())?}))
}

const OVERVIEW_MAX_CHATS: usize = 20;
const OVERVIEW_MAX_ENTRIES: usize = 30;

/// `ducky_memory_overview`: every project's memory index (no bodies) and the newest chats.
async fn memory_overview(args: &Value, who: &Value) -> Out {
    let listed = list_projects(args, who).await?;
    let store = crate::tools::core::REPOS.store().await.map_err(|e| e.0)?;
    let mut projects = Vec::new();
    for row in listed["projects"].as_array().into_iter().flatten() {
        let path = pystr(&row["path"]);
        let mut entry = json!({"name": row["name"], "path": path, "active": truthy(&row["active"])});
        // A broken project must not sink the survey.
        match crate::skills::memory::list_entries(store, &path).await {
            Ok(entries) => {
                let index: Vec<Value> = entries.iter().take(OVERVIEW_MAX_ENTRIES)
                    .map(|e| json!({"name": e["name"], "description": e["description"], "updated": e["updated"]}))
                    .collect();
                entry["memory"] = json!({"count": entries.len(), "index": index});
            }
            Err(e) => entry["memory_error"] = json!(e),
        }
        projects.push(entry);
    }
    let mut out = json!({"projects": projects});
    if args.get("include_chats").is_none_or(truthy) {
        match list_conversations(app()?, fields([("folder_id", Value::Null)])).await {
            Ok(rows) => {
                let mut chats: Vec<Value> = rows.as_array().into_iter().flatten()
                    .map(|c| json!({"id": c["id"], "title": c["title"], "updated": c["updated"]})).collect();
                chats.sort_by(|a, b| b["updated"].as_f64().unwrap_or(0.0).total_cmp(&a["updated"].as_f64().unwrap_or(0.0)));
                chats.truncate(OVERVIEW_MAX_CHATS);
                out["chats"] = json!(chats);
            }
            Err(e) => out["chats_error"] = json!(e),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_nests_what_left_with_a_group() {
        let row = |id: &str, parent: &str| json!({"id": id, "parent_conv_id": parent});
        let tree = archive_tree(&[row("g", ""), row("a", "g"), row("b", "a"), row("x", "gone"), row("l1", "l2"), row("l2", "l1")]);
        let ids: Vec<String> = tree.iter().map(|n| pystr(&n["id"])).collect();
        assert_eq!(ids, vec!["g", "x", "l1"]);
        assert_eq!(tree[0]["inside_count"], 2);
        assert_eq!(tree[0]["inside"][0]["inside"][0]["id"], "b");
        assert_eq!(tree[2]["inside"][0]["id"], "l2");
    }

    #[test]
    fn projects_are_listed_once_with_the_selected_one_marked() {
        let dir = std::env::temp_dir().join(format!("ducky-projects-{}", crate::api::uuid4()));
        let (repo, godot) = (dir.join("Repo"), dir.join("Game"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&godot).unwrap();
        std::fs::write(godot.join("project.godot"), "").unwrap();
        let (repo, godot) = (normalize(&repo.to_string_lossy()), normalize(&godot.to_string_lossy()));
        let known = Known { opened: vec![repo.clone(), godot.clone(), repo.clone()], documents: dir.join("Docs"), ..Known::default() };
        let rows = project_rows(&known, &godot);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0]["name"].clone(), rows[0]["active"].clone(), rows[0]["kind"].clone()), (json!("Repo"), json!(false), json!("folder")));
        assert_eq!((rows[1]["active"].clone(), rows[1]["flavor"].clone()), (json!(true), json!("godot")));
        assert_eq!(project_rows(&known, "").len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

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
    fn a_search_finds_text_and_tool_results_and_paging_shows_both() {
        let tool = json!({"type": "tool_call", "name": "workspace_read_file", "status": "success",
                          "arguments": {"path": "a.py"}, "result": {"ok": true, "data": format!("{}SECRET_42 tail", "x".repeat(900))}});
        let message = json!({"role": "assistant", "content": "Done.", "ts": 2.0, "blocks": [{"type": "text", "text": "Reading a.py"}, tool]});
        let fields = message_fields(&message);
        let places: Vec<&str> = fields.iter().map(|(place, _)| place.as_str()).collect();
        assert_eq!(places, ["content", "text", "tool workspace_read_file arguments", "tool workspace_read_file result"]);
        let needle: Vec<char> = "secret_42".chars().collect();
        let found = snippet(&fields[3].1, &needle).unwrap();
        // The hit with SNIPPET_CHARS before it (cut: "…") and the rest after it.
        assert!(found.starts_with('…') && found.ends_with("SECRET_42 tail"), "{found}");
        assert_eq!(found.chars().count(), 1 + SNIPPET_CHARS + "SECRET_42 tail".len());
        assert!(snippet("nothing here", &needle).is_none() && snippet("short", &[]).is_none());
        let rows = serialize_rows(&[(7, message)]);
        assert_eq!((rows[0]["index"].clone(), rows[0]["content"].clone()), (json!(7), json!("Done.")));
        assert_eq!((rows[1]["role"].clone(), rows[1]["arguments"].clone()), (json!("tool"), json!("{\"path\": \"a.py\"}")));
        assert!(rows[1]["result"].as_str().unwrap().ends_with("SECRET_42 tail"));
    }

    #[test]
    fn ids_are_trimmed_and_once_each() {
        assert_eq!(ids(&json!({"conv_ids": [" a", "a", "", "b"]}), "conv_ids"), vec!["a", "b"]);
        assert!(ids(&json!({}), "conv_ids").is_empty());
    }
}
