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
use super::tree::{children, cut, flatten, id, new_id, nodes_of, normalize_node, open_ids, owners_of, s, status};
use crate::agent::teams::{broker, seats, swarm};
use crate::api::Api;
use crate::store::pyjson::pystr;

/// `_after_save`'s order: the steps this save completed, then the sections, innermost first.
pub fn done_order(before: &Value, after: &Value) -> Vec<Value> {
    let was: HashMap<String, String> = flatten(nodes_of(before)).into_iter().map(|n| (id(n), status(n))).collect();
    let done: Vec<&Value> = flatten(nodes_of(after)).into_iter().filter(|n| status(n) == "completed" && was.get(&id(n)).map(String::as_str) != Some("completed")).collect();
    let steps = done.iter().filter(|n| children(n).is_empty());
    let sections = done.iter().rev().filter(|n| !children(n).is_empty());
    steps.chain(sections).map(|n| (*n).clone()).collect()
}

/// The steps this save took off the plan (cancelled, or under a section that was): who waited
/// for one can go on, as after a finished step.
fn dropped(before: &Value, after: &Value) -> Vec<String> {
    let (was, now) = (open_ids(before), open_ids(after));
    let steps = flatten(nodes_of(after)).into_iter().filter(|n| children(n).is_empty() && status(n) != "completed");
    steps.map(id).filter(|nid| was.contains(nid) && !now.contains(nid)).collect()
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
    let (done, dropped) = (done_order(previous, plan), dropped(previous, plan));
    if done.is_empty() && dropped.is_empty() {
        return next;
    }
    // The swarms of the open island (`PanelSwarmApi.project_root`), whatever the plan's root.
    let root = crate::api::settings::load(api).await.map(|s| pystr(s.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    let owned = root.clone();
    let records = tokio::task::spawn_blocking(move || swarm::read_records(&owned)).await.unwrap_or_default();
    for node in &done {
        let nid = id(node);
        hand_over(api, plan, &nid, &records, &mut next.points).await;
        if children(node).is_empty() {
            start_waiting_seats(api, plan, &nid, &root, &mut next).await;
        }
    }
    for nid in &dropped {
        start_waiting_seats(api, plan, nid, &root, &mut next).await;
    }
    next
}

/// `start_waiting_seats`: a swarm built from the plan records the plan's id; one built
/// from a preview, the lead's chat.
async fn start_waiting_seats(api: &Api, plan: &Value, step_id: &str, root: &str, next: &mut Next) {
    let mut keys = vec![s(&plan["id"])];
    if !keys.contains(&s(&plan["chat_id"])) {
        keys.push(s(&plan["chat_id"]));
    }
    for key in keys.iter().filter(|k| !k.is_empty()) {
        let seated = swarm::on_step_completed(api, root, plan, key, step_id).await;
        next.assign.extend(seated.assign);
        let err = seated.failed;
        if !err.is_empty() {
            next.points.push((
                format!("Start the seats waiting on {step_id} by hand"),
                format!("Seating the swarm groups that wait for `{step_id}` failed: {err}. Invite and assign them with ducky_group_invite and ducky_plan_update_node(assignee=...)."),
            ));
            return;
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
        assert_eq!(order, ["b", "in", "s"]);
        assert_eq!(owner(&plan(), "b"), "m1");
        assert_eq!(owner(&plan(), "c"), "");
        let point = lead_point(&"x".repeat(300), "why").unwrap_or_default();
        assert_eq!((s(&point["content"]).chars().count(), s(&point["assignee"]), s(&point["status"])), (200, String::new(), "pending".to_string()));
    }

    #[test]
    fn a_cancelled_step_or_section_frees_who_waited_for_it() {
        let mut before = plan();
        for at in [0, 1] {
            before["nodes"][0]["children"][at]["status"] = json!("pending");
        }
        before["nodes"][0]["children"][1]["children"][0]["status"] = json!("pending");
        before["nodes"][0]["status"] = json!("in_progress");
        assert!(dropped(&before, &before).is_empty());
        let mut after = before.clone();
        after["nodes"][0]["children"][0]["status"] = json!("cancelled");
        assert_eq!(dropped(&before, &after), ["a"]);
        after["nodes"][0]["status"] = json!("cancelled");
        assert_eq!(dropped(&before, &after), ["a", "b"], "b still says pending, under a cancelled section");
        assert!(dropped(&before, &plan()).is_empty(), "finished steps are done_order's");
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
