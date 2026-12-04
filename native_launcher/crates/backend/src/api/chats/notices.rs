//! Tell each agent plainly when a move changed its team (`chats/nesting_notice.py`): the
//! moved chat gets one `[ducky:team]` note naming the team it left, the team it is in now
//! and its plan; the old lead and the new lead get one note each. A move that changed no
//! team or leader sends nothing.

use std::collections::HashMap;

use serde_json::Value;

use super::{text, Api};
use crate::agent::plans::{store as plans, team};
use crate::store::now;

const DONE: [&str; 4] = ["completed", "cancelled", "done", "skipped"];

fn field(value: &Value, name: &str) -> String {
    text(&value[name])
}

/// `open_steps`: ids of the unfinished steps a plan gives this chat (its own sections' steps too).
pub(super) fn open_steps(plan: Option<&Value>, conv_id: &str) -> Vec<String> {
    fn walk(nodes: &Value, owned: bool, conv_id: &str, found: &mut Vec<String>) {
        for node in nodes.as_array().into_iter().flatten().filter(|node| node.is_object()) {
            let mine = owned || field(node, "assignee").trim() == conv_id;
            let kids = &node["children"];
            let leaf = kids.as_array().is_none_or(|kids| !kids.iter().any(Value::is_object));
            let status = Some(field(node, "status")).filter(|s| !s.is_empty()).unwrap_or_else(|| "pending".into());
            if mine && leaf && !DONE.contains(&status.as_str()) {
                found.push(field(node, "id"));
            }
            walk(kids, mine, conv_id, found);
        }
    }
    let mut found = Vec::new();
    if let Some(plan) = plan.filter(|plan| plan.is_object()) {
        walk(&plan["nodes"], false, conv_id, &mut found);
    }
    found.retain(|id| !id.is_empty());
    found
}

/// What the notes read: chat names, each moved chat's plan title, the old lead's open steps
/// for a chat that left (`(lead, chat)`).
#[derive(Default)]
pub(super) struct Known {
    pub names: HashMap<String, String>,
    pub titles: HashMap<String, String>,
    pub steps: HashMap<(String, String), Vec<String>>,
}

impl Known {
    fn name(&self, conv_id: &str) -> String {
        self.names.get(conv_id).map(|name| name.trim()).filter(|name| !name.is_empty()).unwrap_or(conv_id).to_string()
    }
}

/// `team_notices`: `(receiver, note)` for every move that changed a team or a leader.
pub(super) fn team_notices(moves: &[(String, Value)], known: &Known) -> Vec<(String, String)> {
    let name = |id: &str| known.name(id);
    let mut notes = Vec::new();
    for (cid, change) in moves {
        let (left, joined) = (field(change, "left"), field(change, "joined"));
        let (old_lead, new_lead) = (field(change, "old_leader"), field(change, "new_leader"));
        if left.is_empty() && joined.is_empty() && change["leader_changed"] != true {
            continue;
        }
        let group_lead = field(change, "group_lead");
        if !group_lead.is_empty() {
            // A whole group was moved: its lead learns who it reports to now, the old outer
            // lead stops counting on it, the new outer lead learns it has a team under it.
            let boss = if !new_lead.is_empty() && new_lead != group_lead { format!("you report to {}", name(&new_lead)) } else { "you report to nobody: you are the top lead".into() };
            let place = if left.is_empty() { "moved".to_string() } else { format!("moved out of \"{}\"", name(&left)) };
            let into = if joined.is_empty() { " to the top level".to_string() } else { format!(" into \"{}\"", name(&joined)) };
            notes.push((group_lead.clone(), format!("[ducky:team] Your team \"{}\" {place}{into}; {boss}.", name(cid))));
            if !left.is_empty() && !old_lead.is_empty() && old_lead != group_lead {
                notes.push((old_lead.clone(), format!("[ducky:team] Team \"{}\" (lead {}) left your team \"{}\"; it no longer reports to you.", name(cid), name(&group_lead), name(&left))));
            }
            if !joined.is_empty() && !new_lead.is_empty() && new_lead != group_lead && new_lead != old_lead {
                notes.push((new_lead.clone(), format!("[ducky:team] Team \"{}\" (lead {}) joined your team \"{}\"; it reports to you.", name(cid), name(&group_lead), name(&joined))));
            }
            continue;
        }
        let mut parts = Vec::new();
        if !left.is_empty() {
            let lead = if !old_lead.is_empty() && old_lead != *cid { format!(" (lead {})", name(&old_lead)) } else { String::new() };
            parts.push(format!("You left team \"{}\"{lead}.", name(&left)));
        }
        let team = if joined.is_empty() { field(change, "team") } else { joined.clone() };
        let lead = if new_lead == *cid { "you".to_string() } else if new_lead.is_empty() { "none yet".to_string() } else { name(&new_lead) };
        if !team.is_empty() && new_lead == *cid {
            parts.push(format!("You now lead \"{}\".", name(&team)));
        } else if !joined.is_empty() {
            parts.push(format!("You are now in \"{}\" (lead {lead}).", name(&team)));
        } else if !team.is_empty() {
            parts.push(format!("Your team \"{}\" now has lead {lead}.", name(&team)));
        } else {
            parts.push("You are not in a team now.".into());
        }
        let title = known.titles.get(cid).map(String::as_str).filter(|t| !t.is_empty()).unwrap_or("none: make your own");
        parts.push(format!("Your plan is now: {title}."));
        notes.push((cid.clone(), format!("[ducky:team] {}", parts.join(" "))));
        if !left.is_empty() && !old_lead.is_empty() && old_lead != *cid {
            let steps = known.steps.get(&(old_lead.clone(), cid.clone())).filter(|s| !s.is_empty()).map_or("none".to_string(), |s| s.join(", "));
            notes.push((old_lead.clone(), format!("[ducky:team] \"{}\" left your team \"{}\"; its open steps: {steps}.", name(cid), name(&left))));
        }
        if !joined.is_empty() && !new_lead.is_empty() && new_lead != *cid && new_lead != old_lead {
            notes.push((new_lead.clone(), format!("[ducky:team] \"{}\" joined your team \"{}\".", name(cid), name(&joined))));
        }
    }
    notes
}

/// `_plan_title_of`: the team's live plan, else the chat's own; "" when none is open.
async fn plan_title(api: &Api, conv_id: &str) -> String {
    let plan = match team::team_plan_for(api, conv_id, "").await {
        Ok(Some(plan)) => Some(plan),
        _ => plans::load_plan(api, conv_id, "").await.ok().flatten().map(Value::Object),
    };
    let Some(plan) = plan.filter(Value::is_object) else { return String::new() };
    let status = Some(field(&plan, "status")).filter(|s| !s.is_empty()).unwrap_or_else(|| "open".into());
    if ["archived", "finished", "completed"].contains(&status.as_str()) {
        return String::new();
    }
    field(&plan, "title").trim().to_string()
}

/// `tell_moves`: send each note for these moves into the agents' inboxes. A failed note
/// never fails the move: the agent sees its team on its next turn anyway.
pub(super) async fn tell_moves(api: &Api, moves: &[(String, Value)], names: HashMap<String, String>) {
    // DUCKY_TEAM_NOTICES=off: tests compare the move alone, no agent woken behind it.
    if moves.is_empty() || std::env::var("DUCKY_TEAM_NOTICES").is_ok_and(|v| v == "off") {
        return;
    }
    let mut known = Known { names, ..Known::default() };
    for (cid, change) in moves {
        if field(change, "group_lead").is_empty() {
            known.titles.insert(cid.clone(), plan_title(api, cid).await);
        }
        let (left, old_lead) = (field(change, "left"), field(change, "old_leader"));
        if !left.is_empty() && !old_lead.is_empty() && old_lead != *cid {
            let plan = plans::load_plan(api, &old_lead, "").await.ok().flatten().map(Value::Object);
            known.steps.insert((old_lead, cid.clone()), open_steps(plan.as_ref(), cid));
        }
    }
    let notes = team_notices(moves, &known);
    let Ok(broker) = crate::agent::teams::broker::shared(api).await else { return };
    for (receiver, note) in notes {
        let _ = broker.notice("", &receiver, &note, now()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn known(names: &[(&str, &str)]) -> Known {
        Known { names: names.iter().map(|(id, name)| (id.to_string(), name.to_string())).collect(), ..Known::default() }
    }

    const NAMES: [(&str, &str); 10] = [
        ("R", "Release 1.2.469"), ("M", "Memory fix 1.2.470"), ("lead", "Developer"), ("me", "Lead: Memory fix"), ("A", "Team A"),
        ("B", "Team B"), ("la", "Lead A"), ("lb", "Lead B"), ("m", "Verse Coder"), ("x", ""),
    ];

    #[test]
    fn a_move_between_groups_tells_the_mover_and_each_lead_once() {
        let moves = vec![("m".to_string(), json!({"left": "A", "joined": "B", "leader_changed": false, "team": "B", "old_leader": "la", "new_leader": "lb"}))];
        let mut k = known(&NAMES);
        k.titles.insert("m".into(), "Team B plan".into());
        k.steps.insert(("la".into(), "m".into()), vec!["a1".into(), "a2".into()]);
        let notes = team_notices(&moves, &k);
        assert_eq!(notes.iter().map(|(to, _)| to.as_str()).collect::<Vec<_>>(), ["m", "la", "lb"]);
        assert_eq!(notes[0].1, "[ducky:team] You left team \"Team A\" (lead Lead A). You are now in \"Team B\" (lead Lead B). Your plan is now: Team B plan.");
        assert_eq!(notes[1].1, "[ducky:team] \"Verse Coder\" left your team \"Team A\"; its open steps: a1, a2.");
        assert_eq!(notes[2].1, "[ducky:team] \"Verse Coder\" joined your team \"Team B\".");
    }

    #[test]
    fn a_group_dragged_to_the_top_level_tells_its_own_lead_and_the_old_outer_lead() {
        let moves = vec![("RUST".to_string(), json!({"left": "IMK", "joined": "", "leader_changed": false, "team": "", "old_leader": "imk", "new_leader": "", "group_lead": "rl"}))];
        let k = known(&[("RUST", "Rust launcher team"), ("IMK", "Island Media Kit"), ("imk", "IMK producer"), ("rl", "Lead: Rust")]);
        assert_eq!(
            team_notices(&moves, &k),
            vec![
                ("rl".to_string(), "[ducky:team] Your team \"Rust launcher team\" moved out of \"Island Media Kit\" to the top level; you report to nobody: you are the top lead.".to_string()),
                ("imk".to_string(), "[ducky:team] Team \"Rust launcher team\" (lead Lead: Rust) left your team \"Island Media Kit\"; it no longer reports to you.".to_string()),
            ]
        );
    }

    #[test]
    fn a_group_dragged_into_another_group_tells_its_lead_who_it_reports_to() {
        let moves = vec![("N".to_string(), json!({"left": "A", "joined": "B", "leader_changed": false, "team": "B", "old_leader": "la", "new_leader": "lb", "group_lead": "nl"}))];
        let notes = team_notices(&moves, &known(&NAMES));
        assert_eq!(notes.iter().map(|(to, _)| to.as_str()).collect::<Vec<_>>(), ["nl", "la", "lb"]);
        assert_eq!(notes[0].1, "[ducky:team] Your team \"N\" moved out of \"Team A\" into \"Team B\"; you report to Lead B.");
        assert_eq!(notes[2].1, "[ducky:team] Team \"N\" (lead nl) joined your team \"Team B\"; it reports to you.");
    }

    #[test]
    fn a_note_names_the_new_plan_or_none_and_a_blank_name_is_the_id() {
        let moves = vec![("me".to_string(), json!({"left": "R", "joined": "M", "leader_changed": true, "team": "M", "old_leader": "lead", "new_leader": "me"}))];
        let notes = team_notices(&moves, &known(&NAMES));
        assert_eq!(notes[0], ("me".to_string(), "[ducky:team] You left team \"Release 1.2.469\" (lead Developer). You now lead \"Memory fix 1.2.470\". Your plan is now: none: make your own.".to_string()));
        assert_eq!(notes.iter().map(|(to, _)| to.as_str()).collect::<Vec<_>>(), ["me", "lead"]);
        let mut titled = known(&NAMES);
        titled.titles.insert("me".into(), "1.2.470 Memory fix".into());
        assert!(team_notices(&moves, &titled)[0].1.ends_with("Your plan is now: 1.2.470 Memory fix."));
        assert_eq!(known(&NAMES).name("x"), "x");
        let quiet = vec![("m".to_string(), json!({"left": "", "joined": "", "leader_changed": false}))];
        assert!(team_notices(&quiet, &known(&NAMES)).is_empty());
    }

    #[test]
    fn open_steps_are_the_unfinished_steps_the_plan_gives_that_chat() {
        let plan = json!({"nodes": [
            {"id": "s", "assignee": "m", "children": [{"id": "s1", "status": "completed"}, {"id": "s2", "status": "pending"}]},
            {"id": "x", "assignee": "other", "status": "pending"},
            {"id": "y", "assignee": "m", "status": "in_progress"},
        ]});
        assert_eq!(open_steps(Some(&plan), "m"), ["s2", "y"]);
        assert!(open_steps(None, "m").is_empty());
    }
}
