//! What a saved plan tells others (`plan_hooks.py`, `team_plan_events.completion_reports`):
//! the lead's reports for what the save finished, and the chats that re-read their part.
//!
//! Pure: the caller hands in the chats it read, and sends what comes back.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Value};

use super::tree::{children, count_steps, id, is_done, nodes_of, s, status, steps};

/// The agent whose call saved the plan; empty for the person in the plan view.
#[derive(Clone, Debug, Default)]
pub struct Caller {
    pub conv_id: String,
    pub ducky_name: String,
}

/// `assigned_nodes`: each node with its owner, a section's owner passed down to its steps.
fn assigned(nodes: &[Value], owner: &str) -> Vec<(Value, String)> {
    let mut out = Vec::new();
    for node in nodes {
        let own = s(&node["assignee"]);
        let owner = if own.is_empty() { owner.to_string() } else { own };
        out.push((node.clone(), owner.clone()));
        out.extend(assigned(children(node), &owner));
    }
    out
}

/// Python's `round`: halves go to the even number.
fn round_half_even(x: f64) -> i64 {
    let floor = x.floor();
    if (x - floor - 0.5).abs() < f64::EPSILON {
        if floor as i64 % 2 == 0 { floor as i64 } else { floor as i64 + 1 }
    } else {
        x.round() as i64
    }
}

/// `progress_line`: how far a sub plan is, counted from the plan itself.
pub fn progress_line(section: &Value) -> String {
    let section = std::slice::from_ref(section);
    let counts = count_steps(section);
    let (done, total) = (counts["completed"].as_u64().unwrap_or(0), counts["total"].as_u64().unwrap_or(0));
    if total == 0 {
        return "Every step was cancelled".into();
    }
    if done == total {
        return format!("All {total} steps done");
    }
    let following = steps(section).into_iter().find(|st| !is_done(&status(st))).map(|st| s(&st["content"])).unwrap_or_default();
    let pct = round_half_even(100.0 * done as f64 / total as f64);
    format!("Progress: {done}/{total} steps ({pct}%) · next: {following}")
}

/// `completion_reports`: one report per step or section this save finished, in the order it
/// happened; a quiet one stays on the plan without waking the lead.
pub fn completion_reports(before: &Value, after: &Value, caller: &Caller) -> Vec<Value> {
    if nodes_of(before).is_empty() {
        return Vec::new();
    }
    let lead = s(&after["chat_id"]);
    let actor = if caller.conv_id.is_empty() { lead.clone() } else { caller.conv_id.clone() };
    let who = if caller.ducky_name.is_empty() { actor.clone() } else { caller.ducky_name.clone() };
    // The lead's own change is no news to the lead; a tick in the plan view still is.
    let own_quiet = !caller.conv_id.is_empty() && actor == lead;
    let old: HashMap<String, String> = assigned(nodes_of(before), "").into_iter().map(|(n, _)| (id(&n), status(&n))).collect();
    let rows = assigned(nodes_of(after), "");
    let newly: BTreeSet<String> = rows.iter().filter(|(n, _)| is_done(&status(n)) && !old.get(&id(n)).is_some_and(|st| is_done(st))).map(|(n, _)| id(n)).collect();
    let parent: HashMap<String, Value> = rows.iter().flat_map(|(n, _)| children(n).iter().map(|c| (id(c), n.clone()))).collect();
    let up_of = |node_id: &str| parent.get(node_id).cloned();
    let inside_open_sub_plan = |node_id: &str| {
        let mut up = up_of(node_id);
        while let Some(node) = up {
            if !s(&node["assignee"]).is_empty() && !is_done(&status(&node)) {
                return true;
            }
            up = up_of(&id(&node));
        }
        false
    };
    let report = |body: String| {
        let mut row = json!({"sender": actor, "body": body});
        if own_quiet {
            row["quiet"] = json!(true);
        }
        row
    };
    let (mut steps, mut sections) = (Vec::new(), Vec::new());
    for (node, owner) in &rows {
        let nid = id(node);
        if owner.is_empty() || !newly.contains(&nid) {
            continue;
        }
        let st = status(node);
        let section = !children(node).is_empty();
        if st == "completed" && !section && s(&node["assignee"]).is_empty() && up_of(&nid).is_some_and(|up| !newly.contains(&id(&up))) {
            continue; // a point of a sub plan: the lead hears once, when the sub plan is done
        }
        let mut sub = if section { Some(node.clone()) } else { up_of(&nid) };
        while let Some(found) = sub.as_ref().filter(|n| s(&n["assignee"]).is_empty()) {
            sub = up_of(&id(found));
        }
        let progress = sub.map(|sub| format!("{}\n", progress_line(&sub))).unwrap_or_default();
        let kind = if section { "section" } else { "step" };
        let mut row = report(format!("{who} {st} {kind} {} ({nid}).\n{progress}{}", s(&node["content"]), s(&node["body_markdown"])));
        if st == "completed" && inside_open_sub_plan(&nid) {
            row["quiet"] = json!(true);
        }
        if section { sections.push(row) } else { steps.push(row) }
    }
    sections.reverse();
    let mut reports: Vec<Value> = steps.into_iter().chain(sections).collect();
    let team = rows.iter().any(|(_, owner)| !owner.is_empty());
    if team && s(&after["status"]) == "finished" && s(&before["status"]) != "finished" {
        let title = after.get("title").map_or_else(|| "Plan".to_string(), crate::store::pyjson::pystr);
        reports.push(report(format!("{who} finished plan {title}.\n{}", after.get("body_markdown").map(crate::store::pyjson::pystr).unwrap_or_default())));
    }
    reports
}

/// `deliver_reports`' text: one notice for every report that is not quiet; None for none.
pub fn notice(plan: &Value, reports: &[Value]) -> Option<(String, String)> {
    let loud: Vec<&Value> = reports.iter().filter(|r| r["quiet"] != true).collect();
    let first = loud.first()?;
    let closing = if s(&plan["status"]) == "finished" {
        "Every step is finished: check the results and report to the user."
    } else {
        "Ducky starts the members whose work can go on: change the plan only if this result needs it."
    };
    let bodies: Vec<String> = loud.iter().map(|r| s(&r["body"]).trim_end_matches('\n').to_string()).collect();
    Some((s(&first["sender"]), format!("[Team plan] {}\n{closing}", bodies.join("\n"))))
}

/// `_section_audience`: every chat that owns a part of the plan — the owners, chats filed
/// under an owning group at any depth, and an owning group's roster and leader.
/// `chats`: every chat's stored metadata.
pub fn section_audience(owners: &BTreeSet<String>, chats: &[Value]) -> BTreeSet<String> {
    let by_id: HashMap<String, &Value> = chats.iter().map(|c| (s(&c["id"]), c)).collect();
    let mut out = owners.clone();
    for cid in by_id.keys() {
        let (mut cur, mut seen) = (cid.clone(), BTreeSet::new());
        while !cur.is_empty() && !seen.contains(&cur) && by_id.contains_key(&cur) {
            if owners.contains(&cur) {
                out.insert(cid.clone());
                break;
            }
            seen.insert(cur.clone());
            cur = s(&by_id[&cur]["parent_conv_id"]).trim().to_string();
        }
    }
    for gid in owners {
        let Some(group) = by_id.get(gid).filter(|g| g["is_group"] == true) else { continue };
        out.insert(s(&group["leader_conv_id"]));
        let roster = group["group_members"].as_array().into_iter().flatten().filter(|row| row.is_object());
        out.extend(roster.map(|row| s(&row["member_conv_id"]).trim().to_string()));
    }
    out.remove("");
    out
}

/// `_push_assignment_invalidated`: the events that tell every owner's chat to re-read its
/// part of the one plan (never the lead's own chat, never the plan body).
pub fn assignment_events(before: &Value, after: &Value, chats: &[Value]) -> Vec<Value> {
    let owners = |doc: &Value| -> BTreeMap<String, String> {
        super::tree::flatten(nodes_of(doc)).into_iter().filter(|n| !s(&n["assignee"]).is_empty()).map(|n| (id(n), s(&n["assignee"]))).collect()
    };
    let (was, now) = (owners(before), owners(after));
    if was.is_empty() && now.is_empty() {
        return Vec::new();
    }
    let changed = was != now;
    let mut wanted: BTreeSet<String> = now.values().cloned().collect();
    if changed {
        wanted.extend(was.values().cloned());
    }
    let lead = s(&after["chat_id"]);
    let plan_id = s(&after["id"]);
    let recipients = section_audience(&wanted, chats).into_iter().filter(|cid| *cid != lead);
    recipients
        .map(|cid| if changed { json!({"type": "plan_assignment_changed", "conv_id": cid}) } else { json!({"type": "plan_updated", "conv_id": cid, "plan_id": plan_id}) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(statuses: [&str; 3], plan_status: &str) -> Value {
        json!({"id": "p", "chat_id": "lead", "title": "T", "status": plan_status, "body_markdown": "", "nodes": [
            {"id": "sub", "content": "Sub", "status": statuses[0], "assignee": "m", "body_markdown": "notes", "children": [
                {"id": "a", "content": "A", "status": statuses[1], "body_markdown": "", "children": []},
                {"id": "b", "content": "B", "status": statuses[2], "body_markdown": "", "children": []}]},
        ]})
    }

    #[test]
    fn the_lead_hears_once_a_sub_plan_is_done() {
        let start = plan(["pending", "pending", "pending"], "open");
        assert_eq!(completion_reports(&start, &plan(["pending", "completed", "pending"], "open"), &Caller::default()), Vec::<Value>::new());
        // The step that closes its sub plan in the same save is reported too, then the section.
        let start = plan(["pending", "completed", "pending"], "open");
        let done = plan(["completed", "completed", "completed"], "finished");
        let member = Caller { conv_id: "m".into(), ducky_name: "Dev".into() };
        let reports = completion_reports(&start, &done, &member);
        assert_eq!(reports, [
            json!({"sender": "m", "body": "Dev completed step B (b).\nAll 2 steps done\n"}),
            json!({"sender": "m", "body": "Dev completed section Sub (sub).\nAll 2 steps done\nnotes"}),
            json!({"sender": "m", "body": "Dev finished plan T.\n"}),
        ]);
        let (sender, text) = notice(&done, &reports).unwrap();
        assert_eq!(sender, "m");
        assert_eq!(
            text,
            "[Team plan] Dev completed step B (b).\nAll 2 steps done\nDev completed section Sub (sub).\nAll 2 steps done\nnotes\nDev finished plan T.\nEvery step is finished: check the results and report to the user."
        );
        let lead = Caller { conv_id: "lead".into(), ducky_name: String::new() };
        assert!(completion_reports(&start, &done, &lead).iter().all(|r| r["quiet"] == true));
        assert_eq!(notice(&done, &completion_reports(&start, &done, &lead)), None);
        assert_eq!(progress_line(&plan(["pending", "completed", "pending"], "open")["nodes"][0]), "Progress: 1/2 steps (50%) · next: B");
        // A cancelled step is neither done nor in the total.
        assert_eq!(progress_line(&plan(["pending", "cancelled", "pending"], "open")["nodes"][0]), "Progress: 0/1 steps (0%) · next: B");
        assert_eq!(progress_line(&plan(["completed", "completed", "cancelled"], "open")["nodes"][0]), "All 1 steps done");
        assert_eq!(progress_line(&plan(["completed", "cancelled", "cancelled"], "open")["nodes"][0]), "Every step was cancelled");
        assert_eq!((round_half_even(12.5), round_half_even(13.5), round_half_even(33.4)), (12, 14, 33));
    }

    #[test]
    fn owners_and_their_groups_are_told() {
        let chats = [
            json!({"id": "g", "is_group": true, "leader_conv_id": "gl", "group_members": [{"member_conv_id": "x"}, "junk"]}),
            json!({"id": "deep", "parent_conv_id": "g"}),
            json!({"id": "other"}),
        ];
        let before = json!({"chat_id": "lead", "id": "p", "nodes": [{"id": "s", "assignee": "g", "children": []}]});
        let tick = assignment_events(&before, &before, &chats);
        assert_eq!(tick.iter().map(|e| s(&e["conv_id"])).collect::<Vec<_>>(), ["deep", "g", "gl", "x"]);
        assert_eq!(tick[0], json!({"type": "plan_updated", "conv_id": "deep", "plan_id": "p"}));
        let moved = json!({"chat_id": "lead", "id": "p", "nodes": [{"id": "s", "assignee": "other", "children": []}]});
        let events = assignment_events(&before, &moved, &chats);
        assert_eq!(events.len(), 5);
        assert!(events.iter().all(|e| e["type"] == "plan_assignment_changed"));
        assert_eq!(assignment_events(&json!({}), &json!({"nodes": []}), &chats), Vec::<Value>::new());
    }
}
