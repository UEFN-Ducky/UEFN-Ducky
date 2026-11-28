//! What a written plan does next (`plan_hooks.after_save`): the lead's notice, then for
//! each step this save finished its hand-overs and the seats waiting on it, then the
//! hand-overs of the sections it closed, innermost first. Nothing here fails the save: a
//! hand-over that cannot move becomes a point for the lead.
//!
//! [`after_save`] is what [`super::store::save_plan`] runs; [`lead_point`] is the step it
//! adds for the lead.

use std::path::Path;

use serde_json::{json, Value};

use super::hooks;
use super::tree::{children, cut, flatten, id, new_id, nodes_of, normalize_node, owners_of, s, status};
use crate::agent::teams::{broker, seats};
use crate::api::Api;
use crate::store::pyjson::pystr;

/// Why a start-later seat is the lead's to start, until swarms are built here.
const NO_SEATS: &str = "this backend does not seat swarm groups yet";

/// `_after_save`'s order: the steps this save completed, then the sections, innermost first.
pub fn done_order(before: &Value, after: &Value) -> Vec<Value> {
    let was: std::collections::HashMap<String, String> = flatten(nodes_of(before)).into_iter().map(|n| (id(n), status(n))).collect();
    let done: Vec<&Value> = flatten(nodes_of(after)).into_iter().filter(|n| status(n) == "completed" && was.get(&id(n)).map(String::as_str) != Some("completed")).collect();
    let steps = done.iter().filter(|n| children(n).is_empty());
    let sections = done.iter().rev().filter(|n| !children(n).is_empty());
    steps.chain(sections).map(|n| (*n).clone()).collect()
}

/// `_owner`: the node's assignee, else the nearest assigned section above it.
pub fn owner(plan: &Value, node_id: &str) -> String {
    owners_of(nodes_of(plan), node_id).pop().unwrap_or_default()
}

/// `swarm_build.read_records`: every swarm's `swarm.json` under `<root>/.ducky/swarms`;
/// no root, no records.
#[allow(clippy::disallowed_methods)]
fn read_records(root: &str) -> Vec<Value> {
    if root.trim().is_empty() {
        return Vec::new();
    }
    let base = Path::new(root).join(".ducky").join("swarms");
    let mut names: Vec<_> = std::fs::read_dir(&base).map(|it| it.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
    names.sort();
    names.into_iter().filter_map(|name| std::fs::read_to_string(base.join(name).join("swarm.json")).ok()).filter_map(|t| serde_json::from_str::<Value>(&t).ok()).filter(Value::is_object).collect()
}

/// `handovers_for`: the `Hands over:` rows `node_id` gives.
pub fn handovers<'a>(records: &'a [Value], node_id: &str) -> Vec<&'a Value> {
    records.iter().flat_map(|r| r["handovers"].as_array().into_iter().flatten()).filter(|h| s(&h["from_section"]) == node_id).collect()
}

/// Seats of this plan's swarms that wait for `step_id`.
pub fn waits_on(records: &[Value], plan: &Value, step_id: &str) -> bool {
    let keys = [s(&plan["id"]), s(&plan["chat_id"])];
    let ours = records.iter().filter(|r| keys.iter().any(|k| !k.is_empty() && s(&r["plan_id"]) == *k));
    ours.flat_map(|r| r["waiting"].as_array().into_iter().flatten()).any(|w| s(&w["after"]) == step_id)
}

/// `_lead_point`: an unassigned step at the top of the lead's plan.
pub fn lead_point(content: &str, body: &str) -> Option<Value> {
    normalize_node(&json!({"id": new_id(10), "content": cut(content, 200), "status": "pending", "kind": "", "body_markdown": body, "children": [], "assignee": ""}), None)
}

/// `plan_hooks.after_save`: send the lead's notice, then run each finished node's hooks.
/// Gives the lead points to add (content, notes).
/// ponytail: inline under the plan's lock, not off the call path as Python's queue is;
/// `acknowledge_saved_plan` is skipped (the Rust broker keeps no report threads yet) and
/// so is the Finish team card (`ducky_finish_team.finish_card` is the tools seat's).
pub async fn after_save(api: &Api, previous: &Value, plan: &Value, reports: &[Value]) -> Vec<(String, String)> {
    let lead = s(&plan["chat_id"]);
    if let Some((sender, body)) = hooks::notice(plan, reports) {
        // Stored reports stay on the plan when delivery is unavailable.
        if let Ok(mail) = broker::shared(api).await {
            let _ = mail.notice(&sender, &lead, &body, crate::store::now()).await;
        }
    }
    let done = done_order(previous, plan);
    if done.is_empty() {
        return Vec::new();
    }
    // The swarms of the open island (`PanelSwarmApi.project_root`), whatever the plan's root.
    let root = crate::api::settings::load(api).await.map(|s| pystr(s.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    let records = tokio::task::spawn_blocking(move || read_records(&root)).await.unwrap_or_default();
    let mut points = Vec::new();
    for node in &done {
        let nid = id(node);
        hand_over(api, plan, &nid, &records, &mut points).await;
        if children(node).is_empty() && waits_on(&records, plan, &nid) {
            points.push((
                format!("Start the seats waiting on {nid} by hand"),
                format!("Seating the swarm groups that wait for `{nid}` failed: {NO_SEATS}. Invite and assign them with ducky_group_invite and ducky_plan_update_node(assignee=...)."),
            ));
        }
    }
    points
}

/// `hand_over`: move each row's files from the giver's lane to the receiver's.
async fn hand_over(api: &Api, plan: &Value, node_id: &str, records: &[Value], points: &mut Vec<(String, String)>) {
    let lead = s(&plan["chat_id"]);
    for row in handovers(records, node_id) {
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
    }

    #[test]
    fn records_name_hand_overs_and_waiting_seats() {
        let records = [
            json!({"plan_id": "lead", "handovers": [{"from_section": "s", "to_section": "t", "paths": ["x"]}], "waiting": [{"after": "a"}]}),
            json!({"plan_id": "else", "waiting": [{"after": "b"}]}),
        ];
        assert_eq!(handovers(&records, "s").len(), 1);
        assert!(handovers(&records, "t").is_empty());
        assert!(waits_on(&records, &plan(), "a") && !waits_on(&records, &plan(), "b"));
        let point = lead_point(&"x".repeat(300), "why").unwrap_or_default();
        assert_eq!((s(&point["content"]).chars().count(), s(&point["assignee"]), s(&point["status"])), (200, String::new(), "pending".to_string()));
        assert!(read_records("").is_empty());
    }
}
