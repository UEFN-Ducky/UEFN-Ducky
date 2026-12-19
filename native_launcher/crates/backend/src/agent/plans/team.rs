//! A team works in one plan, its lead's (`plans.py` team views): which plan a member's
//! edit lands in, the part a member sees as its plan, and the links between them.
//!
//! A store error reads as "no such chat", as Python's `except Exception` does here.

use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Value};

use super::store::{list_plans, load_plan, Res};
use super::tree::{children, flatten, has_step, id, is_done, nodes_of, s, status, waiting_on};
use crate::api::Api;
use crate::store::pyjson::truthy;

/// `load_conversation_meta`: the chat by id, in any project.
pub async fn chat(api: &Api, chat_id: &str) -> Option<Value> {
    if chat_id.trim().is_empty() {
        return None;
    }
    let who = api.repos.who().await.ok()?;
    api.repos.chats().await.ok()?.conv_get(who, chat_id.trim().to_string(), None, false).await.ok().flatten()
}

/// Every chat of the account signed in now.
/// ponytail: Python reads the island's chats (`island_for_conversation`); all of them is a
/// superset, and ids are unique across islands.
pub async fn all_chats(api: &Api) -> Vec<Value> {
    let Ok(who) = api.repos.who().await else { return Vec::new() };
    let Ok(chats) = api.repos.chats().await else { return Vec::new() };
    chats.conv_list_all_projects(who, false).await.map(|rows| rows.into_iter().map(|(_, chat)| chat).collect()).unwrap_or_default()
}

/// Every chat's title by id, for the account signed in now; nothing else of them is read.
pub async fn chat_titles(api: &Api) -> HashMap<String, String> {
    let Ok(who) = api.repos.who().await else { return HashMap::new() };
    let Ok(chats) = api.repos.chats().await else { return HashMap::new() };
    chats.conv_titles(who).await.map(|rows| rows.into_iter().map(|(id, title)| (id, title.trim().to_string())).collect()).unwrap_or_default()
}

fn field(chat: Option<&Value>, key: &str) -> String {
    chat.map(|c| s(&c[key]).trim().to_string()).unwrap_or_default()
}

/// `_chat_and_group_ids`: this chat, then the group it sits in, then that group's group.
pub async fn chat_and_group_ids(api: &Api, chat_id: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut cur = chat_id.trim().to_string();
    for _ in 0..8 {
        if cur.is_empty() || ids.contains(&cur) {
            break;
        }
        let Some(conv) = chat(api, &cur).await else { break };
        ids.push(cur);
        cur = field(Some(&conv), "parent_conv_id");
    }
    ids
}

fn live(plan: &Value) -> bool {
    let st = s(&plan["status"]);
    !matches!(if st.is_empty() { "open" } else { st.as_str() }, "archived" | "finished" | "completed")
}

/// `_plan_belongs_to_group`.
async fn belongs_to_group(api: &Api, plan: &Value, lead: &Value, ids: &[String]) -> bool {
    let wanted = |who: String| ids.contains(&who);
    if flatten(nodes_of(plan)).into_iter().any(|n| wanted(s(&n["assignee"])) || wanted(s(&n["planned_assignee"]))) {
        return true;
    }
    if wanted(field(Some(lead), "parent_conv_id")) {
        return true;
    }
    let folder = field(Some(lead), "folder_id");
    !folder.is_empty() && folder == field(chat(api, &ids[0]).await.as_ref(), "folder_id")
}

/// The lead named by each group above the chat, nearest first: `(group, lead)`.
async fn group_leads(api: &Api, ids: &[String]) -> Vec<String> {
    let mut leads = Vec::new();
    for gid in ids.iter().skip(1) {
        leads.push(field(chat(api, gid).await.as_ref(), "leader_conv_id"));
    }
    leads
}

/// `team_plan_for`: the live plan of this chat's team when another chat owns it.
pub async fn team_plan_for(api: &Api, chat_id: &str, root: &str) -> Res<Option<Value>> {
    let ids = chat_and_group_ids(api, chat_id).await;
    if ids.is_empty() {
        return Ok(None);
    }
    for lead in group_leads(api, &ids).await {
        if lead.is_empty() || lead == ids[0] {
            continue;
        }
        let Some(lead_conv) = chat(api, &lead).await else { continue };
        let Some(plan) = load_plan(api, &lead, root).await?.map(Value::Object) else { continue };
        if live(&plan) && belongs_to_group(api, &plan, &lead_conv, &ids).await {
            return Ok(Some(plan));
        }
    }
    let view = assigned_plan_view(api, chat_id, root, false).await.ok().flatten();
    if let Some(view) = view.filter(|v| flatten(nodes_of(v)).into_iter().any(|n| !is_done(&status(n)))) {
        if let Some(plan) = load_plan(api, &s(&view["chat_id"]), root).await?.map(Value::Object).filter(live) {
            return Ok(Some(plan));
        }
    }
    Ok(None)
}

fn title_of(plan: &Value) -> String {
    let title = s(&plan["title"]);
    if title.is_empty() { "Plan".into() } else { title }
}

/// `_no_plan_error`: said so a team member edits its team's plan instead of making one.
pub async fn no_plan_error(api: &Api, chat_id: &str, root: &str) -> String {
    match team_plan_for(api, chat_id, root).await.ok().flatten() {
        None => "plan not found — call ducky_create_plan first".into(),
        Some(team) => format!(
            "This chat has no plan of its own: it works in its team's plan “{}” (coordinator chat {}). Tick or annotate your steps with ducky_plan_update_node(node_id=<step id>); ducky_get_plan lists them. Never make a second plan.",
            title_of(&team),
            s(&team["chat_id"])
        ),
    }
}

/// `_refuse_if_on_team_plan`.
pub async fn refuse_if_on_team_plan(api: &Api, chat_id: &str, root: &str) -> Res<()> {
    let Some(team) = team_plan_for(api, chat_id, root).await? else { return Ok(()) };
    let lead = s(&team["chat_id"]);
    Err(format!(
        "This chat is on its team's plan “{}” (coordinator chat {lead}). A team works in ONE plan, so don't make another. To split your step, add sub-steps under it there: ducky_plan_add_node(chat_id=\"{lead}\", parent_id=<your step id>, content=..., body_markdown=...). Work outside your steps: ask the coordinator to add a step for it. Work that is not the team's: leave the team first (ducky_group_remove_member with no arguments), then make your own plan.",
        title_of(&team)
    ))
}

/// `_refuse_if_lead_has_no_plan`: a member whose lead has no plan yet makes none either.
pub async fn refuse_if_lead_has_no_plan(api: &Api, chat_id: &str, root: &str) -> Res<()> {
    let ids = chat_and_group_ids(api, chat_id).await;
    for lead in group_leads(api, &ids).await {
        if lead.is_empty() || lead == ids[0] || chat(api, &lead).await.is_none() {
            continue;
        }
        let plan = load_plan(api, &lead, root).await?;
        if plan.as_ref().is_none_or(|p| p.get("status").is_some_and(|st| st == "archived")) {
            return Err(format!(
                "This chat is in a team whose lead (chat {lead}) has no plan yet. A team works in ONE plan, its lead's, so don't make one of your own: do the task you were given. If the work needs a plan, say so in your answer; the lead writes it."
            ));
        }
    }
    Ok(())
}

/// `_edit_target`: the chat whose plan a step edit lands in.
pub async fn edit_target(api: &Api, chat_id: &str, step: &str, root: &str) -> Res<String> {
    let cid = chat_id.trim().to_string();
    if cid.is_empty() {
        return Ok(cid);
    }
    let sid = step.trim();
    let holds = |plan: &Value| sid.is_empty() || has_step(plan, sid);
    if load_plan(api, &cid, root).await?.map(Value::Object).is_some_and(|own| holds(&own)) {
        return Ok(cid);
    }
    if let Some(team) = team_plan_for(api, &cid, root).await.ok().flatten().filter(|t| holds(t)) {
        let lead = s(&team["chat_id"]);
        return Ok(if lead.is_empty() { cid } else { lead });
    }
    // A member's finished sub plan still takes its edits (un-X a step, fix a note).
    if !sid.is_empty() {
        let lead = assigned_plan_view(api, &cid, root, false).await.ok().flatten().map(|v| s(&v["chat_id"])).unwrap_or_default();
        if !lead.is_empty() && load_plan(api, &lead, root).await?.is_some_and(|plan| has_step(&Value::Object(plan), sid)) {
            return Ok(lead);
        }
    }
    Ok(cid)
}

/// `_with_waiting`: a copy of the step (and its steps) with the unfinished steps it needs.
fn with_waiting(plan: &Value, node: &Value) -> Value {
    let mut row = node.clone();
    if !is_done(&status(node)) {
        let pending = waiting_on(plan, node);
        if !pending.is_empty() {
            row["waiting_on"] = Value::Array(pending);
        }
    }
    if !children(node).is_empty() {
        row["children"] = children(node).iter().map(|c| with_waiting(plan, c)).collect();
    }
    row
}

fn two_plans_message(chat_id: &str, by_plan: &[(String, &Value, Vec<&Value>)]) -> String {
    let rows: Vec<String> = by_plan
        .iter()
        .map(|(owner, plan, nodes)| {
            let steps: Vec<String> = nodes.iter().map(|n| format!("`{}`", s(&n["id"]))).collect();
            format!("“{}” (coordinator chat {owner}: steps {})", title_of(plan), steps.join(", "))
        })
        .collect();
    format!(
        "Chat {chat_id} has open steps in {} plans: {}. Its coordinator fixes this in one call: keep the steps in the plan this chat works on now and unassign the others with ducky_plan_update_node(chat_id=<that plan's coordinator>, node_id=<step>, assignee=\"\"), or pause the other plan with ducky_update_plan(chat_id=<its coordinator>, status=\"paused\").",
        by_plan.len(),
        rows.join("; ")
    )
}

/// `assigned_plan_view`: the part of a team plan assigned to this chat or a group above
/// it, read-only (edits go to `assigned_from.chat_id`).
pub async fn assigned_plan_view(api: &Api, chat_id: &str, root: &str, report_ambiguity: bool) -> Res<Option<Value>> {
    let ids = chat_and_group_ids(api, chat_id).await;
    if ids.is_empty() {
        return Ok(None);
    }
    let alive: BTreeSet<String> = all_chats(api).await.iter().map(|c| s(&c["id"])).collect();
    let plans: Vec<Value> = list_plans(api, root)
        .await?
        .into_iter()
        .filter(|p| s(&p["chat_id"]) != ids[0] && p["status"] != "archived" && alive.contains(&s(&p["chat_id"])))
        .collect();
    let leads: BTreeSet<String> = group_leads(api, &ids).await.into_iter().filter(|l| !l.is_empty()).collect();
    for wanted in &ids {
        let matches: Vec<(&Value, &Value)> =
            plans.iter().flat_map(|p| flatten(nodes_of(p)).into_iter().filter(|n| s(&n["assignee"]) == *wanted).map(move |n| (p, n))).collect();
        // Work still to do outranks finished parts; several open steps in ONE plan is ordinary.
        let mut by_plan: Vec<(String, &Value, Vec<&Value>)> = Vec::new();
        for (p, n) in &matches {
            if matches!(s(&p["status"]).as_str(), "finished" | "completed") || matches!(s(&n["status"]).as_str(), "completed" | "cancelled") {
                continue;
            }
            let owner = s(&p["chat_id"]);
            match by_plan.iter_mut().find(|(o, _, _)| *o == owner) {
                Some(row) => row.2.push(n),
                None => by_plan.push((owner, p, vec![n])),
            }
        }
        if by_plan.len() > 1 {
            // Open steps in two plans: the plan of this chat's own team lead wins.
            let own: Vec<_> = by_plan.iter().filter(|(o, _, _)| leads.contains(o)).cloned().collect();
            if own.len() != 1 {
                if report_ambiguity {
                    return Err(two_plans_message(chat_id, &by_plan));
                }
                return Ok(None);
            }
            by_plan = own;
        }
        let (plan, nodes): (&Value, Vec<&Value>) = if let Some((_, plan, nodes)) = by_plan.into_iter().next() {
            let inner: BTreeSet<String> = nodes.iter().flat_map(|n| flatten(children(n))).map(id).collect();
            (plan, nodes.into_iter().filter(|n| !inner.contains(&id(n))).collect())
        } else if let Some(first) = matches.first() {
            // Only finished parts: the latest one, read-only.
            let latest = matches.iter().fold(*first, |best, m| if super::tree::stamp(m.0, "updated_at", "updated_at") > super::tree::stamp(best.0, "updated_at", "updated_at") { *m } else { best });
            (latest.0, vec![latest.1])
        } else {
            continue;
        };
        let title = title_of(plan);
        let nodes: Vec<Value> = nodes.into_iter().map(|n| with_waiting(plan, n)).collect();
        let first = &nodes[0];
        let heading = match nodes.len() {
            1 if !children(first).is_empty() => format!("Your sub plan in “{title}”"),
            1 => format!("Your step in “{title}”"),
            n => format!("Your {n} steps in “{title}”"),
        };
        let todos: Vec<Value> = flatten(&nodes).into_iter().map(|n| json!({"id": n["id"], "content": n["content"], "status": n["status"]})).collect();
        let owner = s(&plan["chat_id"]);
        let plan_status = if truthy(&plan["status"]) { s(&plan["status"]) } else { "open".to_string() };
        let body = if nodes.len() == 1 { s(&first["body_markdown"]) } else { String::new() };
        let node_ids: Vec<String> = nodes.iter().map(|n| s(&n["id"])).collect();
        return Ok(Some(json!({
            "id": s(&plan["plan_id"]),
            "kind": "project",
            "chat_id": owner,
            "title": heading,
            "overview": format!("Part of the plan “{title}”."),
            "body_markdown": body,
            "status": plan_status,
            "todos": todos,
            "updated_at": plan["updated_at"],
            "assigned_from": {
                "chat_id": owner,
                "node_id": s(&first["id"]),
                "node_ids": node_ids,
                "plan_title": title,
                "assignee": wanted,
            },
            "nodes": nodes,
        })));
    }
    Ok(None)
}

/// `load_plan_view`: open steps in the team's plan outrank a plan of the chat's own.
pub async fn load_plan_view(api: &Api, chat_id: &str, root: &str) -> Res<Option<Value>> {
    let own = load_plan(api, chat_id, root).await?.map(Value::Object);
    let own_live = own.as_ref().is_some_and(|p| p["status"] != "archived");
    let view = match assigned_plan_view(api, chat_id, root, true).await {
        Ok(view) => view,
        Err(_) if own_live => return Ok(own),
        Err(err) => return Err(err),
    };
    if let Some(view) = view.as_ref() {
        if !own_live || flatten(nodes_of(view)).into_iter().any(|n| !is_done(&status(n))) {
            return Ok(Some(view.clone()));
        }
    }
    Ok(if own_live { own } else { view })
}

/// `_group_short_name`: "Island Media Kit — Edit & Render" → "Edit & Render".
fn group_short_name(title: &str) -> String {
    let name = title.trim();
    name.rsplit_once(" — ").map_or(name, |(_, last)| last).trim().to_string()
}

/// `_with_inferred_owners`: unassigned steps that name a group the lead runs carry
/// `assignee_inferred` = that group.
fn with_inferred_owners(plan: Value, lead_id: &str, chats: &[Value]) -> Value {
    let groups: Vec<(String, String)> = chats
        .iter()
        .filter(|c| truthy(&c["is_group"]) && s(&c["leader_conv_id"]).trim() == lead_id)
        .map(|c| (s(&c["id"]), group_short_name(&s(&c["title"]))))
        .filter(|(_, name)| name.chars().count() >= 4)
        .collect();
    if groups.is_empty() {
        return plan;
    }
    fn walk(nodes: &[Value], groups: &[(String, String)]) -> Vec<Value> {
        nodes
            .iter()
            .map(|node| {
                let mut row = node.clone();
                if !truthy(&node["assignee"]) {
                    let text = s(&node["content"]).to_lowercase();
                    let best = groups.iter().filter(|(_, name)| text.contains(&name.to_lowercase())).map(|(gid, name)| (name.chars().count(), gid)).max();
                    if let Some((_, gid)) = best {
                        row["assignee_inferred"] = json!(gid);
                    }
                }
                if !children(node).is_empty() {
                    row["children"] = Value::Array(walk(children(node), groups));
                }
                row
            })
            .collect()
    }
    let mut plan = plan;
    plan["nodes"] = Value::Array(walk(nodes_of(&plan), &groups));
    plan
}

/// `with_team_links`: display links between a team's main plan and its members' own
/// plans; never saved.
pub async fn with_team_links(api: &Api, plan: Value, chat_id: &str, root: &str) -> Value {
    if !plan.is_object() || truthy(&plan["assigned_from"]) {
        return plan;
    }
    let chats = all_chats(api).await;
    let mut plan = with_inferred_owners(plan, chat_id, &chats);
    let ids = chat_and_group_ids(api, chat_id).await;
    for hub_id in ids.iter().skip(1) {
        let hub = match chats.iter().find(|c| s(&c["id"]) == *hub_id) {
            Some(hub) => Some(hub.clone()),
            None => chat(api, hub_id).await,
        };
        let lead = field(hub.as_ref(), "leader_conv_id");
        if lead.is_empty() || lead == chat_id {
            continue;
        }
        let Some(main) = load_plan(api, &lead, root).await.ok().flatten().map(Value::Object).filter(|m| m["status"] != "archived") else { continue };
        let main = with_inferred_owners(main, &lead, &chats);
        let owner = |n: &Value| if truthy(&n["assignee"]) { s(&n["assignee"]) } else { s(&n["assignee_inferred"]) };
        let node_id = flatten(nodes_of(&main)).into_iter().find(|n| ids.contains(&owner(n))).map(|n| s(&n["id"])).unwrap_or_default();
        plan["team_plan"] = json!({"chat_id": lead, "title": title_of(&main), "node_id": node_id});
        return plan;
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_that_name_a_group_get_it_as_their_owner() {
        let chats = [
            json!({"id": "g1", "is_group": true, "leader_conv_id": "lead", "title": "Kit — Edit & Render"}),
            json!({"id": "g2", "is_group": true, "leader_conv_id": "lead", "title": "Kit — Render"}),
            json!({"id": "g3", "is_group": true, "leader_conv_id": "other", "title": "Docs"}),
        ];
        let plan = json!({"nodes": [
            {"id": "a", "content": "Edit & Render group cuts", "children": [{"id": "a1", "content": "render it", "children": []}]},
            {"id": "b", "content": "Edit & Render", "assignee": "m", "children": []},
        ]});
        let out = with_inferred_owners(plan, "lead", &chats);
        assert_eq!(out["nodes"][0]["assignee_inferred"], "g1", "the longest name wins");
        assert_eq!(out["nodes"][0]["children"][0]["assignee_inferred"], "g2");
        assert_eq!(out["nodes"][1].get("assignee_inferred"), None);
        assert_eq!(group_short_name(" Solo "), "Solo");
    }

    #[test]
    fn a_waiting_step_says_what_it_waits_for() {
        let plan = json!({"nodes": [
            {"id": "a", "content": "A", "status": "pending", "children": []},
            {"id": "b", "content": "B", "status": "pending", "after": ["a"], "children": []},
        ]});
        let row = with_waiting(&plan, &plan["nodes"][1]);
        assert_eq!(row["waiting_on"][0]["id"], "a");
        assert_eq!(with_waiting(&plan, &plan["nodes"][0]).get("waiting_on"), None);
    }
}
