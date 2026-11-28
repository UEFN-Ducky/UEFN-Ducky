//! Groups as folders (`panel_chats/groups.py`): a group made or found by name
//! (`group_create`, `group_find_or_create`), a chat added to one (`group_add_member`),
//! its leader (`group_set_leader`) and who is on its roster (`group_remove`).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::layout::leads_from_outside;
use super::teams::{member, roster_rows};
use super::{chat_changed, for_teams, is_archive, sidebar, text, truthy, uuid4, Api, Fields, Folder, Sidebar};

/// `_FOLDER_WRITE_LOCK`: one group made at a time, so two same-name calls make one group.
static FOLDER_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn refused(why: &str) -> Value {
    json!({"ok": false, "error": why})
}

/// `group_orchestrator.group_members`: the roster's rows, each with every field.
fn roster(group: &Fields, roots: &[String]) -> Vec<Value> {
    let rows = group["group_members"].as_array().into_iter().flatten().enumerate();
    rows.filter(|(_, row)| row.is_object()).map(|(index, row)| member(row, index, roots)).collect()
}

pub(super) fn arg(args: &Fields, name: &str) -> String {
    text(args.get(name).unwrap_or(&Value::Null))
}

/// The answer for a group: its hub, its folder and roster as stored.
fn group_answer(hub: &Fields, folder_id: &str) -> Value {
    let members = hub.get("group_members").filter(|rows| truthy(rows)).cloned().unwrap_or_else(|| json!([]));
    json!({"ok": true, "id": hub["id"], "title": hub["title"], "is_group": true, "leader_conv_id": text(&hub["leader_conv_id"]).trim(), "group_members": members, "folder_id": folder_id})
}

/// `_group_folder_id`: the folder linked to the hub, else the folder the hub is in.
fn group_folder(group: &Fields, folders: &[Folder]) -> String {
    let id = text(&group["id"]);
    folders.iter().find(|folder| folder.group_hub_id == id).map_or_else(|| text(&group["folder_id"]).trim().to_string(), |folder| folder.id.clone())
}

impl Sidebar<'_> {
    /// `_group_create_locked`: the folder is saved already linked to its hub; a group
    /// made in another group's folder sits in that group (`parent_conv_id`).
    async fn new_group(&self, title: &str, parent_folder: &str) -> Result<Value, String> {
        let hub_id = uuid4();
        let folder = self.new_folder(title, parent_folder.to_string(), hub_id.clone()).await?;
        let fields: Fields = [("folder_id", json!(folder.id)), ("title", json!(title)), ("ducky_style", json!(super::super::chat_doc::BUNDLED.1)), ("ducky_name", json!("Group")), ("conv_id", json!(hub_id))]
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        let mut hub = for_teams::create_conversation(self.api, &fields).await?;
        hub.extend([("is_group".to_string(), json!(true)), ("leader_conv_id".into(), json!("")), ("group_members".into(), json!([]))]);
        let outer = self.folders().await?.into_iter().find(|f| !parent_folder.is_empty() && f.id == parent_folder).map(|f| f.group_hub_id).unwrap_or_default();
        if !outer.is_empty() {
            hub.insert("parent_conv_id".into(), json!(outer));
        }
        self.save_chat(hub, false).await?;
        let Some(stored) = self.group(&hub_id).await? else {
            let kept: Vec<Folder> = self.folders().await?.into_iter().filter(|f| f.id != folder.id).collect();
            self.save(&kept).await?;
            return Ok(refused(&format!("Group {} was not saved; nothing was created.", crate::store::pyjson::repr(&json!(title)))));
        };
        Ok(group_answer(&stored, &folder.id))
    }

    async fn group(&self, group_id: &str) -> Result<Option<Fields>, String> {
        Ok(self.chat(group_id).await?.filter(|chat| chat["is_group"] == true))
    }

    /// `evict_member_from_group`: a ducky goes to the top level, a nested group's folder
    /// too; either is on its own after. The roster is the caller's to change.
    async fn evict(&self, member_id: &str) -> Result<(), String> {
        let Some(member) = self.chat(member_id).await?.filter(|_| !member_id.is_empty()) else { return Ok(()) };
        if member["is_group"] == true {
            let mut folders = self.folders().await?;
            if let Some(own) = folders.iter_mut().find(|folder| folder.group_hub_id == member_id).filter(|own| !own.parent_id.is_empty()) {
                own.parent_id.clear();
                self.save(&folders).await?;
            }
        } else {
            self.place(member_id, "").await?;
        }
        if let Some(mut member) = self.chat(member_id).await?.filter(|member| !text(&member["parent_conv_id"]).trim().is_empty()) {
            member.insert("parent_conv_id".into(), json!(""));
            self.save_chat(member, true).await?;
        }
        Ok(())
    }
}

fn opened(chat: &Value, open_tab: bool) -> Value {
    json!({"type": "chats_changed", "conv_id": chat["id"], "title": chat["title"], "folder_id": chat["folder_id"], "open": open_tab})
}

/// `group_create(name, folder_id, open_tab)`: a group as a folder whose click opens its
/// hub chat; `folder_id` is the folder it is made in. ponytail: `project_slug` is not
/// read: every chat is in one list.
pub async fn group_create(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let name = arg(&args, "name");
    let title = if name.trim().is_empty() { "Group" } else { name.trim() };
    let open_tab = args.get("open_tab").map_or(true, truthy);
    let sidebar = sidebar(&api).await?;
    let made = {
        let _one = FOLDER_WRITE.lock().await;
        sidebar.new_group(title, arg(&args, "folder_id").trim()).await?
    };
    if made["ok"] == true {
        api.publish(vec![opened(&json!({"id": made["id"], "title": made["title"], "folder_id": made["folder_id"]}), open_tab)]);
    }
    Ok(made)
}

/// `group_find_or_create(name, folder_id, open_tab=False)`: a live group of this name
/// anywhere in the list, one inside `folder_id` first, else a new one there. Archived
/// groups are skipped. The answer says `reused`.
pub async fn group_find_or_create(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let name = arg(&args, "name");
    let title = if name.trim().is_empty() { "Group" } else { name.trim() }.to_string();
    let parent = arg(&args, "folder_id").trim().to_string();
    let sidebar = sidebar(&api).await?;
    let mut candidates: Vec<Folder> = sidebar.folders().await?.into_iter().filter(|folder| folder.name.trim() == title).collect();
    candidates.sort_by_key(|folder| folder.parent_id.trim() != parent);
    for folder in candidates {
        if folder.group_hub_id.is_empty() || is_archive(&folder.id) || is_archive(&folder.parent_id) {
            continue;
        }
        let Some(hub) = sidebar.group(&folder.group_hub_id).await? else { continue };
        if is_archive(&text(&hub["folder_id"])) {
            continue;
        }
        let mut found = group_answer(&hub, &folder.id);
        found["reused"] = json!(true);
        return Ok(found);
    }
    let mut ask = Map::new();
    ask.extend([("name".to_string(), json!(title)), ("folder_id".into(), json!(parent)), ("open_tab".into(), json!(args.get("open_tab").is_some_and(truthy)))]);
    let mut created = group_create(api, ask).await?;
    if created["ok"] == true {
        created["reused"] = json!(false);
    }
    Ok(created)
}

/// `group_add_member(group_id, conv_id, as_leader=False, move_folder=True)`: an existing
/// chat goes into the group's folder and roster. An as_leader chat moves too unless
/// `move_folder` is false or it leads the group it is filed in; a lead of an outer group
/// stays on top of its own group. A member from another group keeps its lane.
pub async fn group_add_member(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let sidebar = sidebar(&api).await?;
    let group_id = arg(&args, "group_id");
    let Some(group) = sidebar.group(&group_id).await? else { return Ok(refused("Not a group chat")) };
    let cid = arg(&args, "conv_id").trim().to_string();
    let Some(mut chat) = sidebar.chat(&cid).await?.filter(|_| !cid.is_empty()) else { return Ok(refused("Conversation not found")) };
    if chat["is_group"] == true {
        return Ok(refused("Cannot add a group hub as a leaf member"));
    }
    let as_leader = args.get("as_leader").is_some_and(truthy);
    let move_folder = args.get("move_folder").map_or(true, truthy);
    let folders = sidebar.folders().await?;
    let folder_id = group_folder(&group, &folders);
    if folder_id.is_empty() {
        return Ok(refused("Group has no folder"));
    }
    let roots = sidebar.lane_roots().await?;
    let old_row = sidebar.lane_in_other_group(&chat, &group_id, roots).await?;
    let docs = sidebar.docs().await?;
    let leads = |hub: &str| docs.iter().find(|doc| text(&doc["id"]) == hub).is_some_and(|doc| text(&doc["leader_conv_id"]).trim() == cid);
    let home = text(&chat["folder_id"]).trim().to_string();
    let leads_home = folders.iter().find(|folder| folder.id == home).is_some_and(|folder| leads(&folder.group_hub_id));
    let moves = (!as_leader || move_folder) && !(as_leader && leads_home);
    if moves && !leads_from_outside(&chat, &folder_id, &folders, &docs) {
        sidebar.place(&cid, &folder_id).await?;
        chat = sidebar.chat(&cid).await?.unwrap_or(chat);
        chat.extend([("parent_conv_id".to_string(), json!(group_id)), ("folder_id".into(), json!(folder_id))]);
        chat = sidebar.save_chat(chat, true).await?;
    }
    for_teams::adopt_group_project(&api, &cid, &group_id).await?;
    sidebar.rebuild_roster(group).await?;
    let Some(mut group) = sidebar.group(&group_id).await? else { return Ok(refused("Not a group chat")) };
    let stored = group["group_members"].as_array().cloned().unwrap_or_default();
    let mut rows = roster(&group, roots);
    if !rows.iter().any(|row| row["member_conv_id"] == *cid) {
        let own = |name: &str| text(&chat[name]).trim().to_string();
        let label = [own("ducky_name"), own("title")].into_iter().find(|name| !name.is_empty()).unwrap_or_else(|| "Ducky".into());
        let raw = json!({"member_conv_id": cid, "profile_id": text(&chat["profile_id"]), "name": label, "ducky_name": text(&chat["ducky_name"]),
                         "ducky_style": text(&chat["ducky_style"]), "model": text(&chat["model"]), "coding_agent": text(&chat["coding_agent"]),
                         "tts_voice": text(&chat["tts_voice"]), "tts_speed": chat["tts_speed"]});
        rows.push(member(&raw, rows.len(), roots));
    }
    if as_leader || text(&group["leader_conv_id"]).trim().is_empty() {
        group.insert("leader_conv_id".into(), json!(cid));
    }
    group.insert("group_members".into(), json!(roster_rows(&rows, &stored, roots)));
    sidebar.save_chat(group, true).await?;
    sidebar.sync_teams(std::slice::from_ref(&cid), &group_id).await?;
    let Some(group) = sidebar.group(&group_id).await? else { return Ok(refused("Not a group chat")) };
    api.publish(vec![chat_changed(&group)]);
    let members = roster(&group, roots);
    let mut out = json!({"ok": true, "leader_conv_id": text(&group["leader_conv_id"]).trim(), "group_members": members, "folder_id": text(&chat["folder_id"]).trim()});
    let now_lane = members.iter().find(|row| row["member_conv_id"] == *cid).map_or(Value::Null, |row| row["write_allowed"].clone());
    if let (Some(old), true) = (old_row, now_lane.is_null()) {
        let set_by = text(&old["lane_set_by"]);
        let mut ask = Map::new();
        ask.extend([("group_id".to_string(), json!(group_id)), ("member_conv_id".into(), json!(cid)), ("write_allowed".into(), old["write_allowed"].clone()),
                    ("set_by".into(), json!(if set_by.is_empty() { "user".to_string() } else { set_by }))]);
        let kept = crate::agent::teams::seats::group_set_member_lane(api.clone(), ask).await?;
        if kept["ok"] == true {
            out["group_members"] = kept["group_members"].clone();
        } else {
            out["lane_warning"] = json!(format!("Lane not kept: {}", crate::store::pyjson::pystr(&kept["error"])));
        }
    }
    Ok(out)
}

impl Sidebar<'_> {
    /// `_lane_row_in_other_group`: the chat's row in the group it is leaving, when it has a lane.
    async fn lane_in_other_group(&self, chat: &Fields, group_id: &str, roots: &[String]) -> Result<Option<Value>, String> {
        let old_id = text(&chat["parent_conv_id"]).trim().to_string();
        if old_id.is_empty() || old_id == group_id {
            return Ok(None);
        }
        let Some(old) = self.group(&old_id).await? else { return Ok(None) };
        let id = text(&chat["id"]);
        Ok(roster(&old, roots).into_iter().find(|row| row["member_conv_id"] == *id).filter(|row| !row["write_allowed"].is_null()))
    }
}

/// Name the member that speaks for the group. It keeps its place on this roster
/// wherever it is filed; the other teams it was in follow where it is filed.
pub async fn group_set_leader(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let sidebar = sidebar(&api).await?;
    let Some(mut group) = sidebar.group(&arg(&args, "group_id")).await? else { return Ok(refused("Not a group chat")) };
    let member_id = arg(&args, "member_conv_id").trim().to_string();
    if member_id.is_empty() {
        return Ok(refused("member_conv_id required"));
    }
    let members = roster(&group, sidebar.lane_roots().await?);
    if !members.iter().any(|row| row["member_conv_id"] == *member_id) {
        return Ok(refused("Member not in this group"));
    }
    group.insert("leader_conv_id".into(), json!(member_id));
    let group = sidebar.save_chat(group, true).await?;
    sidebar.sync_teams(std::slice::from_ref(&member_id), &text(&group["id"])).await?;
    api.publish(vec![chat_changed(&group)]);
    Ok(json!({"ok": true, "leader_conv_id": member_id, "group_members": members}))
}

/// Take a member off the roster and out of the group's folder. A leader that goes
/// hands the group to the first member left.
pub async fn group_remove(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let sidebar = sidebar(&api).await?;
    let Some(mut group) = sidebar.group(&arg(&args, "group_id")).await? else { return Ok(refused("Not a group chat")) };
    let member_id = arg(&args, "member_conv_id").trim().to_string();
    let stored = group["group_members"].as_array().cloned().unwrap_or_default();
    let roots = sidebar.lane_roots().await?;
    let kept: Vec<Value> = roster(&group, roots).into_iter().filter(|row| row["member_conv_id"] != *member_id).collect();
    let mut leader = text(&group["leader_conv_id"]).trim().to_string();
    if !leader.is_empty() && leader == member_id {
        leader = kept.first().map(|row| text(&row["member_conv_id"])).unwrap_or_default();
        group.insert("leader_conv_id".into(), json!(leader));
    }
    // The roster is saved first, so no later folder sync can pull the member back.
    group.insert("group_members".into(), json!(roster_rows(&kept, &stored, roots)));
    let group = sidebar.save_chat(group, true).await?;
    sidebar.evict(&member_id).await?;
    api.publish(vec![chat_changed(&group)]);
    Ok(json!({"ok": true, "group_members": kept, "leader_conv_id": leader}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_roster_is_its_rows_with_every_field_and_a_refusal_says_why() {
        let group = json!({"group_members": [{"member_conv_id": " a "}, "junk", {"member_conv_id": "b", "color": "#111111"}]});
        let rows = roster(group.as_object().unwrap(), &[]);
        // The colour is by the row's place in the stored list, junk rows counted.
        assert_eq!(rows.iter().map(|row| (text(&row["member_conv_id"]), text(&row["color"]))).collect::<Vec<_>>(), [("a".to_string(), "#7aa2f7".to_string()), ("b".to_string(), "#111111".to_string())]);
        assert_eq!(roster(json!({"group_members": null}).as_object().unwrap(), &[]), Vec::<Value>::new());
        assert_eq!(refused("Not a group chat"), json!({"ok": false, "error": "Not a group chat"}));
    }

    #[test]
    fn a_group_is_answered_with_its_folder_and_stored_roster() {
        let hub = json!({"id": "h", "title": "Team", "leader_conv_id": " l ", "group_members": null, "folder_id": "top"});
        let hub = hub.as_object().unwrap();
        assert_eq!(group_answer(hub, "f"), json!({"ok": true, "id": "h", "title": "Team", "is_group": true, "leader_conv_id": "l", "group_members": [], "folder_id": "f"}));
        let linked = Folder { id: "f".into(), name: "Team".into(), parent_id: String::new(), sort_order: 0.0, group_hub_id: "h".into() };
        assert_eq!(group_folder(hub, &[linked]), "f");
        // A group from before group folders: the folder its hub is in.
        assert_eq!(group_folder(hub, &[]), "top");
    }
}
