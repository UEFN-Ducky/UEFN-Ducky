//! The swarm builder card's methods (`frontend/ui_web/panel_api_swarm.py`): `swarm_preview`
//! reruns the pure preview on each slider move, `swarm_suggest` drafts a card from a chat's
//! plan (`ducky_swarm.suggest_from_plan`). Neither builds anything. `plan_launch` and
//! `plan_set_planned_assignee` are `agent::teams`'.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::agent::teams::swarm_create::{card, normalize_jobs};
use crate::agent::teams::swarm_preview::{build_preview, Answers};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

// ponytail: copies of `swarm_preview`'s pub(super) SUGGESTED_DETAIL / SUGGESTED_PER_GROUP.
const DETAIL: i64 = 2;
const PER_GROUP: i64 = 5;

// ponytail: `swarm_create::listed_files` (Python's `_files`) is private; same regex here.
static FILES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*(?:\*\*)?files(?:\*\*)?\s*:(?:\*\*)?\s*(.+)$").expect("files"));

fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

/// Python's `int(value or 0)` on an argument; `default` when absent.
fn int(args: &Fields, name: &str, default: i64) -> Result<i64, String> {
    match args.get(name) {
        None => Ok(default),
        Some(v) if !truthy(v) => Ok(0),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).ok_or_else(|| format!("invalid int: {n}")),
        Some(Value::String(t)) => t.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: '{t}'")),
        Some(other) => Err(format!("int() argument must be a string or a number, not {other}")),
    }
}

/// `swarm_create`'s routing inputs: Settings' `swarm_job_models` and the available Duckies.
async fn routed(api: &Api, jobs: &Value) -> Vec<Value> {
    let picks = crate::api::settings::load(api).await.ok().map(|st| st.get("swarm_job_models").clone());
    let profiles = crate::api::chats::for_teams::list_agent_profiles_available(api).await.ok();
    normalize_jobs(jobs, picks.as_ref(), profiles.as_deref(), "")
}

/// `swarm_preview`: the `ui: swarm_builder` card for these answers; `{ok: false, error}` on a bad edit.
pub async fn swarm_preview(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let goal = s(args.get("goal").unwrap_or(&Value::Null)).trim().to_string();
    let jobs = routed(&api, args.get("jobs").unwrap_or(&Value::Null)).await;
    if goal.is_empty() || jobs.is_empty() {
        return Ok(json!({"ok": false, "error": "goal and jobs are required"}));
    }
    let auto = json!("auto");
    let detail = match int(&args, "detail", DETAIL)? {
        0 => DETAIL,
        d => d,
    };
    let ask = Answers { agents: args.get("agents").unwrap_or(&auto), max_agents: int(&args, "max_agents", 8)?, per_group: int(&args, "per_group", PER_GROUP)?, detail };
    let edits = args.get("edits").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(match build_preview(&goal, &jobs, &ask, &edits, "") {
        Ok(preview) => ok_with(card("preview", &preview)),
        Err(error) => json!({"ok": false, "error": error}),
    })
}

fn ok_with(card: Value) -> Value {
    let mut out = json!({"ok": true});
    if let (Some(out), Value::Object(card)) = (out.as_object_mut(), card) {
        out.extend(card);
    }
    out
}

/// `swarm_suggest`: `{ok, suggestion}`, the chat's plan as a swarm card or null.
pub async fn swarm_suggest(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let chat_id = s(args.get("chat_id").unwrap_or(&Value::Null)).trim().to_string();
    let root = match args.get("project_root").filter(|v| !v.is_null()) {
        Some(root) => pystr(root),
        None => crate::api::settings::load(&api).await.map(|st| pystr(st.get("uefn_project_root"))).unwrap_or_default(),
    };
    let plan = match crate::agent::plans::team::load_plan_view(&api, &chat_id, &root).await {
        Ok(plan) => plan.unwrap_or(Value::Null),
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let jobs = suggested_jobs(&plan);
    let suggestion = match jobs {
        None => Value::Null,
        Some(jobs) => {
            let routed = routed(&api, &jobs).await;
            let goal = Some(s(&plan["title"]).trim().to_string()).filter(|g| !g.is_empty()).unwrap_or_else(|| "Plan".into());
            let ask = Answers { agents: &json!("auto"), max_agents: routed.len() as i64, per_group: PER_GROUP, detail: DETAIL };
            // ponytail: one seat per sub plan (detail 2, no cap); the card's sliders reshape it via swarm_preview.
            build_preview(&goal, &routed, &ask, &[], "").map(|preview| card("needs_confirm", &preview)).unwrap_or(Value::Null)
        }
    };
    Ok(json!({"ok": true, "suggestion": suggestion}))
}

fn kids(node: &Value) -> Vec<&Value> {
    node["children"].as_array().into_iter().flatten().filter(|c| c.is_object()).collect()
}

/// `_sub_plans`: sections whose children are all steps, at any depth.
fn sub_plans<'a>(nodes: &[&'a Value]) -> Vec<&'a Value> {
    let mut out = Vec::new();
    for node in nodes {
        let below = kids(node);
        if !below.is_empty() && below.iter().all(|c| !truthy(&c["children"])) {
            out.push(*node);
        } else if !below.is_empty() {
            out.extend(sub_plans(&below));
        }
    }
    out
}

/// `_files`.
fn files_of(node: &Value) -> BTreeSet<String> {
    let body = s(&node["body_markdown"]);
    let Some(found) = FILES.captures(&body) else { return BTreeSet::new() };
    found[1].split([',', ';']).map(|p| p.trim_matches([' ', '`', '.']).to_string()).filter(|p| !p.is_empty()).collect()
}

/// `suggest_from_plan`'s jobs, before routing: one per unassigned sub plan. None unless there
/// are 2+ and no file is in two of them.
fn suggested_jobs(plan: &Value) -> Option<Value> {
    let top: Vec<&Value> = plan["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).collect();
    let sections: Vec<&Value> = sub_plans(&top).into_iter().filter(|sec| s(&sec["assignee"]).trim().is_empty()).collect();
    if sections.len() < 2 {
        return None;
    }
    let mut seen = BTreeSet::new();
    for sec in &sections {
        let files = files_of(sec);
        if files.iter().any(|f| seen.contains(f)) {
            return None;
        }
        seen.extend(files);
    }
    let jobs: Vec<Value> = sections
        .iter()
        .map(|sec| {
            let purpose: String = s(&sec["body_markdown"]).trim().chars().take(200).collect();
            let steps: Vec<Value> = kids(sec).iter().map(|x| json!({"content": s(&x["content"]), "body_markdown": s(&x["body_markdown"])})).collect();
            json!({"name": s(&sec["content"]).trim(), "purpose": purpose, "steps": steps, "paths": files_of(sec)})
        })
        .collect();
    Some(Value::Array(jobs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sec(id: &str, files: &str, assignee: &str) -> Value {
        json!({"id": id, "content": format!(" {id} "), "assignee": assignee, "body_markdown": format!("**Files:** {files}"), "children": [{"id": format!("{id}1"), "content": "go"}]})
    }

    #[test]
    fn suggests_one_job_per_unassigned_sub_plan_at_any_depth() {
        let plan = json!({"nodes": [sec("a", "`src/a.rs`, b.rs.", ""), {"id": "g", "content": "G", "children": [sec("b", "c.rs; d.rs", ""), sec("c", "x", "chat-1")]}]});
        let jobs = suggested_jobs(&plan).unwrap();
        assert_eq!(jobs[0]["name"], "a");
        assert_eq!(jobs[0]["paths"], json!(["b.rs", "src/a.rs"]));
        assert_eq!(jobs[1]["paths"], json!(["c.rs", "d.rs"]));
        assert_eq!(jobs.as_array().unwrap().len(), 2);
    }

    #[test]
    fn no_suggestion_for_one_section_or_overlapping_files() {
        assert!(suggested_jobs(&json!({"nodes": [sec("a", "x", "")]})).is_none());
        assert!(suggested_jobs(&json!({"nodes": [sec("a", "x, y", ""), sec("b", "y", "")]})).is_none());
    }
}
