//! What a written plan does next (`plan_hooks.after_save`): the lead's own change answers
//! the reports it covers, the lead hears what was finished, then for each step this save
//! finished its hand-overs and the seats waiting on it, then the hand-overs of the sections
//! it closed, innermost first. Nothing here fails the save: what cannot be done becomes a
//! point for the lead.
//!
//! [`after_save`] is what [`super::store::save_plan`] runs; [`lead_point`] is the step it
//! adds for the lead.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::hooks::{self, Caller};
use super::tree::{children, cut, flatten, id, is_done, new_id, nodes_of, normalize_node, owners_of, s, status};
use crate::agent::teams::{broker, seats, swarm};
use crate::api::Api;
use crate::store::pyjson::pystr;

/// `_after_save`'s order: the steps this save finished (`completed` or `cancelled`), then the
/// sections, innermost first.
pub fn done_order(before: &Value, after: &Value) -> Vec<Value> {
    let was: HashMap<String, String> = flatten(nodes_of(before)).into_iter().map(|n| (id(n), status(n))).collect();
    let done: Vec<&Value> = flatten(nodes_of(after))
        .into_iter()
        .filter(|n| is_done(&status(n)) && !was.get(&id(n)).is_some_and(|st| is_done(st)))
        .collect();
    let steps = done.iter().filter(|n| children(n).is_empty());
    let sections = done.iter().rev().filter(|n| !children(n).is_empty());
    steps.chain(sections).map(|n| (*n).clone()).collect()
}

/// Overlay newly woken `(section_id, conv_id)` assignments onto a copy of `plan` so
/// `hand_over` sees deferred receivers immediately on the same save.
fn apply_assignments(plan: &Value, assigns: &[(String, String)]) -> Value {
    fn patch(nodes: &mut [Value], by_id: &HashMap<&str, &str>) {
        for node in nodes.iter_mut() {
            if let Some(cid) = by_id.get(id(node).as_str()) {
                node["assignee"] = json!(cid);
            }
            if let Some(kids) = node.get_mut("children").and_then(Value::as_array_mut) {
                patch(kids, by_id);
            }
        }
    }
    let mut copy = plan.clone();
    let by_id: HashMap<&str, &str> = assigns.iter().map(|(nid, cid)| (nid.as_str(), cid.as_str())).collect();
    if let Some(nodes) = copy.get_mut("nodes").and_then(Value::as_array_mut) {
        patch(nodes, &by_id);
    }
    copy
}

/// `_owner`: the node's assignee, else the nearest assigned section above it.
pub fn owner(plan: &Value, node_id: &str) -> String {
    owners_of(nodes_of(plan), node_id).pop().unwrap_or_default()
}

/// `_lead_point`: an unassigned step at the top of the lead's plan.
pub fn lead_point(content: &str, body: &str) -> Option<Value> {
    normalize_node(&json!({"id": new_id(10), "content": cut(content, 200), "status": "pending", "kind": "", "body_markdown": body, "children": [], "assignee": ""}), None)
}

/// The nodes `acknowledge_plan_changes` compares: id → (the node without its children, its
/// owner, its parent).
fn rows(nodes: &[Value], owner: &str, parent: &str, out: &mut HashMap<String, (Value, String, String)>) {
    for node in nodes {
        // `n.get("assignee") or owner`: a missing assignee is the owner's, not "None".
        let assigned = node.get("assignee").filter(|a| crate::store::pyjson::truthy(a)).map(pystr).unwrap_or_else(|| owner.to_string());
        let mut bare = node.clone();
        if let Some(row) = bare.as_object_mut() {
            row.shift_remove("children");
        }
        out.insert(id(node), (bare, assigned.clone(), parent.to_string()));
        rows(children(node), &assigned, &id(node), out);
    }
}

/// `acknowledge_plan_changes`: the lead's own change answers the reports of the members
/// whose part it changed (themselves or through a group).
pub async fn acknowledge_plan_changes(api: &Api, previous: &Value, plan: &Value, actor: &str) -> Result<(), String> {
    let lead = s(&plan["chat_id"]);
    if actor.is_empty() || actor != lead || previous["nodes"] == plan["nodes"] {
        return Ok(());
    }
    let (mut before, mut after) = (HashMap::new(), HashMap::new());
    rows(nodes_of(previous), "", "", &mut before);
    rows(nodes_of(plan), "", "", &mut after);
    let owners: HashSet<String> = before
        .keys()
        .chain(after.keys())
        .filter(|nid| before.get(*nid) != after.get(*nid))
        .flat_map(|nid| [before.get(nid), after.get(nid)])
        .flatten()
        .map(|row| row.1.clone())
        .filter(|o| !o.is_empty())
        .collect();
    if owners.is_empty() {
        return Ok(());
    }
    let mail = broker::shared(api).await?;
    let members: HashSet<String> = mail.unanswered_reports(&lead).await.iter().map(|r| s(&r["from"])).collect();
    for member in members {
        if super::team::chat_and_group_ids(api, &member).await.iter().any(|cid| owners.contains(cid)) {
            mail.acknowledge_reports(&lead, &member).await?;
        }
    }
    Ok(())
}

/// What a save leaves for the plan it holds: points for the lead (content, notes), and
/// sub plans to assign to the seats just started (node id, chat id).
#[derive(Debug, Default)]
pub struct Next {
    pub points: Vec<(String, String)>,
    pub assign: Vec<(String, String)>,
}

/// `plan_hooks.after_save`.
/// ponytail: inline under the plan's lock, not off the call path as Python's queue is; the
/// Finish team card (`ducky_finish_team.finish_card`) is the tools seat's.
pub async fn after_save(api: &Api, previous: &Value, plan: &Value, reports: &[Value], caller: &Caller) -> Next {
    let lead = s(&plan["chat_id"]);
    // `acknowledge_saved_plan`: only the lead's own agent call; a lost one leaves the report.
    let _ = acknowledge_plan_changes(api, previous, plan, &caller.conv_id).await;
    if let Some((sender, body)) = hooks::notice(plan, reports) {
        // Stored reports stay on the plan when delivery is unavailable.
        if let Ok(mail) = broker::shared(api).await {
            let _ = mail.notice(&sender, &lead, &body, crate::store::now()).await;
        }
    }
    let mut next = Next::default();
    let done = done_order(previous, plan);
    // The swarms of the open island (`PanelSwarmApi.project_root`), whatever the plan's root.
    let root = crate::api::settings::load(api).await.map(|s| pystr(s.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    let owned = root.clone();
    let records = tokio::task::spawn_blocking(move || swarm::read_records(&owned)).await.unwrap_or_default();
    let plan_keys: Vec<String> = [s(&plan["id"]), s(&plan["chat_id"])].into_iter().filter(|k| !k.is_empty()).collect();
    let has_waiting = records.iter().any(|r| plan_keys.contains(&s(&r["plan_id"])) && r["waiting"].as_array().is_some_and(|w| !w.is_empty()));
    if done.is_empty() && !has_waiting {
        return next;
    }
    // Wake newly-ready waiting seats BEFORE hand_over so Hands over: into a deferred receiver
    // sees the newly assigned chat id on this same save.
    if has_waiting {
        let done_ids: HashSet<String> = done.iter().map(id).collect();
        start_waiting_seats(api, plan, &done_ids, &root, &mut next).await;
    }
    let effective = (!next.assign.is_empty()).then(|| apply_assignments(plan, &next.assign));
    let handover_plan = effective.as_ref().unwrap_or(plan);
    for node in &done {
        let nid = id(node);
        hand_over(api, handover_plan, &nid, &records, &mut next.points).await;
    }
    next
}

/// `start_waiting_seats`: wake any waiting seats/groups in this plan's swarms that are now ready.
async fn start_waiting_seats(api: &Api, plan: &Value, done_ids: &HashSet<String>, root: &str, next: &mut Next) {
    match swarm::on_plan_saved(api, root, plan, done_ids).await {
        Ok(seated) => next.assign.extend(seated.assign),
        Err(err) => {
            let mut ids: Vec<String> = done_ids.iter().cloned().collect();
            ids.sort();
            let what = if ids.is_empty() { s(&plan["id"]) } else { ids.join(", ") };
            next.points.push((
                format!("Start the seats waiting on {what} by hand"),
                format!("Seating the swarm groups that wait for `{what}` failed: {err}. Invite and assign them with ducky_group_invite and ducky_plan_update_node(assignee=...)."),
            ));
        }
    }
}

/// `hand_over`: move each row's files from the giver's lane to the receiver's.
async fn hand_over(api: &Api, plan: &Value, node_id: &str, records: &[Value], points: &mut Vec<(String, String)>) {
    let lead = s(&plan["chat_id"]);
    for row in swarm::handovers(records, node_id) {
        let paths: Vec<String> = row["paths"].as_array().into_iter().flatten().map(pystr).collect();
        let (giver, receiver) = (owner(plan, &s(&row["from_section"])), owner(plan, &s(&row["to_section"])));
        let moved = if giver.is_empty() || receiver.is_empty() { Err("the giving or receiving section has no owner".to_string()) } else { seats::move_lane(api, &giver, &receiver, &paths).await };
        let listed = paths.join(", ");
        match moved {
            Ok(()) => {
                let text = format!("Files handed to {receiver}: {listed}");
                let mut to = vec![lead.clone()];
                if receiver != lead {
                    to.push(receiver.clone());
                }
                let notes = to.into_iter().filter(|cid| !cid.is_empty()).map(|cid| json!({"type": "plan_note", "conv_id": cid, "plan_id": s(&plan["id"]), "text": text}));
                api.publish(notes.collect());
            }
            Err(err) => {
                let who = |v: &str| if v.is_empty() { "?".to_string() } else { v.to_string() };
                points.push((
                    format!("Move lane by hand: {listed} from {} to {}", who(&giver), who(&receiver)),
                    format!("The automatic hand-over after `{node_id}` failed: {err}. Use ducky_group_set_lane to take these paths out of the giver's lane and add them to the receiver's."),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Value {
        json!({"id": "p", "chat_id": "lead", "nodes": [
            {"id": "s", "assignee": "m1", "status": "completed", "children": [
                {"id": "a", "status": "completed", "children": []},
                {"id": "in", "status": "completed", "children": [{"id": "b", "status": "completed", "children": []}]}]},
            {"id": "c", "status": "cancelled", "children": []},
        ]})
    }

    #[test]
    fn steps_first_then_the_sections_innermost_first() {
        let before = json!({"nodes": [{"id": "a", "status": "completed"}]});
        let order: Vec<String> = done_order(&before, &plan()).iter().map(id).collect();
        assert_eq!(order, ["b", "c", "in", "s"]);
        let already_cancelled = json!({"nodes": [{"id": "a", "status": "completed"}, {"id": "c", "status": "cancelled"}]});
        let order2: Vec<String> = done_order(&already_cancelled, &plan()).iter().map(id).collect();
        assert_eq!(order2, ["b", "in", "s"]);
        assert_eq!(owner(&plan(), "b"), "m1");
        assert_eq!(owner(&plan(), "c"), "");
        let assigned = apply_assignments(&plan(), &[("c".into(), "m2".into())]);
        assert_eq!(owner(&assigned, "c"), "m2", "newly woken receiver is visible to hand_over");
        let point = lead_point(&"x".repeat(300), "why").unwrap_or_default();
        assert_eq!((s(&point["content"]).chars().count(), s(&point["assignee"]), s(&point["status"])), (200, String::new(), "pending".to_string()));
    }

    #[test]
    fn a_change_is_owned_by_the_assignee_above_it() {
        let mut after = plan();
        after["nodes"][0]["children"][1]["children"][0]["content"] = json!("edited");
        let (mut was, mut now) = (HashMap::new(), HashMap::new());
        rows(nodes_of(&plan()), "", "", &mut was);
        rows(nodes_of(&after), "", "", &mut now);
        let changed: Vec<&String> = now.keys().filter(|k| was.get(*k) != now.get(*k)).collect();
        assert_eq!(changed, ["b"]);
        assert_eq!((now["b"].1.as_str(), now["b"].2.as_str()), ("m1", "in"));
        assert_eq!(now["c"].1, "");
    }
}
