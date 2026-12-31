//! What the teams code (`group_invite`, `group_seat_profile`, `post_team_message`,
//! `group_members`) uses from the sidebar's chats: a new chat, a member put on its
//! group's project, a roster rebuilt from the group's folder, the ducky profiles, and the
//! notes a group chat shows (`chats/conversations.py`, `chats/groups.py`,
//! `group_orchestrator.py`, `agent_profiles.py`).

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

pub(crate) use super::teams::member;
use super::{float, normalise, now, pystr, sidebar, text, truthy, uuid4, Api, Fields, Folder, Save, ONE_LIST};
use crate::store::duckies;

/// The folders a member's full-path lane may be in (the person's projects): [`member`]'s `roots`.
pub(crate) async fn lane_roots(api: &Api) -> Result<Vec<String>, String> {
    crate::api::project_files::lane_roots(api).await
}

fn trimmed(args: &Fields, name: &str) -> String {
    args.get(name).map(text).unwrap_or_default().trim().to_string()
}

/// The order of a new chat right after `anchor`, and the chats that move down to make room.
/// `siblings` are the folder's chats `(id, sort order)` as the list shows them.
fn order_after(siblings: &[(String, f64)], anchor: &str) -> Option<(f64, Vec<(String, f64)>)> {
    let at = siblings.iter().position(|(id, _)| id == anchor)?;
    let order = siblings[at].1;
    let rest = &siblings[at + 1..];
    match rest.first() {
        Some((_, next)) if next - order > 1e-6 => return Some((order + (next - order) / 2.0, Vec::new())),
        _ => {}
    }
    let mut last = order + 1.0;
    let mut moved = Vec::new();
    for (id, own) in rest {
        if *own > last {
            break;
        }
        last += 1.0;
        moved.push((id.clone(), last));
    }
    Some((order + 1.0, moved))
}

impl super::Sidebar<'_> {
    /// The folder and order of a new chat right after `anchor`. None when that chat is gone
    /// or in Archive.
    async fn place_after(&self, anchor: &str) -> Result<Option<(String, f64)>, String> {
        if anchor.is_empty() {
            return Ok(None);
        }
        let chats = self.numbered_chats().await?;
        let Some(folder_id) = chats.iter().find(|chat| pystr(&chat["id"]) == anchor).map(|chat| text(&chat["folder_id"])) else { return Ok(None) };
        if super::is_archive(&folder_id) {
            return Ok(None);
        }
        let listed = super::rows(chats.clone(), &self.custom, |chat| text(&chat["folder_id"]) == folder_id);
        let siblings: Vec<(String, f64)> = listed.as_array().into_iter().flatten().map(|row| (pystr(&row["id"]), row["sort_order"].as_f64().unwrap_or(0.0))).collect();
        let Some((order, moved)) = order_after(&siblings, anchor) else { return Ok(None) };
        for (id, order) in moved {
            let Some(stored) = chats.iter().find(|chat| pystr(&chat["id"]) == id) else { continue };
            let mut chat = normalise(stored, &self.custom);
            chat.insert("sort_order".into(), json!(order));
            self.save_chat(chat, false).await?;
        }
        Ok(Some((folder_id, order)))
    }
}

/// `create_conversation(settings, folder_id, **fields)`: a new ducky, last in its folder
/// (with `after_conv_id`: right after that chat, in that chat's folder), saved. `args` are Python's keyword arguments by name (`title`, `ducky_style`,
/// `ducky_name`, `profile_id`, `model`, `provider`, `coding_agent`, `parent_conv_id`,
/// `conv_id`, ...). Two are the caller's to work out, as Rust has no maker for them yet:
/// `skill_snapshot` (+ `skill_snapshot_rev`, the skills area's `conversation_skill_text`)
/// and the tool groups (`builtin_toolsets`, `mcp_plugins`, `uefn_plugins`; none given is
/// "all that are enabled", as a chat with no deny-list).
pub(crate) async fn create_conversation(api: &Api, args: &Fields) -> Result<Fields, String> {
    let sb = sidebar(api).await?;
    let (folder_id, sort_order) = match sb.place_after(&trimmed(args, "after_conv_id")).await? {
        Some(place) => place,
        None => {
            let folder_id = args.get("folder_id").map(text).unwrap_or_default();
            let last = sb.chats.conv_max_sort_order(sb.who.id.clone(), ONE_LIST.into(), folder_id.clone()).await.map_err(|e| e.to_string())?;
            (folder_id, last + 1.0)
        }
    };
    let title: String = trimmed(args, "title").chars().take(120).collect();
    let agent = trimmed(args, "coding_agent").to_lowercase();
    let id = trimmed(args, "conv_id");
    let stamp = now();
    let mut doc = Map::new();
    for name in ["skill_snapshot", "skill_snapshot_rev", "disabled_packs", "enabled_subskills", "ducky_style", "ducky_name", "profile_id",
                 "ducky_personality", "tts_voice", "tts_speed", "thinking_effort", "file_path", "model", "builtin_toolsets", "mcp_plugins", "uefn_plugins"] {
        if let Some(value) = args.get(name) {
            doc.insert(name.into(), value.clone());
        }
    }
    doc.extend([
        ("id".to_string(), json!(if id.is_empty() { uuid4() } else { id })),
        ("folder_id".into(), json!(folder_id)),
        ("title".into(), json!(if title.is_empty() { "New ducky".to_string() } else { title })),
        ("created".into(), json!(stamp)),
        ("updated".into(), json!(stamp)),
        ("sort_order".into(), json!(sort_order)),
        ("provider".into(), json!(trimmed(args, "provider"))),
        ("model".into(), json!(trimmed(args, "model"))),
        ("coding_agent".into(), json!(if agent.is_empty() { "ducky".to_string() } else { agent })),
        ("parent_conv_id".into(), json!(trimmed(args, "parent_conv_id"))),
    ]);
    if !doc.contains_key("ducky_style") {
        doc.insert("ducky_style".into(), json!("classic"));
    }
    sb.save_chat(normalise(&Value::Object(doc), &sb.custom), false).await
}

/// `adopt_group_project`: the member is stored on its group's project. True when it moved.
pub(crate) async fn adopt_group_project(api: &Api, conv_id: &str, group_id: &str) -> Result<bool, String> {
    let (conv_id, group_id) = (conv_id.trim().to_string(), group_id.trim().to_string());
    if conv_id.is_empty() || group_id.is_empty() {
        return Ok(false);
    }
    let sb = sidebar(api).await?;
    let project = |id: String| sb.chats.conv_project_id(sb.who.id.clone(), id);
    let home = project(group_id).await.map_err(|e| e.to_string())?.unwrap_or_default();
    if home.is_empty() || Some(&home) == project(conv_id.clone()).await.map_err(|e| e.to_string())?.as_ref() {
        return Ok(false);
    }
    let Some(chat) = sb.chat(&conv_id).await? else { return Ok(false) };
    let save = Save { project_id: home, doc: chat, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    sb.chats.conv_save(sb.who.clone(), save).await.map_err(|e| e.to_string())?;
    Ok(true)
}

/// `_rehome_group_roster` + `sync_group_members_from_folder`: the roster's chats go to
/// the group's project, then the roster is the duckies and groups in the group's folder,
/// its leader first. Gives the saved roster (none for a chat that is not a group).
pub(crate) async fn sync_group_members(api: &Api, group_id: &str) -> Result<Vec<Value>, String> {
    let group_id = group_id.trim();
    let sb = sidebar(api).await?;
    let Some(group) = sb.chat(group_id).await?.filter(|chat| chat["is_group"] == true) else { return Ok(Vec::new()) };
    for row in group["group_members"].as_array().into_iter().flatten() {
        let id = row.get("member_conv_id").map(text).unwrap_or_default().trim().to_string();
        if !id.is_empty() && id != group_id && !row.get("is_group").is_some_and(truthy) {
            adopt_group_project(api, &id, group_id).await?;
        }
    }
    sb.rebuild_roster(group).await?;
    let saved = sb.chat(group_id).await?;
    Ok(saved.and_then(|chat| chat.get("group_members").and_then(Value::as_array).cloned()).unwrap_or_default())
}

// --------------------------------------------------------------------------- profiles

const BLANK_PROFILE_ID: &str = "__blank__";
const PROFILE_FIELDS: [&str; 10] =
    ["name", "ducky_style", "ducky_personality", "when_to_use", "disabled_packs", "enabled_subskills", "disabled_tool_ids", "favorite_models", "tts_voice", "tts_speed"];

/// `_load_bundled_raw`: the shipped duckies.
static SHIPPED: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../../ducky_app/frontend/bundled_agent_profiles.json")).unwrap_or_default();
    let listed = file["profiles"].as_array().cloned().unwrap_or_default();
    listed
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id").map(text).unwrap_or_default().trim().to_string();
            let mut raw = item.as_object()?.clone();
            raw.extend([("id".to_string(), json!(id)), ("kind".into(), json!("bundled"))]);
            (!id.is_empty()).then(|| normalize_profile(&Value::Object(raw), true))
        })
        .collect()
});

/// `_dedup_preserve_order`.
fn dedup(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

/// `_normalize_profile`: a profile with every field, as the library shows it.
pub(crate) fn normalize_profile(raw: &Value, bundled: bool) -> Value {
    let get = |name: &str| raw.get(name).unwrap_or(&Value::Null);
    let stripped = |name: &str| text(get(name)).trim().to_string();
    let id = stripped("id");
    let or = |value: String, fallback: &str| if value.is_empty() { fallback.to_string() } else { value };
    let listed = |name: &str| get(name).as_array().map(|items| dedup(items.iter().map(pystr))).unwrap_or_default();
    let mut subskills = Map::new();
    for (pack, ids) in get("enabled_subskills").as_object().into_iter().flatten() {
        if let (false, Some(ids)) = (pack.trim().is_empty(), ids.as_array()) {
            subskills.insert(pack.trim().to_string(), json!(dedup(ids.iter().map(pystr).filter(|id| !id.trim().is_empty()))));
        }
    }
    let favorites = get("favorite_models").as_array().map(|items| dedup(items.iter().map(|item| pystr(item).trim().to_string()).filter(|item| !item.is_empty())));
    let name = or(text(get("name")), &id);
    json!({
        "id": id,
        "name": or(or(name, "Untitled").trim().to_string(), "Untitled"),
        "ducky_style": or(or(text(get("ducky_style")), "artist").trim().to_string(), "artist"),
        "ducky_personality": stripped("ducky_personality"),
        "when_to_use": stripped("when_to_use"),
        "tts_voice": stripped("tts_voice"),
        "tts_speed": if truthy(get("tts_speed")) { float(get("tts_speed")).unwrap_or(0.0) } else { 0.0 },
        "disabled_packs": listed("disabled_packs"),
        "enabled_subskills": subskills,
        "disabled_tool_ids": listed("disabled_tool_ids"),
        "favorite_models": favorites.map(|all| all.into_iter().take(1).collect::<Vec<_>>()).unwrap_or_default(),
        "kind": if bundled { "bundled".to_string() } else { or(text(get("kind")), "custom") },
    })
}

/// `_patch_profile`: a shipped ducky with the person's edits.
fn patch_profile(base: &Value, patch: &Value) -> Value {
    let mut merged = base.as_object().cloned().unwrap_or_default();
    for name in PROFILE_FIELDS {
        if let Some(value) = patch.get(name).filter(|value| !value.is_null()) {
            merged.insert(name.into(), value.clone());
        }
    }
    let kind = base.get("kind").map(text).filter(|kind| !kind.is_empty()).unwrap_or_else(|| "bundled".into());
    merged.insert("id".into(), base["id"].clone());
    merged.insert("kind".into(), json!(kind));
    normalize_profile(&Value::Object(merged), kind == "bundled")
}

/// `get_agent_profile`: a shipped ducky (with its edits) or a custom one, deleted ones
/// too (a chat that uses one still resolves it). None for no id or the blank ducky.
pub(crate) async fn agent_profile(api: &Api, profile_id: &str) -> Result<Option<Value>, String> {
    let id = profile_id.trim();
    if id.is_empty() || id == BLANK_PROFILE_ID {
        return Ok(None);
    }
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let rows = duckies::list_all(store, who, true).await.map_err(|e| e.to_string())?;
    Ok(profile_from(&SHIPPED, &rows, id))
}

/// `list_archived_agent_profiles`: the archived duckies, shipped ones first, then custom
/// ones in the order made; deleted ones left out.
pub(super) async fn archived_profiles(api: &Api) -> Result<Vec<Value>, String> {
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let rows = duckies::list_all(store, who, true).await.map_err(|e| e.to_string())?;
    Ok(archived_from(&SHIPPED, &rows))
}

fn archived_from(shipped: &[Value], rows: &[Value]) -> Vec<Value> {
    let row_of = |id: &Value| rows.iter().rfind(|row| row["id"] == *id);
    let archived = |row: &Value| truthy(&row["archived"]) && !truthy(&row["deleted"]);
    let mut out: Vec<Value> = Vec::new();
    for template in shipped {
        if row_of(&template["id"]).is_some_and(archived) {
            out.extend(profile_from(shipped, rows, &text(&template["id"])));
        }
    }
    for row in rows.iter().filter(|row| row["kind"] == "custom" && archived(row) && !shipped.iter().any(|t| t["id"] == row["id"])) {
        out.extend(profile_from(shipped, rows, &text(&row["id"])));
    }
    out
}

/// `list_agent_profiles_available`: every shipped ducky (with its edits), then custom ones
/// in the order made, archived ones included (spawn, delegation and template pickers);
/// deleted ones left out.
pub(crate) async fn list_agent_profiles_available(api: &Api) -> Result<Vec<Value>, String> {
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let rows = duckies::list_all(store, who, true).await.map_err(|e| e.to_string())?;
    Ok(available_from(&SHIPPED, &rows))
}

fn available_from(shipped: &[Value], rows: &[Value]) -> Vec<Value> {
    let deleted = |id: &Value| rows.iter().rfind(|row| row["id"] == *id).is_some_and(|row| truthy(&row["deleted"]));
    let mut out: Vec<Value> = shipped.iter().filter(|t| !deleted(&t["id"])).filter_map(|t| profile_from(shipped, rows, &text(&t["id"]))).collect();
    for row in rows.iter().filter(|row| row["kind"] == "custom" && !truthy(&row["deleted"]) && !shipped.iter().any(|t| t["id"] == row["id"])) {
        out.extend(profile_from(shipped, rows, &text(&row["id"])));
    }
    out
}

fn profile_from(shipped: &[Value], rows: &[Value], id: &str) -> Option<Value> {
    let row = rows.iter().rfind(|row| row["id"] == id);
    if let Some(template) = shipped.iter().find(|template| template["id"] == id) {
        let edits = row.filter(|row| row["kind"] == "bundled").map(|row| row["data"].clone()).filter(|data| data.as_object().is_some_and(|data| !data.is_empty()));
        return Some(edits.map_or_else(|| template.clone(), |edits| patch_profile(template, &edits)));
    }
    let row = row.filter(|row| row["kind"] == "custom")?;
    let mut raw = row["data"].as_object().cloned().unwrap_or_default();
    raw.insert("id".into(), json!(id));
    Some(normalize_profile(&Value::Object(raw), false))
}

// --------------------------------------------------------------------------- group notes

/// The shipped duckies' labels (`ducky_style_label`).
static LABELS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../../ducky_app/frontend/bundled_duckies.json")).unwrap_or_default();
    let listed = file["duckies"].as_array().cloned().unwrap_or_default();
    listed.iter().map(|item| (text(&item["id"]).trim().to_lowercase(), text(&item["label"]).trim().to_string())).filter(|(id, label)| !id.is_empty() && !label.is_empty()).collect()
});

/// `member_display_name`: the library name, not the avatar's.
/// ponytail: a custom ducky's style shows "Ducky", not its picture's label.
fn display_name(member: &Value) -> String {
    for name in ["name", "ducky_name"] {
        let value = member.get(name).map(text).unwrap_or_default().trim().to_string();
        if !value.is_empty() {
            return value;
        }
    }
    let style = member.get("ducky_style").map(text).unwrap_or_default().trim().to_lowercase();
    LABELS.get(&style).cloned().unwrap_or_else(|| "Ducky".into())
}

/// `author_payload`: who wrote a group-chat note.
pub(crate) fn author_payload(member: &Value) -> Value {
    let field = |name: &str| member.get(name).map(text).unwrap_or_default();
    let speed = member.get("tts_speed").filter(|speed| truthy(speed)).and_then(float).unwrap_or(0.0);
    let mut payload = json!({
        "name": display_name(member),
        "member_conv_id": field("member_conv_id"),
        "tts_voice": field("tts_voice"),
        "tts_speed": speed,
        "color": field("color"),
        "profile_id": field("profile_id"),
    });
    for name in ["group_path", "group_id_path"] {
        if let Some(path) = member.get(name).and_then(Value::as_array).filter(|path| !path.is_empty()) {
            payload[name] = json!(path.iter().map(|part| pystr(part).trim().to_string()).filter(|part| !part.is_empty()).collect::<Vec<_>>());
        }
    }
    payload
}

/// `append_group_assistant`: a note in the group chat from `author` (a roster row), with the
/// `media` it made. Gives the stored row's `{seq, count}`; the caller tells the windows.
pub(crate) async fn append_group_assistant(api: &Api, group_id: &str, text: &str, author: &Value, side_chat_announce: bool, media: &[Value]) -> Result<Value, String> {
    let mut message = json!({"role": "assistant", "content": text, "text": text, "ts": now(), "author": author_payload(author)});
    if side_chat_announce {
        message["side_chat_announce"] = json!(true);
    }
    if !media.is_empty() {
        message["attachments"] = json!(media);
    }
    let sb = sidebar(api).await?;
    sb.chats.upsert_run_message(sb.who.clone(), group_id.trim().to_string(), String::new(), message, now(), None).await.map_err(|e| e.to_string())
}

static TABLE_RULE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\|?\s*:?-{2,}:?\s*(?:\|\s*:?-{2,}:?\s*)*\|?$").expect("a valid pattern"));
static BLOCK_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:#{1,6}\s+|>\s?|\[![A-Za-z]+\]\s*|[-*+]\s+|\d+[.)]\s+)+").expect("a valid pattern"));

/// `_note_preview`: a reply on one line for a group-chat note. Block marks go; inline
/// bold and code stay, never cut open by `limit` (characters).
pub(crate) fn note_preview(text: &str, limit: usize) -> String {
    let breaks = |c: char| matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}');
    let mut parts: Vec<String> = Vec::new();
    for raw in text.split(breaks) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("```") || TABLE_RULE.is_match(line) {
            continue;
        }
        let heading = line.starts_with('#');
        let mut line = BLOCK_MARK.replace(line, "").trim().to_string();
        if line.starts_with('|') {
            line = line.trim_matches('|').split('|').map(str::trim).filter(|cell| !cell.is_empty()).collect::<Vec<_>>().join(", ");
        }
        let Some(last) = line.chars().last() else { continue };
        if heading && !".:!?…".contains(last) {
            line.push(':');
        }
        parts.push(line);
    }
    let out = parts.join(" ");
    if out.chars().count() <= limit {
        return out;
    }
    let mut out: String = out.chars().take(limit.saturating_sub(1)).collect::<String>().trim_end().to_string();
    for mark in ["`", "**"] {
        if out.matches(mark).count() % 2 == 1 {
            let cut = out.rfind(mark).unwrap_or(0);
            out = out[..cut].trim_end().to_string();
        }
    }
    out + "…"
}

/// One step of [`hub_chain`]: a group's hub, the names of the groups between it and the
/// member, and their hubs.
pub(crate) type Hub = (String, Vec<String>, Vec<String>);

/// `_hub_chain`: the member's own group, then every group above it.
pub(crate) async fn hub_chain(api: &Api, group_id: &str) -> Result<Vec<Hub>, String> {
    Ok(chain(&sidebar(api).await?.folders().await?, group_id))
}

/// `_agent_maker`'s chat part: the chat's name (its title, else its ducky name) and the
/// title of the outermost group it is in ('' when none). None for an unknown chat.
pub(crate) async fn chat_name_and_team(api: &Api, conv_id: &str) -> Result<Option<(String, String)>, String> {
    let sb = sidebar(api).await?;
    let Some(chat) = sb.chat(conv_id.trim()).await?.filter(|_| !conv_id.trim().is_empty()) else { return Ok(None) };
    let name = [&chat["title"], &chat["ducky_name"]].into_iter().find(|v| truthy(v)).map(text).unwrap_or_default().trim().to_string();
    let hub = text(&chat["parent_conv_id"]).trim().to_string();
    if hub.is_empty() {
        return Ok(Some((name, String::new())));
    }
    let top = chain(&sb.folders().await?, &hub).last().map(|(id, ..)| id.clone()).unwrap_or(hub);
    let team = sb.chat(&top).await?.filter(|group| group["is_group"] == true).map(|group| text(&group["title"]).trim().to_string()).unwrap_or_default();
    Ok(Some((name, team)))
}

fn chain(folders: &[Folder], group_id: &str) -> Vec<Hub> {
    let by_hub: HashMap<&str, &Folder> = folders.iter().filter(|folder| !folder.group_hub_id.trim().is_empty()).map(|folder| (folder.group_hub_id.trim(), folder)).collect();
    let by_id: HashMap<&str, &Folder> = folders.iter().map(|folder| (folder.id.as_str(), folder)).collect();
    let (mut out, mut labels, mut ids): (Vec<Hub>, Vec<String>, Vec<String>) = (Vec::new(), Vec::new(), Vec::new());
    let mut hub = group_id.to_string();
    while !hub.is_empty() && !out.iter().any(|(seen, ..)| *seen == hub) {
        out.push((hub.clone(), labels.clone(), ids.clone()));
        let Some(folder) = by_hub.get(hub.as_str()) else { break };
        labels.insert(0, if folder.name.is_empty() { "Group".into() } else { folder.name.clone() });
        ids.insert(0, hub.clone());
        hub = by_id.get(folder.parent_id.trim()).map(|parent| parent.group_hub_id.trim().to_string()).unwrap_or_default();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_loses_its_block_marks_and_never_cuts_inline_marks_open() {
        let reply = "## Title\n- **bold** item\n| a | b |\n|---|---|\n```\n> quote";
        assert_eq!(note_preview(reply, 100), "Title: **bold** item a, b quote");
        assert_eq!(note_preview("one `code here` end", 10), "one…");
        assert_eq!(note_preview("## Done!", 50), "Done!");
        assert_eq!(note_preview("1. first\r\n2) second", 50), "first second");
    }

    #[test]
    fn a_new_chat_goes_right_after_the_selected_one() {
        let list = |rows: &[(&str, f64)]| rows.iter().map(|(id, order)| (id.to_string(), *order)).collect::<Vec<_>>();
        assert_eq!(order_after(&list(&[("a", 0.0), ("b", 1.0)]), "a"), Some((0.5, vec![])));
        assert_eq!(order_after(&list(&[("a", 0.0), ("b", 1.0)]), "b"), Some((2.0, vec![])));
        // No room between them: the ones below move down, only as far as needed.
        assert_eq!(order_after(&list(&[("a", 3.0), ("b", 3.0), ("c", 4.0), ("d", 9.0)]), "a"), Some((4.0, list(&[("b", 5.0), ("c", 6.0)]))));
        assert_eq!(order_after(&list(&[("a", 0.0)]), "gone"), None);
    }

    #[test]
    fn every_ducky_but_deleted_ones_is_available_shipped_first() {
        let shipped = [json!({"id": "a", "name": "A"}), json!({"id": "b", "name": "B"}), json!({"id": "c", "name": "C"})];
        let rows = [
            json!({"id": "b", "kind": "bundled", "data": {}, "archived": true, "deleted": true}),
            json!({"id": "c", "kind": "bundled", "data": {}, "archived": true, "deleted": false}),
            json!({"id": "x", "kind": "custom", "data": {"name": "X"}, "archived": true, "deleted": false}),
            json!({"id": "y", "kind": "custom", "data": {"name": "Y"}, "archived": false, "deleted": true}),
            json!({"id": "z", "kind": "custom", "data": {"name": "Z"}, "archived": false, "deleted": false}),
        ];
        let ids: Vec<String> = available_from(&shipped, &rows).iter().map(|p| text(&p["id"])).collect();
        assert_eq!(ids, ["a", "c", "x", "z"]);
    }

    #[test]
    fn the_chain_climbs_from_the_members_group_to_the_top() {
        let folder = |id: &str, name: &str, parent: &str, hub: &str| Folder { id: id.into(), name: name.into(), parent_id: parent.into(), sort_order: 0.0, group_hub_id: hub.into() };
        let folders = [folder("f1", "Outer", "", "g1"), folder("f2", "Inner", "f1", "g2"), folder("f3", "", "f2", "g3")];
        let hub = |id: &str, names: &[&str], ids: &[&str]| (id.to_string(), names.iter().map(|n| n.to_string()).collect(), ids.iter().map(|n| n.to_string()).collect());
        assert_eq!(chain(&folders, "g3"), vec![hub("g3", &[], &[]), hub("g2", &["Group"], &["g3"]), hub("g1", &["Inner", "Group"], &["g2", "g3"])]);
        assert_eq!(chain(&folders, "lone"), vec![hub("lone", &[], &[])]);
        assert!(chain(&folders, "").is_empty());
    }

    #[test]
    fn a_profile_is_normalised_and_a_shipped_one_takes_its_edits() {
        let raw = json!({"id": " x ", "favorite_models": ["a", " a ", "b"], "disabled_packs": ["v", "v"], "tts_speed": 1.5, "enabled_subskills": {" p ": ["s", " ", "s"], "q": "no"}});
        let profile = normalize_profile(&raw, false);
        assert_eq!(profile["id"], "x");
        assert_eq!(profile["name"], "x");
        assert_eq!(profile["ducky_style"], "artist");
        assert_eq!(profile["favorite_models"], json!(["a"]));
        assert_eq!(profile["disabled_packs"], json!(["v"]));
        assert_eq!(profile["enabled_subskills"], json!({"p": ["s"]}));
        assert_eq!(profile["kind"], "custom");

        let shipped = vec![normalize_profile(&json!({"id": "coder", "name": "Coder", "kind": "bundled"}), true)];
        let rows = vec![json!({"id": "coder", "kind": "bundled", "data": {"name": "Mine", "favorite_models": ["m"]}}), json!({"id": "c1", "kind": "custom", "data": {"name": "Custom"}})];
        let edited = profile_from(&shipped, &rows, "coder").unwrap();
        assert_eq!((edited["name"].clone(), edited["kind"].clone(), edited["favorite_models"].clone()), (json!("Mine"), json!("bundled"), json!(["m"])));
        assert_eq!(profile_from(&shipped, &rows, "c1").unwrap()["name"], "Custom");
        assert!(profile_from(&shipped, &rows, "gone").is_none());
        assert!(SHIPPED.iter().any(|profile| profile["id"] == "verse-coder"));
    }

    #[test]
    fn an_author_is_named_from_the_library_then_the_style() {
        let style = LABELS.iter().next().map(|(id, label)| (id.clone(), label.clone())).unwrap();
        let author = author_payload(&json!({"ducky_style": style.0, "member_conv_id": "m", "tts_speed": "", "group_path": [" A ", ""]}));
        assert_eq!(author, json!({"name": style.1, "member_conv_id": "m", "tts_voice": "", "tts_speed": 0.0, "color": "", "profile_id": "", "group_path": ["A"]}));
        assert_eq!(author_payload(&json!({"name": " Lead "}))["name"], "Lead");
        assert_eq!(author_payload(&json!({}))["name"], "Ducky");
    }
}
