//! The swarm preview from a goal and its jobs (`tools/panel/swarm_preview.py`, and
//! `ducky_swarm.apply_card_edits`): the questions still unanswered, the tree for the answered
//! size limits, and the card's preview (plan, estimate, oversized steps, balance). Pure: builds
//! nothing. The payload's fields are listed in `swarm_preview.py`'s module doc.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::swarm::{walk_groups, walk_seats, walk_seats_mut};
use super::swarm_create::{files_in, step_deps};
use super::swarm_routing::{area_of, job_kind, split_jobs};
use crate::store::pyjson::{pystr, repr, truthy};

pub(super) const SUGGESTED_MAX_AGENTS: i64 = 8;
pub(super) const SUGGESTED_PER_GROUP: i64 = 5;
const MAX_DEPTH: i64 = 3; // root group → area group → split group
pub(super) const DONE_LINE: &str = "Done when: the change and its tests pass; commit your files (git add <files>) and push.";
pub(super) const DETAILS: &[(i64, &str)] = &[(1, "Areas"), (2, "Jobs"), (3, "Parts"), (4, "Parts in sub-groups")];
pub(super) const SUGGESTED_DETAIL: i64 = 2;

const CODE_EXT: &[&str] = &[".py", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".rs", ".go", ".cs", ".cpp", ".c", ".h", ".java"];
/// Kinds the keyword router picks from a job's words that can't be right when every path is code.
const PROSE_KINDS: &[&str] = &["writing", "narrative", "research", "concept", "video"];

const TOKENS_PER_STEP: i64 = 150_000; // ponytail: one baseline for every step; tune it from real swarm runs
const MINUTES_PER_STEP: i64 = 10;
/// The share of a step's tokens that is output; the rest is input, mostly cache reads in an
/// agent loop.
const OUTPUT_SHARE: f64 = 0.05;
/// A seat model's `agent:` head that is not part of the priced model id (`_AGENT_PREFIXES`).
const AGENT_PREFIXES: [&str; 4] = ["claude", "codex", "ducky", "cursor"];

const CODE_KINDS: &[&str] = &["developer", "app"];
const INTEGRATOR: &str = "Integrator";
/// The files every seat of a plugin or app feature would touch; the Integrator alone owns them.
const GLUE_FILES: &[&str] = &["plugin.json", "backend/__init__.py", "ui/index.html"];

const MAX_OUTCOMES: usize = 3;
const MAX_AREAS: usize = 2;
const SPLIT_FACTOR: usize = 2;

const PERMISSIONS: &[&str] = &["may_commit", "may_release", "allow_terminal", "trust_drafts"];
const EDIT_KEYS: &[&str] = &[
    "drop", "rename", "to", "seat", "model", "thinking", "add_step", "drop_step", "rename_step", "mute", "unmute", "group", "muted", "interfaces",
    "paths", "profile", "may_commit", "may_release", "allow_terminal", "trust_drafts", "run_at_once", "move_step", "to_seat", "start_after",
];

static OUTCOME_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r",\s*(?:and\s+)?|\s+and\s+|\s*[&+]\s*").expect("outcomes"));

fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

fn list(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn strings(v: &Value) -> Vec<String> {
    list(v).iter().map(pystr).collect()
}

fn slice(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// Job kind → (area, purpose) of the sub-group related jobs nest into.
fn area_group(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "modeling" | "material" | "rig" | "animation" | "concept" | "vfx" => ("Art", "assets"),
        "verse" | "ui" | "npc" => ("Code", "gameplay"),
        "app" | "developer" => ("Code", "app"),
        "level" => ("World", "levels"),
        "sound" => ("Audio", "sound"),
        "narrative" | "writing" => ("Story", "writing"),
        "research" => ("Research", "findings"),
        "video" => ("Media", "video"),
        _ => return None,
    })
}

/// Test and review stay at the top.
fn top_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "test" => Some("Tester"),
        "review" => Some("Reviewer"),
        _ => None,
    }
}

// --------------------------------------------------------------------------- jobs

/// `_steps`: `[{content, body_markdown}]`, every body with a Done when line.
pub(super) fn steps_of(raw: &Value) -> Vec<Value> {
    let first = |st: &Value, keys: [&str; 2]| keys.iter().map(|k| s(&st[*k])).find(|t| !t.is_empty()).unwrap_or_default().trim().to_string();
    let mut out = vec![];
    for st in slice(raw) {
        let (content, mut body) = if st.is_object() { (first(st, ["content", "title"]), first(st, ["body_markdown", "body"])) } else { (s(st).trim().to_string(), String::new()) };
        if content.is_empty() {
            continue;
        }
        if !body.to_lowercase().contains("done when") {
            body = if body.is_empty() { DONE_LINE.to_string() } else { format!("{body}\n{DONE_LINE}") };
        }
        out.push(json!({"content": content, "body_markdown": body}));
    }
    out
}

/// Jobs whose paths are all code run as 'developer', and every job has a suggested model: its
/// kind's, else the lead's, else the app kind's.
fn fix_routes(jobs: &[Value], lead_model: &str) -> Vec<Value> {
    jobs.iter()
        .map(|job| {
            let mut job = job.clone();
            let paths = strings(&job["paths"]);
            let code = |p: &String| CODE_EXT.iter().any(|e| p.trim().to_lowercase().ends_with(e));
            if !paths.is_empty() && PROSE_KINDS.contains(&s(&job["kind"]).as_str()) && paths.iter().all(code) {
                (job["kind"], job["profile"], job["suggested_model"]) = (json!("developer"), json!("developer"), json!(""));
            }
            if !truthy(&job["suggested_model"]) {
                let own = job_kind(&s(&job["kind"])).map_or("", |r| r.model);
                let app = job_kind("app").map_or("", |r| r.model);
                job["suggested_model"] = json!([own, lead_model, app].into_iter().find(|m| !m.is_empty()).unwrap_or(""));
            }
            job
        })
        .collect()
}

/// Parts of one job get disjoint slices of its paths: a job with one path (or none) stays one
/// seat, and parts beyond the path count merge into the last part.
fn slice_parts(out: Vec<Value>, jobs: &[Value]) -> Vec<Value> {
    let mut by_parent: HashMap<String, Vec<Value>> = HashMap::new();
    for job in out.iter().filter(|j| truthy(&j["part"])) {
        by_parent.entry(s(&job["parent"])).or_default().push(job.clone());
    }
    let mut result = vec![];
    for job in out {
        if !truthy(&job["part"]) {
            result.push(job);
            continue;
        }
        let parent = s(&job["parent"]);
        let Some(parts) = by_parent.remove(&parent) else { continue }; // already placed with its first sibling
        let paths = list(&parts[0]["paths"]);
        if paths.len() < 2 {
            result.extend(jobs.iter().find(|j| s(&j["name"]) == parent).cloned());
            continue;
        }
        let n = parts.len().min(paths.len());
        let mut kept = parts[..n].to_vec();
        for extra in &parts[n..] {
            let last = kept.last_mut().expect("a part");
            let label = format!("{} + {}", s(&last["part"]), s(&extra["part"]));
            let head = s(&last["name"]).split(':').next().unwrap_or("").to_string();
            (last["part"], last["name"]) = (json!(label), json!(format!("{head}: {label}")));
        }
        for (i, part) in kept.iter_mut().enumerate() {
            part["paths"] = json!(paths[i * paths.len() / n..(i + 1) * paths.len() / n]);
        }
        result.extend(kept);
    }
    result
}

/// `split_jobs` for `detail`, with the steps each reshaped job really owns: an area job gets
/// every merged job's steps, a part its parent's steps marked with the part.
fn apply_detail(jobs: &[Value], detail: i64) -> Vec<Value> {
    let mut out = slice_parts(split_jobs(jobs, Some(detail)), jobs);
    for job in &mut out {
        if truthy(&job["part"]) {
            let part = s(&job["part"]);
            // ponytail: each part runs every parent step for its slice; real per-part steps need the lead.
            let mut steps: Vec<Value> = list(&job["steps"]).iter().map(|st| json!({"content": format!("{part}: {}", s(&st["content"])), "body_markdown": st["body_markdown"]})).collect();
            if steps.is_empty() {
                steps = steps_of(&json!([job["name"]]));
            }
            job["steps"] = json!(steps);
        } else if job.get("kinds").is_some() && truthy(&job["area"]) {
            let area = s(&job["area"]);
            let same: Vec<&Value> = jobs.iter().filter(|j| area_of(&s(&j["kind"])) == area).collect();
            job["steps"] = json!(same.iter().flat_map(|j| list(&j["steps"])).collect::<Vec<_>>());
            job["purpose"] = json!(same.iter().map(|j| s(&j["purpose"])).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("; "));
        }
    }
    out
}

// --------------------------------------------------------------------------- the questions

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Agents {
    Unanswered,
    Auto,
    Count(i64),
}

/// `_parse_agents`: unanswered, 'auto', or a positive number.
pub(super) fn parse_agents(agents: &Value) -> Agents {
    match agents {
        Value::Bool(_) => Agents::Unanswered,
        Value::Number(n) => n.as_i64().filter(|n| *n > 0).map_or(Agents::Unanswered, Agents::Count),
        _ => {
            let text = s(agents).trim().to_lowercase();
            if text == "auto" {
                return Agents::Auto;
            }
            let digits = !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
            text.parse::<i64>().ok().filter(|n| digits && *n > 0).map_or(Agents::Unanswered, Agents::Count)
        }
    }
}

/// `[{detail, name, agents, groups}]` for every detail level; unanswered limits count as the
/// suggested ones.
fn detail_levels(jobs: &[Value], agents: Agents, max_agents: i64, per_group: i64) -> Vec<Value> {
    let max_agents = if max_agents > 0 { max_agents } else { SUGGESTED_MAX_AGENTS };
    let per_group = if per_group > 0 { per_group } else { SUGGESTED_PER_GROUP };
    DETAILS
        .iter()
        .map(|(d, name)| {
            let tree = plan_tree(&apply_detail(jobs, *d), agents, max_agents, per_group);
            json!({"detail": d, "name": name, "agents": walk_seats(&tree).len(), "groups": walk_groups(&tree).len()})
        })
        .collect()
}

/// One level per (agents, groups) shape; the suggested level wins its shape, else the first.
fn distinct_levels(levels: Vec<Value>) -> Vec<Value> {
    let mut by_shape: HashMap<(i64, i64), Value> = HashMap::new();
    for lv in levels {
        let shape = (lv["agents"].as_i64().unwrap_or(0), lv["groups"].as_i64().unwrap_or(0));
        if !by_shape.contains_key(&shape) || lv["detail"] == SUGGESTED_DETAIL {
            by_shape.insert(shape, lv);
        }
    }
    let mut out: Vec<Value> = by_shape.into_values().collect();
    out.sort_by_key(|lv| lv["detail"].as_i64());
    out
}

/// The `ducky_ask_user` questions still unanswered (empty = go on). `team_size` is the most
/// agents suggested: [`SUGGESTED_MAX_AGENTS`], fewer on a small login.
pub(super) fn questions_for(jobs: &[Value], agents: &Value, max_agents: i64, per_group: i64, detail: i64, team_size: i64) -> Vec<Value> {
    let jobs = fix_routes(jobs, "");
    let agents = parse_agents(agents);
    let mut qs = vec![];
    if !DETAILS.iter().any(|(d, _)| *d == detail) {
        let options: Vec<Value> = distinct_levels(detail_levels(&jobs, agents, if max_agents > 0 { max_agents } else { team_size }, per_group))
            .iter()
            .map(|lv| {
                let (d, groups) = (lv["detail"].as_i64().unwrap_or(0), lv["groups"].as_i64().unwrap_or(0));
                let suggested = if d == SUGGESTED_DETAIL { " (suggested)" } else { "" };
                let nested = if groups > 0 { format!(" in {groups} sub-group{}", if groups > 1 { "s" } else { "" }) } else { String::new() };
                json!({"id": d.to_string(), "label": format!("{d} {}{suggested}", s(&lv["name"])), "description": format!("{} agents{nested}", lv["agents"])})
            })
            .collect();
        qs.push(json!({"id": "detail", "prompt": "How finely should the work be split?", "options": options}));
    }
    if agents == Agents::Unanswered {
        qs.push(json!({
            "id": "agents",
            "prompt": format!("How many agents should work on this? There are {} jobs.", jobs.len()),
            "options": [
                {"id": "auto", "label": format!("Auto ({})", jobs.len()), "description": "One agent per job, up to the size limit."},
                {"id": "number", "label": "A number", "description": "Type how many agents; related jobs share one."},
            ],
        }));
    }
    if max_agents <= 0 || per_group <= 0 {
        qs.push(json!({
            "id": "size_limits",
            "prompt": "Size limits: the most agents in the whole swarm, and the most agents directly in one group before Ducky splits them into sub-groups.",
            "options": [
                {"id": format!("{team_size}/{SUGGESTED_PER_GROUP}"),
                 "label": format!("{team_size} total · {SUGGESTED_PER_GROUP} per group (suggested)"),
                 "description": "Example: a game team of 8 becomes 'Art: assets' (Modeling, Texture) and 'Code: gameplay' (Verse, UI) as sub-groups, with Narrative, Research, Tester and Reviewer directly under the lead."},
                {"id": "other", "label": "Other limits", "description": "Type 'total / per group', e.g. 12 / 4."},
            ],
        }));
    }
    for (i, job) in jobs.iter().enumerate().filter(|(_, j)| !truthy(&j["model"])) {
        let suggested = s(&job["suggested_model"]);
        let mut options = vec![];
        if !suggested.is_empty() {
            options.push(json!({"id": suggested, "label": format!("{suggested} (suggested)"), "description": format!("The {} job's usual model.", s(&job["kind"]))}));
        }
        options.push(json!({"id": "other", "label": "Another model", "description": "Type a model id, e.g. codex:gpt-5-mini."}));
        qs.push(json!({"id": format!("model:{i}"), "prompt": format!("Model for {} ({})?", s(&job["name"]), s(&job["profile"])), "options": options}));
    }
    qs
}

// --------------------------------------------------------------------------- the tree

fn join_nonempty(a: String, b: String, sep: &str) -> String {
    [a, b].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(sep)
}

fn merge_into(into: &mut Value, job: &Value) {
    into["name"] = json!(format!("{} + {}", s(&into["name"]), s(&job["name"])));
    into["steps"] = json!([list(&into["steps"]), list(&job["steps"])].concat());
    let mut paths = list(&into["paths"]);
    paths.extend(list(&job["paths"]).into_iter().filter(|p| !list(&into["paths"]).contains(p)));
    into["paths"] = json!(paths);
    into["purpose"] = json!(join_nonempty(s(&into["purpose"]), s(&job["purpose"]), "; "));
    into["task"] = json!(join_nonempty(s(&into["task"]), s(&job["task"]), "\n"));
}

/// The jobs as seated: 'auto' = one per job, a number = that many, both capped at
/// `max_agents`. The last job merges into an earlier one of its area, else into the one before
/// it; nothing is dropped.
fn capped_jobs(jobs: &[Value], agents: Agents, max_agents: i64) -> Vec<Value> {
    let want = match agents {
        Agents::Count(n) => n.max(0) as usize,
        _ => jobs.len(),
    };
    let cap = if max_agents > 0 { want.min(max_agents as usize) } else { want }.max(1);
    let mut jobs = jobs.to_vec();
    while jobs.len() > cap {
        let last = jobs.pop().expect("a job");
        let area = area_group(&s(&last["kind"]));
        let at = area.and_then(|a| jobs.iter().rposition(|j| area_group(&s(&j["kind"])) == Some(a))).unwrap_or(jobs.len() - 1);
        merge_into(&mut jobs[at], &last);
    }
    jobs
}

fn seat_name(job: &Value, taken: &mut HashSet<String>) -> String {
    let part = s(&job["part"]).trim().to_string();
    let head = match part.chars().next() {
        Some(c) => c.to_uppercase().chain(part.chars().skip(1)).collect::<String>(),
        None => s(&job["name"]).split(':').next().unwrap_or("").split(" + ").next().unwrap_or("").trim().to_string(),
    };
    let base = top_kind(&s(&job["kind"])).map_or_else(|| format!("{head} lead"), str::to_string);
    let (mut name, mut n) = (base.clone(), 2);
    while taken.contains(&name) {
        (name, n) = (format!("{base} {n}"), n + 1);
    }
    taken.insert(name.clone());
    name
}

fn seat(job: &Value, taken: &mut HashSet<String>) -> Value {
    let steps = list(&job["steps"]);
    let model = [s(&job["model"]), s(&job["suggested_model"])].into_iter().find(|m| !m.is_empty()).unwrap_or_default();
    let mut out = json!({
        "name": seat_name(job, taken), "job": job["name"], "kind": job["kind"], "profile": job["profile"], "model": model,
        "paths": job["paths"], "sub_plan": {"title": job["name"], "done": 0, "total": steps.len(), "steps": steps},
    });
    for name in ["thinking", "account"].into_iter().filter(|name| truthy(&job[*name])) {
        out[name] = job[name].clone();
    }
    out
}

/// A group of seats; more than `per_group` seats split into numbered sub-groups.
fn group(name: &str, purpose: &str, seats: Vec<Value>, per_group: usize, depth: i64) -> Value {
    if seats.len() > per_group && depth < MAX_DEPTH {
        let groups: Vec<Value> = seats.chunks(per_group).enumerate().map(|(i, c)| group(&format!("{name} {}", i + 1), purpose, c.to_vec(), per_group, depth + 1)).collect();
        return json!({"group": format!("{name}: {purpose}"), "purpose": purpose, "muted": true, "seats": [], "groups": groups});
    }
    json!({"group": format!("{name}: {purpose}"), "purpose": purpose, "muted": true, "seats": seats, "groups": []})
}

fn names(seats: &[Value]) -> HashSet<String> {
    seats.iter().map(|x| s(&x["name"])).collect()
}

/// Tree nodes (groups first, then root seats) for the answered size limits. The root keeps at
/// most `per_group` seats: related jobs nest into '<Area>: <purpose>' sub-groups, biggest area
/// first; Tester and Reviewer stay at the root.
fn plan_tree(jobs: &[Value], agents: Agents, max_agents: i64, per_group: i64) -> Vec<Value> {
    let per_group = per_group.max(1) as usize;
    let mut taken = HashSet::new();
    let seated: Vec<(Value, Value)> = capped_jobs(jobs, agents, max_agents)
        .into_iter()
        .map(|job| {
            let st = seat(&job, &mut taken);
            (job, st)
        })
        .collect();
    // Detail 4: the parts of one job (tagged with group = the parent) form its sub-group.
    let mut parts: Vec<(String, Vec<Value>)> = vec![];
    for (job, st) in seated.iter().filter(|(job, _)| truthy(&job["group"])) {
        let key = s(&job["group"]).split(':').next().unwrap_or("").trim().to_string();
        match parts.iter_mut().find(|(k, _)| *k == key) {
            Some((_, seats)) => seats.push(st.clone()),
            None => parts.push((key, vec![st.clone()])),
        }
    }
    let in_parts: HashSet<String> = parts.iter().flat_map(|(_, seats)| names(seats)).collect();
    let mut groups: Vec<Value> = parts.into_iter().map(|(parent, seats)| group(&parent, "parts", seats, per_group, 2)).collect();
    let seated: Vec<(Value, Value)> = seated.into_iter().filter(|(_, st)| !in_parts.contains(&s(&st["name"]))).collect();
    let mut top: Vec<Value> = seated.iter().map(|(_, st)| st.clone()).collect();
    if top.len() <= per_group {
        return [groups, top].concat();
    }
    let mut areas: Vec<((&str, &str), Vec<Value>)> = vec![];
    for (job, st) in &seated {
        let kind = s(&job["kind"]);
        if top_kind(&kind).is_some() {
            continue;
        }
        let key = area_group(&kind).unwrap_or(("Team", "jobs"));
        match areas.iter_mut().find(|(k, _)| *k == key) {
            Some((_, seats)) => seats.push(st.clone()),
            None => areas.push((key, vec![st.clone()])),
        }
    }
    areas.sort_by_key(|(_, seats)| Reverse(seats.len()));
    for ((area, purpose), seats) in areas {
        if top.len() <= per_group || seats.len() < 2 {
            break;
        }
        let gone = names(&seats);
        groups.push(group(area, purpose, seats, per_group, 2));
        top.retain(|x| !gone.contains(&s(&x["name"])));
    }
    let loose: Vec<Value> = top.iter().filter(|x| top_kind(&s(&x["kind"])).is_none()).cloned().collect();
    if top.len() > per_group && loose.len() > 1 {
        // ponytail: one catch-all group when no area has two jobs left; smarter pairing if it shows up.
        let gone = names(&loose);
        groups.push(group("Team", "more jobs", loose, per_group, 2));
        top.retain(|x| !gone.contains(&s(&x["name"])));
    }
    [groups, top].concat()
}

/// (seat name, JSON pointer) and (group name, pointer) for every node under `base`, in
/// `walk_seats` / `walk_groups` order, so one edit can reach a node by its name.
fn pointers(nodes: &[Value], base: &str, seats: &mut Vec<(String, String)>, groups: &mut Vec<(String, String)>) {
    for (i, node) in nodes.iter().enumerate() {
        let at = format!("{base}/{i}");
        if node.get("group").is_some() {
            groups.push((s(&node["group"]), at.clone()));
            pointers(slice(&node["seats"]), &format!("{at}/seats"), seats, groups);
            pointers(slice(&node["groups"]), &format!("{at}/groups"), seats, groups);
        } else {
            seats.push((s(&node["name"]), at));
        }
    }
}

struct Nodes {
    seats: Vec<(String, String)>,
    groups: Vec<(String, String)>,
}

impl Nodes {
    /// The nodes of `root[base]` (`base` "" for a tree that is the root).
    fn of(root: &Value, base: &str) -> Nodes {
        let (mut seats, mut groups) = (vec![], vec![]);
        let tree = if base.is_empty() { root } else { root.pointer(base).unwrap_or(&Value::Null) };
        pointers(slice(tree), base, &mut seats, &mut groups);
        Nodes { seats, groups }
    }

    fn seat(&self, name: &str) -> Option<&str> {
        self.seats.iter().find(|(n, _)| n == name.trim()).map(|(_, p)| p.as_str())
    }

    fn group(&self, name: &str) -> Option<&str> {
        self.groups.iter().find(|(n, _)| n == name.trim()).map(|(_, p)| p.as_str())
    }

    fn seat_or_err(&self, name: &Value) -> Result<&str, String> {
        let all = self.seats.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
        self.seat(&s(name)).ok_or_else(|| format!("No seat called {}; seats: {all}", repr(name)))
    }

    fn group_or_err(&self, name: &Value) -> Result<&str, String> {
        let all = self.groups.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
        let all = if all.is_empty() { "none".to_string() } else { all };
        self.group(&s(name)).ok_or_else(|| format!("No group called {}; groups: {all}", repr(name)))
    }
}

fn at<'a>(root: &'a mut Value, pointer: &str) -> &'a mut Value {
    root.pointer_mut(pointer).expect("a pointer from Nodes::of")
}

// --------------------------------------------------------------------------- the step graph
// A graph seat = {name, id, lane, model, after: [refs], steps: [{id, content, body, after}]};
// step ids are "<seat name>#<n>" (1-based) and a seat's id is its name.

fn preview_seats(tree: &[Value]) -> Vec<Value> {
    walk_seats(tree)
        .into_iter()
        .map(|x| {
            let name = s(&x["name"]);
            let steps: Vec<Value> = list(&x["sub_plan"]["steps"])
                .iter()
                .enumerate()
                .map(|(i, st)| json!({"id": format!("{name}#{}", i + 1), "content": st["content"], "body": s(&st["body_markdown"]), "after": list(&st["after"])}))
                .collect();
            json!({"name": name, "id": name, "lane": list(&x["paths"]), "model": x["model"], "after": list(&x["sub_plan"]["after"]), "steps": steps})
        })
        .collect()
}

/// `{step id: steps of work done when it finishes}`: a seat works its steps in order and a step
/// starts once everything it waits for is done. A cycle counts as not waiting.
fn finish_steps(seats: &[Value], deps: &HashMap<String, Vec<String>>) -> HashMap<String, i64> {
    let mut prev: HashMap<String, Option<String>> = HashMap::new();
    for seat in seats {
        let ids: Vec<String> = list(&seat["steps"]).iter().map(|st| s(&st["id"])).collect();
        for (i, id) in ids.iter().enumerate() {
            prev.insert(id.clone(), i.checked_sub(1).map(|p| ids[p].clone()));
        }
    }
    fn finish(sid: &str, deps: &HashMap<String, Vec<String>>, prev: &HashMap<String, Option<String>>, done: &mut HashMap<String, i64>, busy: &mut HashSet<String>) -> i64 {
        if let Some(n) = done.get(sid) {
            return *n;
        }
        if !busy.insert(sid.to_string()) {
            return 0;
        }
        let before = prev.get(sid).cloned().flatten();
        let waits: Vec<String> = deps.get(sid).cloned().unwrap_or_default().into_iter().chain(before).collect();
        let latest = waits.iter().map(|d| finish(d, deps, prev, done, busy)).max().unwrap_or(0);
        busy.remove(sid);
        done.insert(sid.to_string(), latest + 1);
        latest + 1
    }
    let (mut done, mut busy) = (HashMap::new(), HashSet::new());
    for sid in prev.keys() {
        finish(sid, deps, &prev, &mut done, &mut busy);
    }
    done
}

/// `{seats: {name: {tokens, minutes, cost_usd}}, total: {tokens, minutes, cost_usd, text}}`.
/// Seat minutes = its own steps; total minutes = the longest chain through `after`. The
/// prices come after, from [`price_estimate`]: building the preview stays plain work.
fn estimate(seats: &[Value]) -> Value {
    let mut out = Map::new();
    let mut tokens = 0;
    for seat in seats {
        let steps = list(&seat["steps"]).len() as i64;
        tokens += steps * TOKENS_PER_STEP;
        out.insert(s(&seat["name"]), json!({"tokens": steps * TOKENS_PER_STEP, "minutes": steps * MINUTES_PER_STEP, "cost_usd": null}));
    }
    let minutes = finish_steps(seats, &step_deps(seats, &HashMap::new())).into_values().max().unwrap_or(0) * MINUTES_PER_STEP;
    let text = format!("~{:.1}M tokens · ~{minutes} min", tokens as f64 / 1e6);
    json!({"seats": out, "total": {"tokens": tokens, "minutes": minutes, "cost_usd": null, "text": text}})
}

/// A model's (input, cached input, output, cache write) USD per 1M tokens, None when unknown.
pub(crate) type Price<'a> = &'a dyn Fn(&str) -> Option<(f64, f64, f64, f64)>;

/// The model id a seat's price is looked up by (`_price`): an agent's head dropped.
fn priced_id(model: &str) -> &str {
    match model.split_once(':') {
        Some((head, rest)) if AGENT_PREFIXES.contains(&head.to_lowercase().as_str()) => rest,
        _ => model,
    }
}

fn cents(usd: f64) -> f64 {
    (usd * 100.0).round() / 100.0
}

/// The estimate's `cost_usd` per seat and in total, priced by each seat's model, and the
/// total's text with it (`~$1.23`). A seat whose model has no price keeps `null`.
pub(crate) fn price_estimate(preview: &mut Value, price: Price) {
    if !preview["estimate"].is_object() {
        return;
    }
    let mut costs = Vec::new();
    for seat in preview_seats(slice(&preview["tree"])) {
        let name = s(&seat["name"]);
        let Some(row) = preview["estimate"]["seats"].get_mut(&name) else { continue };
        let tokens = row["tokens"].as_i64().unwrap_or(0) as f64;
        let cost = price(priced_id(s(&seat["model"]).trim())).map(|(_, cached, out, _)| cents((tokens * (1.0 - OUTPUT_SHARE) * cached + tokens * OUTPUT_SHARE * out) / 1e6));
        row["cost_usd"] = json!(cost);
        costs.extend(cost);
    }
    let total = (!costs.is_empty()).then(|| cents(costs.iter().sum()));
    let base = s(&preview["estimate"]["total"]["text"]).split(" · ~$").next().unwrap_or_default().to_string();
    let text = match total {
        Some(cost) => format!("{base} · ~${cost:.2}"),
        None => base,
    };
    preview["estimate"]["total"]["cost_usd"] = json!(total);
    preview["estimate"]["total"]["text"] = json!(text);
}

// --------------------------------------------------------------------------- the Integrator

/// Folder segments of a lane entry before its first wildcard (a file name dropped).
fn literal_dir(path: &str) -> Vec<String> {
    let mut segs: Vec<String> = vec![];
    for seg in path.replace('\\', "/").trim_matches('/').split('/') {
        if seg.contains(['*', '?', '[']) {
            return segs;
        }
        segs.push(seg.to_string());
    }
    if segs.last().is_some_and(|last| last.contains('.')) {
        segs.pop();
    }
    segs
}

/// The deepest folder all `paths` share, above any backend/ or ui/ folder.
fn glue_root(paths: &[String]) -> String {
    let dirs: Vec<Vec<String>> = if paths.is_empty() { vec![vec![]] } else { paths.iter().map(|p| literal_dir(p)).collect() };
    let shortest = dirs.iter().map(Vec::len).min().unwrap_or(0);
    let mut root: Vec<String> = (0..shortest).map_while(|i| dirs.iter().all(|d| d[i] == dirs[0][i]).then(|| dirs[0][i].clone())).collect();
    while root.last().is_some_and(|last| last == "backend" || last == "ui") {
        root.pop();
    }
    root.join("/")
}

/// 3+ code seats share a codebase: an Integrator seat at the root whose first step
/// ('Interfaces') runs before every other seat, whose lane is the glue files (they leave every
/// other lane), and whose last step wires the seats' work in after they finish. Its job, or
/// None when not needed.
// ponytail: Python carves a folder lane holding a glue file into its other entries only when
// it has the repo's file list, and the goal path never passes one; so a lane loses only the
// glue entries it names exactly, as Python's does here.
fn add_integrator(tree: &mut Vec<Value>, lead_model: &str) -> Option<Value> {
    let seats: Vec<Value> = walk_seats(tree).into_iter().cloned().collect();
    let code: Vec<&Value> = seats.iter().filter(|x| CODE_KINDS.contains(&s(&x["kind"]).as_str())).collect();
    if code.len() < 3 || seats.iter().any(|x| s(&x["name"]) == INTEGRATOR) {
        return None;
    }
    let root = glue_root(&code.iter().flat_map(|x| strings(&x["paths"])).collect::<Vec<_>>());
    let glue: Vec<String> = GLUE_FILES.iter().map(|g| if root.is_empty() { g.to_string() } else { format!("{root}/{g}") }).collect();
    let mut steps = steps_of(&json!([
        {"content": "Interfaces: pin the shared names before anyone builds",
         "body_markdown": "Write and commit what the seats call across modules: RPC and panel method names, error codes, helper signatures, as stubs with tests against fakes. Every other seat starts when this step is done."},
        {"content": "Wire the seats' work into the glue files",
         "body_markdown": "Register every seat's work: plugin.json inputs and tools, backend/__init__.py register(), ui/index.html script tags and the panel-call list. Keep the shared lint rules (relative imports) passing."},
    ]));
    steps[1]["after"] = json!(seats.iter().map(|x| format!("{}#{}", s(&x["name"]), list(&x["sub_plan"]["steps"]).len())).collect::<Vec<_>>());
    walk_seats_mut(tree, &mut |x| {
        x["sub_plan"]["after"] = json!([format!("{INTEGRATOR}#1")]);
        x["paths"] = json!(strings(&x["paths"]).into_iter().filter(|p| !glue.contains(p)).collect::<Vec<_>>());
    });
    let model = if lead_model.is_empty() { s(&code[0]["model"]) } else { lead_model.to_string() };
    tree.push(json!({
        "name": INTEGRATOR, "job": INTEGRATOR, "kind": "developer", "profile": "developer", "model": model, "paths": glue,
        "sub_plan": {"title": "Interfaces", "done": 0, "total": steps.len(), "steps": steps},
    }));
    Some(json!({
        "name": INTEGRATOR, "purpose": "Shared interfaces and the glue files every seat plugs into", "task": "", "steps": steps,
        "paths": glue, "kind": "developer", "profile": "developer", "suggested_model": model, "model": "",
    }))
}

// --------------------------------------------------------------------------- oversized steps

/// 'Store: upload, events, deploy and install' → one 'Store: <x>' per listed outcome.
fn outcomes(content: &str) -> Vec<String> {
    let (head, rest) = content.split_once(':').map_or(("", content), |(h, r)| (h.trim(), r));
    let parts: Vec<String> = OUTCOME_SEP.split(rest).map(str::trim).filter(|p| !p.is_empty()).map(|p| if head.is_empty() { p.to_string() } else { format!("{head}: {p}") }).collect();
    if parts.is_empty() { vec![content.to_string()] } else { parts }
}

/// Graph steps with more than MAX_OUTCOMES outcomes or MAX_AREAS file folders, each with the
/// card's chip text and a split proposal (one step per outcome, else per folder).
fn oversized_steps(seats: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    for seat in seats {
        for st in list(&seat["steps"]) {
            let (content, body) = (s(&st["content"]), s(&st["body"]));
            let parts = outcomes(&content);
            let areas: BTreeSet<String> = files_in(&body).iter().map(|p| literal_dir(p).join("/")).collect();
            if parts.len() <= MAX_OUTCOMES && areas.len() <= MAX_AREAS {
                continue;
            }
            let split: Vec<String> = if parts.len() > 1 { parts.clone() } else { areas.iter().map(|a| format!("{content}: {}", if a.is_empty() { "top level" } else { a.as_str() })).collect() };
            let why = if parts.len() > MAX_OUTCOMES { format!("{} outcomes", parts.len()) } else { format!("{} file areas", areas.len()) };
            out.push(json!({
                "seat": seat["name"], "step": content, "id": st["id"], "outcomes": parts.len(), "areas": areas.len(),
                "chip": format!("Too big: {why} · Split"),
                "split": split.iter().map(|c| json!({"content": c, "body_markdown": body})).collect::<Vec<_>>(),
            }));
        }
    }
    out
}

// --------------------------------------------------------------------------- balance

/// The seat's steps grouped by the folder of each step's first file, else in two halves.
fn split_proposal(seat: &Value) -> Vec<Value> {
    let name = s(&seat["name"]);
    let steps = list(&seat["steps"]);
    let mut groups: Vec<(String, Vec<Value>)> = vec![];
    for st in &steps {
        let key = files_in(&s(&st["body"])).first().map(|f| literal_dir(f).join("/")).unwrap_or_default();
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(st["content"].clone()),
            None => groups.push((key, vec![st["content"].clone()])),
        }
    }
    if groups.len() > 1 {
        return groups.into_iter().map(|(k, v)| json!({"title": format!("{name}: {}", if k.is_empty() { "other" } else { k.as_str() }), "steps": v})).collect();
    }
    let contents: Vec<Value> = steps.iter().map(|st| st["content"].clone()).collect();
    let half = contents.len().div_ceil(2);
    vec![json!({"title": format!("{name} 1"), "steps": contents[..half]}), json!({"title": format!("{name} 2"), "steps": contents[half..]})]
}

/// Waves (a step's wave = 1 + the latest wave it waits for), seats at work per wave, seats to
/// start later, slow-tail seats to split, one-step waiting seats to merge into what they wait
/// for, and the peak (capped by `pc_limit` when it is above 0).
fn balance(seats: &[Value], deps: &HashMap<String, Vec<String>>, pc_limit: usize) -> Value {
    fn w(sid: &str, seen: &HashSet<String>, deps: &HashMap<String, Vec<String>>, wave: &mut HashMap<String, usize>) -> usize {
        if let Some(k) = wave.get(sid) {
            return *k;
        }
        let mut further = seen.clone();
        further.insert(sid.to_string());
        let waits: Vec<String> = deps.get(sid).into_iter().flatten().filter(|d| !seen.contains(*d)).cloned().collect();
        let k = 1 + waits.iter().map(|d| w(d, &further, deps, wave)).max().unwrap_or(0);
        wave.insert(sid.to_string(), k);
        k
    }
    let owner: HashMap<String, String> = seats.iter().flat_map(|x| list(&x["steps"]).iter().map(|st| (s(&st["id"]), s(&x["name"]))).collect::<Vec<_>>()).collect();
    let mut wave = HashMap::new();
    for seat in seats {
        for st in list(&seat["steps"]) {
            w(&s(&st["id"]), &HashSet::new(), deps, &mut wave);
        }
    }
    let count = wave.values().copied().max().unwrap_or(0);
    let widths: Vec<usize> = (1..=count).map(|n| wave.iter().filter(|(sid, k)| **k == n && owner.contains_key(*sid)).map(|(sid, _)| &owner[sid]).collect::<HashSet<_>>().len()).collect();
    let mut later = vec![];
    for seat in seats {
        let steps = list(&seat["steps"]);
        let Some(first) = steps.iter().min_by_key(|st| wave[&s(&st["id"])]) else { continue };
        let id = s(&first["id"]);
        if wave[&id] >= 2 {
            let mut waits: Vec<String> = vec![];
            for d in deps.get(&id).into_iter().flatten().filter_map(|d| owner.get(d)) {
                if !waits.contains(d) {
                    waits.push(d.clone());
                }
            }
            later.push(json!({"seat": seat["name"], "step": first["content"], "id": id, "wave": wave[&id], "after": waits}));
        }
    }
    let mut sizes: Vec<usize> = seats.iter().map(|x| list(&x["steps"]).len()).collect();
    sizes.sort();
    let median = sizes.get(sizes.len() / 2).copied().unwrap_or(0);
    let split: Vec<Value> = seats
        .iter()
        .filter(|x| median > 0 && list(&x["steps"]).len() > SPLIT_FACTOR * median)
        .map(|x| json!({"seat": x["name"], "steps": list(&x["steps"]).len(), "proposal": split_proposal(x)}))
        .collect();
    let steps_of_seat = |name: &Value| seats.iter().find(|x| x["name"] == *name).map_or(0, |x| list(&x["steps"]).len());
    let merge: Vec<Value> = later.iter().filter(|x| !list(&x["after"]).is_empty() && steps_of_seat(&x["seat"]) == 1).map(|x| json!({"seat": x["seat"], "into": x["after"][0]})).collect();
    let widest = widths.iter().copied().max().unwrap_or(0);
    let peak = if pc_limit > 0 { widest.min(pc_limit) } else { widest };
    let mut summary = vec![
        format!("Peak {peak} agents"),
        format!("waves {}", widths.iter().map(usize::to_string).collect::<Vec<_>>().join(" / ")),
        format!("{} seat{} start later", later.len(), if later.len() == 1 { "" } else { "s" }),
    ];
    summary.extend(split.iter().map(|x| format!("split {} ({} steps)", s(&x["seat"]), x["steps"])));
    json!({"waves": widths, "peak": peak, "start_later": later, "split": split, "merge": merge, "summary": summary.join(" · ")})
}

// --------------------------------------------------------------------------- edits

fn job_edits(jobs: Vec<Value>, edits: &[Map<String, Value>]) -> Vec<Value> {
    let mut jobs = jobs;
    for e in edits {
        if let Some(drop) = e.get("drop") {
            jobs.retain(|j| s(&j["name"]) != s(drop).trim());
        } else if let Some(rename) = e.get("rename") {
            let to = e.get("to").map(|t| s(t).trim().to_string()).unwrap_or_default();
            for j in jobs.iter_mut().filter(|j| s(&j["name"]) == s(rename).trim()) {
                if !to.is_empty() {
                    j["name"] = json!(to);
                }
            }
        }
    }
    jobs
}

fn tree_edits(tree: &mut Value, edits: &[Map<String, Value>]) -> Result<(), String> {
    let nodes = Nodes::of(tree, "");
    for e in edits {
        let get = |k: &str| e.get(k).cloned().unwrap_or(Value::Null);
        let seat = match e.get("seat") {
            Some(name) => Some(nodes.seat_or_err(name)?),
            None => None,
        };
        if let Some(ptr) = seat.filter(|_| ["add_step", "drop_step", "rename_step"].iter().any(|k| e.contains_key(*k))) {
            let node = at(tree, ptr);
            let name = s(&node["name"]);
            let mut steps = list(&node["sub_plan"]["steps"]);
            if let Some(add) = e.get("add_step") {
                steps.extend(steps_of(&json!([add])));
            } else {
                let key = [get("drop_step"), get("rename_step")].iter().map(s).find(|k| !k.is_empty()).unwrap_or_default().trim().to_string();
                let Some(i) = steps.iter().position(|st| s(&st["content"]) == key) else {
                    let all = steps.iter().map(|st| s(&st["content"])).collect::<Vec<_>>().join("; ");
                    return Err(format!("{name} has no step {}; steps: {all}", repr(&json!(key))));
                };
                if e.contains_key("drop_step") {
                    if steps.len() == 1 {
                        return Err(format!("{name}'s sub plan needs at least one step: drop the job instead."));
                    }
                    steps.remove(i);
                } else {
                    let to = s(&get("to")).trim().to_string();
                    if !to.is_empty() {
                        steps[i]["content"] = json!(to);
                    }
                }
            }
            (node["sub_plan"]["total"], node["sub_plan"]["steps"]) = (json!(steps.len()), json!(steps));
        } else if let Some(ptr) = seat.filter(|_| truthy(&get("model")) || truthy(&get("thinking"))) {
            for name in ["model", "thinking"].into_iter().filter(|name| truthy(&get(name))) {
                at(tree, ptr)[name] = json!(s(&get(name)).trim());
            }
        } else if e.contains_key("mute") || e.contains_key("unmute") || (e.contains_key("group") && e.contains_key("muted")) {
            let key = [get("mute"), get("unmute"), get("group")].into_iter().find(truthy).unwrap_or(Value::Null);
            let ptr = nodes.group_or_err(&key)?;
            at(tree, ptr)["muted"] = json!(if e.contains_key("muted") { truthy(&get("muted")) } else { e.contains_key("mute") });
        } else if let Some(ptr) = e.get("rename").and_then(|r| nodes.group(&s(r))) {
            let to = s(&get("to")).trim().to_string();
            at(tree, ptr)["group"] = if to.is_empty() { get("rename") } else { json!(to) };
        }
    }
    Ok(())
}

/// `{seat, split_step: content}` replaces that step with its split proposal (the card's Split).
fn split_edits(tree: &mut Value, edits: &[Map<String, Value>]) -> Result<(), String> {
    let nodes = Nodes::of(tree, "");
    for e in edits.iter().filter(|e| e.contains_key("split_step")) {
        let wanted = s(&e["split_step"]).trim().to_string();
        let ptr = e.get("seat").and_then(|name| nodes.seat(&s(name)));
        let found = ptr.and_then(|p| list(&at(tree, p)["sub_plan"]["steps"]).iter().position(|st| s(&st["content"]) == wanted).map(|i| (p, i)));
        let Some((ptr, i)) = found else {
            return Err(format!("No step {} on seat {} to split", repr(&e["split_step"]), repr(e.get("seat").unwrap_or(&Value::Null))));
        };
        let node = at(tree, ptr);
        let mut steps = list(&node["sub_plan"]["steps"]);
        let body = steps[i]["body_markdown"].clone();
        let split: Vec<Value> = outcomes(&s(&steps[i]["content"])).into_iter().map(|c| json!({"content": c, "body_markdown": body})).collect();
        steps.splice(i..=i, split);
        (node["sub_plan"]["total"], node["sub_plan"]["steps"]) = (json!(steps.len()), json!(steps));
    }
    Ok(())
}

/// `ducky_swarm.apply_card_edits`: the card's edits `build_preview` doesn't apply on the tree:
/// `{seat, paths}` sets the lane, permission keys set `permissions` on a seat or group,
/// `{run_at_once}` the swarm's concurrency cap (the seat queue takes it at once), `{seat,
/// move_step, to_seat}` moves a step,
/// `{group, start_after}` makes the group wait. Unknown keys land in `warnings`.
fn apply_card_edits(preview: &mut Value, edits: &[Map<String, Value>]) -> Result<(), String> {
    let nodes = Nodes::of(preview, "/tree");
    let mut warnings: Vec<String> = vec![];
    for e in edits {
        let unknown: BTreeSet<&str> = e.keys().map(String::as_str).filter(|k| !EDIT_KEYS.contains(k)).collect();
        if !unknown.is_empty() {
            warnings.push(format!("Ignored edit keys {} in {}", unknown.into_iter().collect::<Vec<_>>().join(", "), repr(&Value::Object(e.clone()))));
        }
        if let Some(raw) = e.get("run_at_once") {
            match raw.as_i64().or_else(|| raw.as_str().and_then(|t| t.trim().parse().ok())) {
                Some(n) => {
                    preview["run_at_once"] = json!(n.max(1));
                    // The card's "Run at once": the seats wait under this cap from now on.
                    crate::panel_chats::seat_queue::set_cap(Some(n.max(1)));
                }
                None => warnings.push(format!("run_at_once needs a number, got {}", repr(raw))),
            }
        }
        let seat = || nodes.seat_or_err(e.get("seat").unwrap_or(&Value::Null));
        if let Some(moving) = e.get("move_step") {
            let (src, dst) = (seat()?, nodes.seat_or_err(e.get("to_seat").unwrap_or(&Value::Null))?);
            let node = at(preview, src);
            let name = s(&node["name"]);
            let mut steps = list(&node["sub_plan"]["steps"]);
            let Some(i) = steps.iter().position(|st| s(&st["content"]) == s(moving).trim()) else {
                return Err(format!("{name} has no step {}", repr(moving)));
            };
            if steps.len() == 1 {
                return Err(format!("{name}'s sub plan needs at least one step: drop the job instead."));
            }
            let hit = steps.remove(i);
            (node["sub_plan"]["total"], node["sub_plan"]["steps"]) = (json!(steps.len()), json!(steps));
            let node = at(preview, dst);
            let mut steps = list(&node["sub_plan"]["steps"]);
            steps.push(hit);
            (node["sub_plan"]["total"], node["sub_plan"]["steps"]) = (json!(steps.len()), json!(steps));
        } else if e.contains_key("seat") && e.contains_key("paths") {
            let paths: Vec<String> = strings(&e["paths"]).into_iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
            at(preview, seat()?)["paths"] = json!(paths);
        }
        if e.contains_key("seat") && truthy(&e.get("profile").cloned().unwrap_or_default()) {
            at(preview, seat()?)["profile"] = json!(s(&e["profile"]).trim());
        }
        let perms: Map<String, Value> = PERMISSIONS.iter().filter_map(|k| e.get(*k).map(|v| (k.to_string(), json!(truthy(v))))).collect();
        if !perms.is_empty() {
            let target = if e.contains_key("seat") { seat()? } else { nodes.group_or_err(e.get("group").unwrap_or(&Value::Null))? };
            let node = at(preview, target);
            if !node["permissions"].is_object() {
                node["permissions"] = json!({});
            }
            node["permissions"].as_object_mut().expect("permissions").extend(perms);
        }
        if let Some(after) = e.get("start_after") {
            let node = at(preview, nodes.group_or_err(e.get("group").unwrap_or(&Value::Null))?);
            let after = s(after).trim().to_string();
            node["after"] = if after.is_empty() { json!([]) } else { json!([after]) };
            node["start_after"] = json!(after);
        }
    }
    // Keep the derived fields in step with the edited tree.
    let seats: Vec<Value> = walk_seats(slice(&preview["tree"])).into_iter().cloned().collect();
    preview["lanes"] = Value::Object(seats.iter().map(|x| (s(&x["name"]), x["paths"].clone())).collect());
    for x in &seats {
        let name = s(&x["name"]);
        if let Some(sections) = preview["plan"]["sections"].as_array_mut() {
            for sec in sections.iter_mut().filter(|sec| s(&sec["seat"]) == name) {
                sec["steps"] = x["sub_plan"]["steps"].clone();
            }
        }
        if let Some(job) = preview["jobs"].get_mut(&name).filter(|j| j.is_object()) {
            job["paths"] = x["paths"].clone();
        }
    }
    if preview.get("estimate").is_some() {
        preview["estimate"] = estimate(&preview_seats(slice(&preview["tree"])));
    }
    if !warnings.is_empty() {
        preview["warnings"] = json!(warnings);
    }
    Ok(())
}

// --------------------------------------------------------------------------- the preview

/// What the person answered: the agent count, the size limits and the detail level (1-4).
pub(crate) struct Answers<'a> {
    pub agents: &'a Value,
    pub max_agents: i64,
    pub per_group: i64,
    pub detail: i64,
}

/// `ducky_swarm.build_preview`: the preview for `jobs` (`normalize_jobs`' output) with every
/// edit applied; Err names an edit that points at no seat, group or step.
// ponytail: the estimate's peak is the widest wave, not `seat_queue::Line::limit` (the cap
// applies when the seats run).
pub(crate) fn build_preview(goal: &str, jobs: &[Value], ask: &Answers, edits: &[Value], lead_model: &str) -> Result<Value, String> {
    let edits: Vec<Map<String, Value>> = edits.iter().filter_map(|e| e.as_object().cloned()).collect();
    let agents = parse_agents(ask.agents);
    let jobs = fix_routes(jobs, lead_model);
    let mut kept = capped_jobs(&job_edits(apply_detail(&jobs, ask.detail), &edits), agents, ask.max_agents);
    let mut tree = Value::Array(plan_tree(&kept, agents, ask.max_agents, ask.per_group));
    tree_edits(&mut tree, &edits)?;
    split_edits(&mut tree, &edits)?;
    if !edits.iter().any(|e| e.get("interfaces") == Some(&json!(false))) {
        kept.extend(add_integrator(tree.as_array_mut().expect("a tree"), lead_model));
    }
    let seats: Vec<Value> = walk_seats(slice(&tree)).into_iter().cloned().collect();
    let graph = preview_seats(slice(&tree));
    let deps = step_deps(&graph, &HashMap::new());
    let muted: Vec<Value> = walk_groups(slice(&tree)).into_iter().filter(|g| truthy(&g["muted"])).map(|g| g["group"].clone()).collect();
    let sections: Vec<Value> = seats.iter().map(|x| json!({"seat": x["name"], "title": x["sub_plan"]["title"], "after": list(&x["sub_plan"]["after"]), "steps": x["sub_plan"]["steps"]})).collect();
    let lanes: Map<String, Value> = seats.iter().map(|x| (s(&x["name"]), x["paths"].clone())).collect();
    let by_job: Map<String, Value> = seats.iter().map(|x| (s(&x["name"]), kept.iter().find(|j| j["name"] == x["job"]).cloned().unwrap_or_default())).collect();
    let mut preview = json!({
        "goal": goal, "detail": ask.detail, "levels": detail_levels(&jobs, agents, ask.max_agents, ask.per_group),
        "agents": seats.len(), "max_agents": ask.max_agents, "per_group": ask.per_group,
        "tree": tree, "muted": muted,
        "lanes": lanes,
        "plan": {"title": goal, "sections": sections},
        "estimate": estimate(&graph), "oversized": oversized_steps(&graph), "balance": balance(&graph, &deps, 0),
        "jobs": by_job,
    });
    apply_card_edits(&mut preview, &edits)?;
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_teams_preview_shows_what_its_seats_cost_when_their_models_have_a_price() {
        let seat = |name: &str, model: &str| json!({"name": name, "model": model, "paths": [], "sub_plan": {"steps": [{"content": "a"}, {"content": "b"}]}});
        let tree = json!([seat("Coder", "claude:sonnet"), seat("Local", "ollama:llama")]);
        let mut preview = json!({"tree": tree.clone(), "estimate": estimate(&preview_seats(slice(&tree)))});
        let price = |model: &str| (model == "sonnet").then_some((3.0, 0.3, 15.0, 3.75));
        price_estimate(&mut preview, &price);
        // 300k tokens: 95% cached input at $0.30/M, 5% output at $15/M.
        assert_eq!(preview["estimate"]["seats"]["Coder"]["cost_usd"], json!(0.31));
        assert!(preview["estimate"]["seats"]["Local"]["cost_usd"].is_null());
        assert_eq!(preview["estimate"]["total"]["cost_usd"], json!(0.31));
        assert!(preview["estimate"]["total"]["text"].as_str().unwrap_or_default().ends_with(" · ~$0.31"));
        price_estimate(&mut preview, &price);
        assert_eq!(preview["estimate"]["total"]["text"].as_str().unwrap_or_default().matches("~$").count(), 1, "priced twice, said once");
    }

    fn job(name: &str, kind: &str, steps: &[&str]) -> Value {
        json!({"name": name, "purpose": "", "task": "", "kind": kind, "profile": "developer", "suggested_model": "", "model": "",
               "paths": [], "steps": steps_of(&json!(steps))})
    }

    #[test]
    fn eight_jobs_nest_by_area_and_keep_tester_and_reviewer_at_the_root() {
        let jobs: Vec<Value> = [("Modeling", "modeling"), ("Texture", "material"), ("Verse", "verse"), ("UI", "ui"), ("Narrative", "narrative"), ("Research", "research"), ("Test", "test"), ("Review", "review")]
            .iter()
            .map(|(n, k)| job(n, k, &["one"]))
            .collect();
        let tree = plan_tree(&jobs, Agents::Auto, 8, 5);
        let groups: Vec<String> = walk_groups(&tree).iter().map(|g| s(&g["group"])).collect();
        assert_eq!(groups, ["Art: assets", "Code: gameplay"]);
        let root: Vec<String> = tree.iter().filter(|n| n.get("group").is_none()).map(|n| s(&n["name"])).collect();
        assert_eq!(root, ["Narrative lead", "Research lead", "Tester", "Reviewer"]);
        assert_eq!(capped_jobs(&jobs, Agents::Count(7), 0).len(), 7);
    }

    #[test]
    fn questions_ask_only_what_is_unanswered() {
        let jobs = [job("Verse", "verse", &["a"])];
        let ids = |qs: Vec<Value>| qs.iter().map(|q| s(&q["id"])).collect::<Vec<_>>();
        assert_eq!(ids(questions_for(&jobs, &json!(""), 0, 0, 0, SUGGESTED_MAX_AGENTS)), ["detail", "agents", "size_limits", "model:0"]);
        // A small login: the size suggested is the one passed in.
        let asked = questions_for(&jobs, &json!("auto"), 0, 0, 2, 2);
        assert_eq!((s(&asked[0]["options"][0]["id"]), s(&asked[0]["options"][0]["label"])), ("2/5".to_string(), "2 total · 5 per group (suggested)".to_string()));
        let mut picked = jobs[0].clone();
        picked["model"] = json!("codex:gpt-5");
        assert!(questions_for(&[picked], &json!("auto"), 8, 5, 2, SUGGESTED_MAX_AGENTS).is_empty());
    }

    #[test]
    fn the_preview_adds_an_integrator_first_and_applies_edits() {
        let jobs: Vec<Value> = ["A", "B", "C"].iter().map(|n| job(n, "app", &[format!("{n}: x, y, z and w").as_str()])).collect();
        let ask = Answers { agents: &json!("auto"), max_agents: 8, per_group: 5, detail: 2 };
        let edits = [json!({"seat": "A lead", "model": "codex:gpt-5"}), json!({"seat": "A lead", "thinking": "high"}), json!({"run_at_once": "2"}), json!({"bogus": 1})];
        let preview = build_preview("Goal", &jobs, &ask, &edits, "").expect("preview");
        assert_eq!(preview["agents"], 4);
        assert_eq!((&preview["tree"][0]["model"], &preview["tree"][0]["thinking"]), (&json!("codex:gpt-5"), &json!("high")));
        assert_eq!(preview["tree"][0]["sub_plan"]["after"], json!(["Integrator#1"]));
        assert_eq!(preview["balance"]["waves"], json!([1, 3, 1]));
        assert_eq!(preview["oversized"].as_array().map(Vec::len), Some(3));
        assert_eq!(preview["run_at_once"], 2);
        assert_eq!(preview["estimate"]["total"]["minutes"], 30);
        assert!(s(&preview["warnings"][0]).contains("bogus"));
        let bad = build_preview("Goal", &jobs, &ask, &[json!({"seat": "Nobody", "model": "x"})], "");
        assert!(bad.unwrap_err().starts_with("No seat called 'Nobody'"));
    }

    #[test]
    fn a_split_edit_replaces_the_step_with_its_outcomes() {
        let jobs = [job("Store", "app", &["Store: upload, events and deploy"])];
        let ask = Answers { agents: &json!("auto"), max_agents: 8, per_group: 5, detail: 2 };
        let preview = build_preview("G", &jobs, &ask, &[json!({"seat": "Store lead", "split_step": "Store: upload, events and deploy"})], "").expect("preview");
        let steps: Vec<String> = list(&preview["tree"][0]["sub_plan"]["steps"]).iter().map(|st| s(&st["content"])).collect();
        assert_eq!(steps, ["Store: upload", "Store: events", "Store: deploy"]);
    }
}
