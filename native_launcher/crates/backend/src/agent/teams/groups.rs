//! A group's roster as the team strip reads it, and Stop team
//! (`panel_chats/groups.py::group_members`, `group_stop` and `team_keeper.stop_team`).
//!
//! ponytail: `group_invite`, `group_seat_profile` and `post_team_message` stay on Python:
//! they need ducky profiles, model resolution, new chats and group-chat notes, none of
//! which answer in this process yet.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{members, text, Fields};
use crate::agent::plans::team::{all_chats, chat, load_plan_view};
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

fn is_group(chat: &Value) -> bool {
    chat.get("is_group").is_some_and(truthy)
}

fn field(chat: &Value, name: &str) -> String {
    chat.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `conversation_project_slug`: where the chat is stored.
async fn slug(api: &Api, conv_id: &str) -> Option<String> {
    let who = api.repos.who().await.ok()?;
    api.repos.chats().await.ok()?.conv_project_id(who.id, conv_id.to_string()).await.ok().flatten()
}

/// `group_and_nested_ids`: this group, then every group inside it at any depth. Inside =
/// a chat whose parent chain leads here, or a nested-group row of a roster.
pub fn group_and_nested_ids(chats: &[Value], group_id: &str, roots: &[String]) -> Vec<String> {
    let root = group_id.trim();
    if root.is_empty() {
        return Vec::new();
    }
    let by_id = |id: &str| chats.iter().find(|c| pystr(&c["id"]) == id);
    // `conversation_descendant_ids`: breadth first down the parent links.
    let mut queue = vec![root.to_string()];
    let mut i = 0;
    while i < queue.len() {
        let kids: Vec<String> = chats.iter().filter(|c| field(c, "parent_conv_id").trim() == queue[i]).map(|c| pystr(&c["id"])).filter(|id| !queue.contains(id)).collect();
        queue.extend(kids);
        i += 1;
    }
    let (mut found, mut seen) = (vec![root.to_string()], HashSet::new());
    while !queue.is_empty() {
        let cid = queue.remove(0);
        if !seen.insert(cid.clone()) {
            continue;
        }
        let Some(conv) = by_id(&cid).filter(|c| is_group(c)) else { continue };
        if !found.contains(&cid) {
            found.push(cid.clone());
        }
        let nested = members(conv, roots).into_iter().filter(|m| m["is_group"] == true).map(|m| text(m.get("member_conv_id"))).filter(|id| !id.is_empty());
        queue.extend(nested);
    }
    found
}

/// `group_stop`: stop every running member of the group and the groups nested in it,
/// never the group's lead. Nothing is deleted.
/// ponytail: a member's Stop is the runner's person Stop (`Runs::cancel`); a group's own
/// round (`cancel_group_run`) is the hub chat's run.
pub async fn group_stop(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let gid = text(args.get("group_id")).trim().to_string();
    let Some(group) = chat(&api, &gid).await.filter(is_group) else { return Ok(json!({"ok": false, "error": "Not a group chat"})) };
    let lead = field(&group, "leader_conv_id").trim().to_string();
    let roots = crate::api::project_files::lane_roots(&api).await?;
    let chats = all_chats(&api).await;
    let ids = group_and_nested_ids(&chats, &gid, &roots);
    let mut stopped: Vec<String> = Vec::new();
    for hub_id in &ids {
        RUNS.cancel(hub_id, false);
        let Some(hub) = chats.iter().find(|c| pystr(&c["id"]) == *hub_id) else { continue };
        for row in members(hub, &roots) {
            let cid = text(row.get("member_conv_id")).trim().to_string();
            if cid.is_empty() || cid == lead || row["is_group"] == true || stopped.contains(&cid) || !RUNS.is_running(&cid) {
                continue;
            }
            RUNS.cancel(&cid, true);
            stopped.push(cid);
        }
    }
    Ok(json!({"ok": true, "stopped": stopped.len(), "groups": ids.len(), "stopped_ids": stopped, "lead_kept": lead}))
}

/// `_filed_with_group`: filed in this group, or in another group that still exists.
fn filed_with_group(conv: &Value, group_id: &str, chats: &[Value]) -> bool {
    let parent = field(conv, "parent_conv_id").trim().to_string();
    parent == group_id || (!parent.is_empty() && chats.iter().any(|c| pystr(&c["id"]) == parent && is_group(c)))
}

/// `group_members`: the roster, each row with what is seen of it now (running or idle,
/// its role, the plan step it holds). Nothing is saved.
/// ponytail: Python first files the roster back with its folder (`_rehome_group_roster`,
/// `sync_group_members_from_folder`); that is the sidebar's (`api/chats/layout.rs`), so
/// this reads the roster as stored.
pub async fn group_members(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some(group) = chat(&api, &text(args.get("group_id"))).await else { return Ok(json!({"ok": false, "error": "Conversation not found", "members": []})) };
    let roots = crate::api::project_files::lane_roots(&api).await?;
    let rows = if is_group(&group) { members(&group, &roots) } else { Vec::new() };
    let chats = all_chats(&api).await;
    let running: HashSet<String> = RUNS.running().into_iter().collect();
    let (observed_at, gid) = (crate::store::now(), pystr(&group["id"]));
    let group_slug = slug(&api, &gid).await;
    let mut out = Vec::new();
    for mut row in rows {
        let mut seen = json!({"observed_at": observed_at, "runtime": "unknown", "assignment": null, "group_id": gid, "role": "unknown", "project_slug": null});
        observe(&api, &group, &chats, &running, group_slug.as_deref(), &row, &mut seen).await;
        row.insert("observation".into(), seen);
        out.push(Value::Object(row));
    }
    Ok(json!({"ok": true, "is_group": is_group(&group), "leader_conv_id": field(&group, "leader_conv_id").trim(), "members": out}))
}

/// One member's observation; whatever cannot be read stays unknown.
async fn observe(api: &Api, group: &Value, chats: &[Value], running: &HashSet<String>, group_slug: Option<&str>, row: &Fields, seen: &mut Value) {
    let (cid, gid) = (text(row.get("member_conv_id")), pystr(&group["id"]));
    let Some(conv) = chats.iter().find(|c| pystr(&c["id"]) == cid) else { return };
    if !filed_with_group(conv, &gid, chats) {
        return;
    }
    let Some(slug) = slug(api, &cid).await.filter(|s| !s.is_empty() && Some(s.as_str()) == group_slug) else { return };
    seen["project_slug"] = json!(slug);
    seen["role"] = json!(if cid == field(group, "leader_conv_id") { "leader" } else { "member" });
    seen["runtime"] = json!(if running.contains(&cid) { "running" } else { "idle" });
    // ponytail: chats are all in the one list now; another stored project has no known
    // root here, so it stays unknown as Python's unknown slug does.
    if slug != "_no_project" {
        return;
    }
    let filed_here = field(conv, "parent_conv_id").trim() == gid;
    let mut plan = load_plan_view(api, if filed_here { &cid } else { &gid }, "").await.ok().flatten();
    if plan.is_none() && !filed_here {
        plan = load_plan_view(api, &cid, "").await.ok().flatten();
    }
    let Some(plan) = plan.filter(|p| p.as_object().is_some_and(|p| !p.is_empty())) else { return };
    let node_id = plan["assigned_from"].get("node_id").cloned().unwrap_or(Value::Null);
    let node = plan["nodes"].as_array().into_iter().flatten().find(|n| n.get("id") == Some(&node_id) && !node_id.is_null());
    if truthy(&node_id) && node.is_none() {
        return;
    }
    let from = node.filter(|n| n.as_object().is_some_and(|n| !n.is_empty())).unwrap_or(&plan);
    let title = from.get("content").cloned().unwrap_or_else(|| plan.get("title").cloned().unwrap_or(json!("")));
    seen["assignment"] = json!({
        "plan_id": plan.get("id"), "chat_id": plan.get("chat_id"), "node_id": node_id,
        "title": title, "status": from.get("status").cloned().unwrap_or(json!("unknown")),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_groups_are_found_by_parent_links_and_roster_rows() {
        let chats = [
            json!({"id": "top", "is_group": true, "group_members": [{"member_conv_id": "old", "is_group": true}]}),
            json!({"id": "sub", "is_group": true, "parent_conv_id": "top", "group_members": []}),
            json!({"id": "deep", "is_group": true, "parent_conv_id": "sub"}),
            json!({"id": "old", "is_group": true}),
            json!({"id": "m", "parent_conv_id": "sub"}),
        ];
        assert_eq!(group_and_nested_ids(&chats, " top ", &[]), ["top", "sub", "deep", "old"]);
        assert!(group_and_nested_ids(&chats, "", &[]).is_empty());
        assert!(filed_with_group(&chats[4], "x", &chats) && !filed_with_group(&chats[0], "x", &chats));
    }
}
