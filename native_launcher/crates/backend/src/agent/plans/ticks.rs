//! The tick reminders every turn carries (`plan_ticks.py`, `plans.format_plan_prompt_block`):
//! the exact `ducky_plan_update_node` call an agent makes next, and the plan's outline for
//! its system prompt.

use serde_json::{json, Value};

use super::rules::plan_is_paused;
use super::tree::{children, cut, id, is_done, is_leaf, next_open_leaf, nodes_of, outline_numbers, progress, s, waiting_on};
use crate::store::pyjson::{dumps_ascii, truthy};

pub const PAUSED_TICK_NOW: &str = "Plan paused — do not start or tick steps until the owner resumes it.";

/// The tools that read or write plans: no tick reminder rides on them.
pub const PLAN_CRUD_TOOLS: [&str; 16] = [
    "ducky_create_plan",
    "ducky_update_plan",
    "ducky_get_plan",
    "ducky_list_plans",
    "ducky_plan_add_node",
    "ducky_plan_update_node",
    "ducky_plan_delete_node",
    "ducky_plan_move_node",
    "ducky_list_plan_templates",
    "ducky_get_plan_template",
    "ducky_create_plan_template",
    "ducky_update_plan_template",
    "ducky_instantiate_plan_template",
    "ducky_delete_plan",
    "ducky_move_plan",
    "ducky_delete_plan_template",
];
const TICK_SKIP: [&str; 6] = ["ducky_call_tool", "ducky_get_tools", "ducky_find_tools", "ducky_get_status", "ducky_ask_user", "ducky_permission_prompt"];

/// `_PLAN_TICK_SKIP`: a tool whose result never carries the tick reminder.
pub fn skips_tick(tool: &str) -> bool {
    let tool = tool.trim();
    tool.is_empty() || PLAN_CRUD_TOOLS.contains(&tool) || TICK_SKIP.contains(&tool)
}

/// `format_plan_tick_nudge_for_tool`'s test: only a call that may have changed something
/// has work to tick, so a read or a plan tool never carries the reminder.
pub fn carries_tick(tool: &str) -> bool {
    let none = std::collections::BTreeSet::new();
    !skips_tick(tool) && !crate::agent::turn::toolsets::is_plan_safe_tool(tool.trim(), &none, &none)
}

fn one_line(node: &Value) -> String {
    cut(&s(&node["content"]).trim().replace('\n', " "), 160)
}

/// `next_tick_dict`: `{n, id, status, content, action, call}`.
pub fn next_tick(plan: &Value) -> Option<Value> {
    next_open_leaf(plan).map(tick_of)
}

/// `_leads_tick`: [`next_tick`] without the parts handed to others: a lead that was told
/// "CHECK OFF NOW" after every change ticked, or had to ignore, a member's step.
fn leads_tick(plan: &Value) -> Option<Value> {
    fn walk<'a>(items: &'a [Value], prefix: &str, lead: &str, pending: &mut Option<(String, &'a Value)>) -> Option<(String, &'a Value)> {
        for (i, node) in items.iter().enumerate() {
            let owner = s(&node["assignee"]);
            if !owner.is_empty() && owner != lead {
                continue;
            }
            let label = if prefix.is_empty() { (i + 1).to_string() } else { format!("{prefix}.{}", i + 1) };
            if !is_leaf(node) {
                if let Some(found) = walk(children(node), &label, lead, pending) {
                    return Some(found);
                }
                continue;
            }
            match s(&node["status"]).as_str() {
                "in_progress" => return Some((label, node)),
                "" | "pending" if pending.is_none() => *pending = Some((label, node)),
                _ => {}
            }
        }
        None
    }
    let mut pending = None;
    walk(nodes_of(plan), "", &s(&plan["chat_id"]), &mut pending).or(pending).map(tick_of)
}

fn tick_of((label, node): (String, &Value)) -> Value {
    let nid = s(&node["id"]);
    let status = if truthy(&node["status"]) { s(&node["status"]) } else { "pending".to_string() };
    let action = if status == "in_progress" { "completed" } else { "in_progress" };
    let call = format!("ducky_plan_update_node(node_id=\"{nid}\", status=\"{action}\")");
    json!({"n": label, "id": nid, "status": status, "content": one_line(node), "action": action, "call": call})
}

fn tick_text(tick: &Value) -> String {
    format!(
        "[PLAN TICK] CHECK OFF NOW: {} `{}` [{}] — {}. Call {} this turn. Re-check the plan every step; never leave done work pending.",
        s(&tick["n"]),
        s(&tick["id"]),
        s(&tick["status"]),
        s(&tick["content"]),
        s(&tick["call"])
    )
}

/// `format_plan_tick_nudge`, for the plan's own chat: "" for no plan, a paused one, or
/// nothing of its own left to tick.
pub fn tick_nudge(plan: &Value) -> String {
    if plan_is_paused(plan) {
        return String::new();
    }
    leads_tick(plan).map(|tick| tick_text(&tick)).unwrap_or_default()
}

/// `_callers_part`: the sections assigned to a member or its groups (`ids`); None when it
/// owns nothing.
fn callers_part(plan: &Value, who: &str, ids: &[String]) -> Option<Value> {
    let mine_ids: Vec<String> = if ids.is_empty() { vec![who.to_string()] } else { ids.to_vec() };
    let mut mine = Vec::new();
    let mut stack: Vec<Value> = nodes_of(plan).to_vec();
    while !stack.is_empty() {
        let node = stack.remove(0);
        if !node.is_object() {
            continue;
        }
        if mine_ids.contains(&s(&node["assignee"])) {
            mine.push(node);
        } else {
            stack.splice(0..0, children(&node).to_vec());
        }
    }
    if mine.is_empty() {
        return None;
    }
    let mut part = plan.clone();
    part["nodes"] = Value::Array(mine);
    Some(part)
}

/// `attach_next_tick`: the caller's own next step on a plan reply.
pub fn attach_next_tick(mut payload: Value, plan: &Value, who: &str, ids: &[String]) -> Value {
    if truthy(&plan["assigned_from"]) {
        return payload; // a read-only view never suggests writes in the chat's own name
    }
    if plan_is_paused(plan) {
        payload["next_tick"] = Value::Null;
        payload["tick_now"] = json!(PAUSED_TICK_NOW);
        return payload;
    }
    if !truthy(plan) {
        return payload;
    }
    let tick = if who.is_empty() {
        next_tick(plan)
    } else if who == s(&plan["chat_id"]) {
        leads_tick(plan)
    } else {
        callers_part(plan, who, ids).as_ref().and_then(next_tick).map(|mut tick| {
            // Numbered as the whole plan numbers it.
            if let Some((label, _)) = outline_numbers(nodes_of(plan)).into_iter().find(|(_, n)| id(n) == s(&tick["id"])) {
                tick["n"] = json!(label);
            }
            tick
        })
    };
    if let Some(tick) = tick {
        payload["tick_now"] = json!(tick_text(&tick));
        payload["next_tick"] = tick;
    }
    payload
}

/// `_waiting_note`: said once in the outline, so nobody asks about or reports it.
fn waiting_note(node: &Value, rows: &[Value]) -> String {
    if rows.is_empty() || is_done(&s(&node["status"])) {
        return String::new();
    }
    let names: Vec<String> = rows
        .iter()
        .map(|r| {
            let owner = s(&r["assignee"]);
            let owner = if owner.is_empty() { String::new() } else { format!(" (owner {})", cut(&owner, 8)) };
            format!("`{}`{owner}", s(&r["id"]))
        })
        .collect();
    format!(" — waits for {}: nothing to do or report until then", names.join(", "))
}

/// `format_plan_prompt_block`: the outline an agent's system prompt carries.
pub fn prompt_block(plan: &Value, max_nodes: usize) -> String {
    let nodes = nodes_of(plan);
    if !plan.is_object() || nodes.is_empty() {
        return String::new();
    }
    let title = { let t = s(&plan["title"]).trim().to_string(); if t.is_empty() { "Plan".to_string() } else { t } };
    let overview = s(&plan["overview"]).trim().to_string();
    let prog = progress(plan);
    let in_progress = prog["in_progress"].as_u64().unwrap_or(0);
    let mut lines = vec![
        "## Active chat plan (follow this — never invent a parallel prose Fix plan)".to_string(),
        format!("**{title}** — {}/{} done{}", prog["completed"], prog["total"], if in_progress > 0 { format!(", {in_progress} in progress") } else { String::new() }),
    ];
    let assignment = &plan["assigned_from"];
    if assignment.is_object() {
        lines[0] = "## Your steps in your team's plan".to_string();
        let plan_title = if truthy(&assignment["plan_title"]) { s(&assignment["plan_title"]) } else { title.clone() };
        lines.push(format!("Your team works in ONE plan, “{plan_title}” (`{}`): never create a plan of your own.", s(&plan["id"])));
        lines.push(format!(
            "Tick your steps with ducky_plan_update_node(node_id=...) and split one with ducky_plan_add_node(parent_id=<your step>, ...): no chat_id needed. The whole plan: ducky_get_plan(chat_id={}).",
            dumps_ascii(&assignment["chat_id"])
        ));
        for (i, (label, node)) in outline_numbers(nodes).into_iter().enumerate() {
            if i >= max_nodes {
                lines.push("…(truncated — read the full canonical plan)".to_string());
                break;
            }
            let status = if truthy(&node["status"]) { s(&node["status"]) } else { "pending".to_string() };
            let rows: Vec<Value> = node["waiting_on"].as_array().cloned().unwrap_or_default();
            lines.push(format!("- {label} [{status}] `{}` — {}{}", s(&node["id"]), cut(&s(&node["content"]), 160), waiting_note(node, &rows)));
        }
        return lines.join("\n") + "\n";
    }
    let nudge = tick_nudge(plan);
    if !nudge.is_empty() {
        lines.push(nudge);
    }
    if !overview.is_empty() {
        lines.push(cut(&overview, 400));
    }
    lines.push(String::new());
    lines.push("Outline (depth-first open leaves). CHECK OFF every step with `ducky_plan_update_node`:".to_string());
    for (i, (label, node)) in outline_numbers(nodes).into_iter().enumerate() {
        if i >= max_nodes {
            lines.push("…(truncated — call `ducky_get_plan` for the full tree)".to_string());
            break;
        }
        let status = if truthy(&node["status"]) { s(&node["status"]) } else { "pending".to_string() };
        lines.push(format!("- {label} [{status}] `{}` — {}{}", s(&node["id"]), one_line(node), waiting_note(node, &waiting_on(plan, node))));
    }
    lines.push(
        "Protocol (every tool round): mark the current leaf `in_progress` BEFORE the work, `completed` when Done-when is met, then mark the next leaf `in_progress`. \
         Send each tick in the same turn as the work it covers, before its calls (a turn's calls run in order). \
         Re-read this outline constantly. Leaving finished work pending is a failure. \
         If diagnosis changes the approach, update the tree first — never thrash off-plan."
            .to_string(),
    );
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Value {
        json!({"id": "p1", "chat_id": "lead", "title": "T", "status": "open", "nodes": [
            {"id": "a", "content": "A", "status": "completed", "children": []},
            {"id": "s", "content": "S", "status": "pending", "assignee": "m", "children": [
                {"id": "s1", "content": "Line\nbreak", "status": "pending", "children": []}]},
            {"id": "b", "content": "B", "status": "in_progress", "children": []},
        ]})
    }

    #[test]
    fn the_next_tick_is_the_callers_own() {
        let tick = next_tick(&plan()).unwrap();
        assert_eq!(tick, json!({"n": "3", "id": "b", "status": "in_progress", "content": "B", "action": "completed", "call": "ducky_plan_update_node(node_id=\"b\", status=\"completed\")"}));
        let member = attach_next_tick(json!({}), &plan(), "m", &[]);
        assert_eq!((member["next_tick"]["n"].clone(), member["next_tick"]["content"].clone()), (json!("2.1"), json!("Line break")));
        assert!(member["tick_now"].as_str().unwrap().starts_with("[PLAN TICK] CHECK OFF NOW: 2.1 `s1` [pending]"));
        assert_eq!(attach_next_tick(json!({}), &plan(), "stranger", &[]), json!({}));
        // The lead's own step, never a member's: with none of its own open it hears nothing.
        let mut busy = plan();
        (busy["nodes"][1]["children"][0]["status"], busy["nodes"][2]["status"]) = (json!("in_progress"), json!("pending"));
        assert_eq!(attach_next_tick(json!({}), &busy, "lead", &[])["next_tick"]["id"], "b");
        assert!(tick_nudge(&busy).contains("3 `b` [pending]"), "{}", tick_nudge(&busy));
        busy["nodes"][2]["status"] = json!("completed");
        assert_eq!((attach_next_tick(json!({}), &busy, "lead", &[]), tick_nudge(&busy).as_str()), (json!({}), ""));
        assert_eq!(attach_next_tick(json!({}), &busy, "m", &[])["next_tick"]["id"], "s1");
        busy["nodes"][1]["assignee"] = json!("lead");
        assert!(tick_nudge(&busy).contains("2.1 `s1`"), "a section the lead took itself is its own");
        let mut paused = plan();
        paused["status"] = json!("paused");
        assert_eq!(attach_next_tick(json!({}), &paused, "", &[]), json!({"next_tick": null, "tick_now": PAUSED_TICK_NOW}));
        assert_eq!(tick_nudge(&paused), "");
        assert!(skips_tick("ducky_plan_update_node") && skips_tick(" ") && !skips_tick("workspace_read_file"));
    }

    #[test]
    fn only_a_changing_tool_carries_the_tick_reminder() {
        assert!(carries_tick("workspace_write_file"));
        assert!(!carries_tick("workspace_read_file"), "a read");
        assert!(!carries_tick("ducky_plan_update_node") && !carries_tick("ducky_get_plan"), "a plan tool");
        assert!(!carries_tick("ducky_ask_user") && !carries_tick(""));
    }

    #[test]
    fn the_prompt_block_numbers_every_step() {
        let block = prompt_block(&plan(), 40);
        assert!(block.starts_with("## Active chat plan (follow this — never invent a parallel prose Fix plan)\n**T** — 1/3 done, 1 in progress\n[PLAN TICK]"), "{block}");
        assert!(block.contains("\n- 2.1 [pending] `s1` — Line break\n"), "{block}");
        assert_eq!(prompt_block(&json!({"nodes": []}), 40), "");
        let mut view = plan();
        view["assigned_from"] = json!({"chat_id": "lead", "plan_title": "Main"});
        let block = prompt_block(&view, 1);
        assert!(block.contains("ducky_get_plan(chat_id=\"lead\")") && block.ends_with("…(truncated — read the full canonical plan)\n"), "{block}");
    }
}
