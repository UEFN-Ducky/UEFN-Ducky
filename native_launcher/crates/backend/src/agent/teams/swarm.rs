//! Swarms (`tools/panel/swarm_build.py`): the record at `.ducky/swarms/<id>/swarm.json` (its
//! `Hands over:` rows and the seats waiting on a step), the lead's plan read as a swarm tree
//! with `ducky_swarm_create`'s checks (all seats or none), and seating what waits on a step.
//!
//! The tools seat builds a swarm with [`seats_from_plan`] then [`validate`]; a plan save
//! seats the waiting ones with [`on_step_completed`].

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::seats;
use crate::agent::plans::tree::{children, flatten, id, is_done, nodes_of, status, waiting_on};
use crate::api::Api;
use crate::files::lanes::{self, Env};
use crate::store::pyjson::{pystr, repr, truthy};

pub const SWARMS_DIR: &str = ".ducky/swarms";

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn list(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

/// `read_records`: every swarm's `swarm.json` under `<root>/.ducky/swarms`, by folder name;
/// no root, no records.
#[allow(clippy::disallowed_methods)] // on a blocking thread
pub fn read_records(root: &str) -> Vec<Value> {
    if root.trim().is_empty() {
        return Vec::new();
    }
    let base = Path::new(root).join(SWARMS_DIR);
    let mut names: Vec<_> = std::fs::read_dir(&base).map(|it| it.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
    names.sort();
    names.into_iter().filter_map(|name| std::fs::read_to_string(base.join(name).join("swarm.json")).ok()).filter_map(|t| serde_json::from_str::<Value>(&t).ok()).filter(Value::is_object).collect()
}

/// `_save`: `<root>/<record.dir>/swarm.json`, as `json.dumps(record, indent=1)`.
/// ponytail: written straight to the disk, not through the project writer's history, and
/// non-ASCII stays as is (Python escapes it); both read back the same.
#[allow(clippy::disallowed_methods)] // on a blocking thread
pub fn write_record(root: &str, record: &Value) -> Result<(), String> {
    let path = Path::new(root).join(s(&record["dir"])).join("swarm.json");
    let mut text = Vec::new();
    let mut out = serde_json::Serializer::with_formatter(&mut text, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(record, &mut out).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, text).map_err(|e| e.to_string())
}

/// `handovers_for`: the `Hands over:` rows `section_id` gives.
pub fn handovers<'a>(records: &'a [Value], section_id: &str) -> Vec<&'a Value> {
    records.iter().flat_map(|r| r["handovers"].as_array().into_iter().flatten()).filter(|h| s(&h["from_section"]) == section_id).collect()
}

// --------------------------------------------------------------------------- plan readiness

fn is_open_status(node: &Value) -> bool {
    matches!(status(node).trim().to_lowercase().as_str(), "" | "pending" | "in_progress")
}

/// Whether `node_id` exists in `plan` (last match wins, as `waiting_on` resolves ids).
pub fn has_node(plan: &Value, node_id: &str) -> bool {
    let target = node_id.trim();
    !target.is_empty() && flatten(nodes_of(plan)).iter().any(|n| id(n) == target)
}

/// Whether `node_id` exists in `plan` AND is done (`completed` or `cancelled`).
/// Returns `false` when `node_id` is absent or still open.
pub fn is_node_done(plan: &Value, node_id: &str) -> bool {
    let target = node_id.trim();
    if target.is_empty() {
        return false;
    }
    flatten(nodes_of(plan)).iter().rev().find(|n| id(n) == target).is_some_and(|n| is_done(&status(n)))
}

fn push_unique(out: &mut Vec<String>, ids: impl IntoIterator<Item = String>) {
    for item in ids {
        if !item.is_empty() && !out.contains(&item) {
            out.push(item);
        }
    }
}

fn waiting_ids(plan: &Value, node: &Value) -> Vec<String> {
    waiting_on(plan, node).into_iter().map(|w| s(&w["id"])).filter(|w| !w.is_empty()).collect()
}

/// Inspect `section_id` in `plan`, propagating `held = held || !waiting_on(plan, node).is_empty()`
/// top-down from ancestors through the section to every open leaf step.
/// Returns `(has_startable, unique_blockers)`.
fn inspect_section(plan: &Value, section_id: &str) -> (bool, Vec<String>) {
    let target = section_id.trim();
    if target.is_empty() {
        return (true, Vec::new());
    }
    fn find<'a>(plan: &'a Value, nodes: &'a [Value], target: &str, anc_held: bool, anc_blockers: &[String]) -> Option<(&'a Value, bool, Vec<String>)> {
        for node in nodes.iter().filter(|n| n.is_object()) {
            if id(node) == target {
                return Some((node, anc_held, anc_blockers.to_vec()));
            }
            let own = waiting_ids(plan, node);
            let held = anc_held || !own.is_empty();
            let mut next_blockers = anc_blockers.to_vec();
            push_unique(&mut next_blockers, own);
            if let Some(found) = find(plan, children(node), target, held, &next_blockers) {
                return Some(found);
            }
        }
        None
    }
    let Some((section, anc_held, anc_blockers)) = find(plan, nodes_of(plan), target, false, &[]) else {
        return (true, Vec::new());
    };
    fn walk_open(plan: &Value, node: &Value, parent_held: bool, path_blockers: &[String], open_count: &mut usize, any_startable: &mut bool, blockers: &mut Vec<String>) {
        if !node.is_object() {
            return;
        }
        let own = waiting_ids(plan, node);
        let held = parent_held || !own.is_empty();
        let mut next_blockers = path_blockers.to_vec();
        push_unique(&mut next_blockers, own);
        let kids = children(node);
        if kids.is_empty() {
            if is_open_status(node) {
                *open_count += 1;
                if !held {
                    *any_startable = true;
                }
                push_unique(blockers, next_blockers);
            }
            return;
        }
        for kid in kids {
            walk_open(plan, kid, held, &next_blockers, open_count, any_startable, blockers);
        }
    }
    let (mut open_count, mut any_startable, mut blockers) = (0usize, false, Vec::new());
    walk_open(plan, section, anc_held, &anc_blockers, &mut open_count, &mut any_startable, &mut blockers);
    if open_count == 0 {
        return (true, Vec::new());
    }
    (any_startable, blockers)
}

/// Whether `section_id` has at least one open (`pending`/`in_progress`) leaf step that is not
/// held by an unfinished `after` on itself, its section, or any ancestor. Returns `true` if
/// `section_id` is not found or has no open leaf steps (never falsely defers unknown/empty sections).
pub fn has_startable_step(plan: &Value, section_id: &str) -> bool {
    inspect_section(plan, section_id).0
}

/// Unique unfinished `waiting_on` node IDs blocking `section_id` (from its ancestors, the section
/// itself, or its open leaf steps).
pub fn section_blockers(plan: &Value, section_id: &str) -> Vec<String> {
    inspect_section(plan, section_id).1
}

fn descendant_ids(plan: &Value, section_id: &str) -> HashSet<String> {
    let target = section_id.trim();
    if target.is_empty() {
        return HashSet::new();
    }
    flatten(nodes_of(plan))
        .into_iter()
        .find(|n| id(n) == target)
        .map(|sec| flatten(std::slice::from_ref(sec)).into_iter().map(id).collect())
        .unwrap_or_default()
}

/// Pick the primary blocker id for a deferred section (preferring an explicit `start_after`,
/// else the first blocker outside the section itself, else the first blocker).
pub fn primary_blocker(plan: Option<&Value>, section_id: &str, explicit: &str, blockers: &[String]) -> String {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    if let Some(plan) = plan {
        let own = descendant_ids(plan, section_id);
        if let Some(ext) = blockers.iter().find(|b| !own.contains(*b)) {
            return ext.clone();
        }
    }
    blockers.first().cloned().unwrap_or_else(|| section_id.trim().to_string())
}

/// Every section id already waiting in `records` for any of `plan_keys`.
pub fn waiting_section_ids(records: &[Value], plan_keys: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for rec in records {
        if !plan_keys.iter().any(|k| !k.is_empty() && s(&rec["plan_id"]) == *k) {
            continue;
        }
        for w in list(&rec["waiting"]) {
            let sid = s(&w["section_id"]).trim().to_string();
            if !sid.is_empty() {
                out.insert(sid);
            }
            let seat_sid = s(&w["seat"]["sub_plan"]["id"]).trim().to_string();
            if !seat_sid.is_empty() {
                out.insert(seat_sid);
            }
            if let Some(group) = w.get("group").filter(|g| g.is_object()) {
                let gid = s(&group["id"]).trim().to_string();
                if !gid.is_empty() {
                    out.insert(gid);
                }
                for seat in walk_seats(std::slice::from_ref(group)) {
                    let gsid = s(&seat["sub_plan"]["id"]).trim().to_string();
                    if !gsid.is_empty() {
                        out.insert(gsid);
                    }
                }
            }
        }
    }
    out
}

/// Whether a `record["waiting"]` entry is ready to wake given the live `plan` and `done_ids`.
pub fn is_waiting_entry_due(entry: &Value, plan: Option<&Value>, done_ids: &HashSet<String>) -> bool {
    let satisfied = |dep: &str| {
        let d = dep.trim();
        !d.is_empty() && (done_ids.contains(d) || plan.is_some_and(|p| is_node_done(p, d)))
    };
    if let Some(group) = entry.get("group").filter(|g| g.is_object()) {
        let explicit = s(&group["start_after"]);
        let dep = if explicit.trim().is_empty() { s(&entry["after"]) } else { explicit };
        return dep.trim().is_empty() || satisfied(&dep);
    }
    let explicit = s(&entry["seat"]["start_after"]).trim().to_string();
    if !explicit.is_empty() && !satisfied(&explicit) {
        return false;
    }
    let section_id = s(&entry["section_id"]).trim().to_string();
    if !section_id.is_empty() {
        if let Some(p) = plan.filter(|p| has_node(p, &section_id)) {
            return has_startable_step(p, &section_id);
        }
    }
    if !explicit.is_empty() {
        return true;
    }
    satisfied(&s(&entry["after"]))
}

// --------------------------------------------------------------------------- the tree

/// `walk_groups`: every group, depth first.
pub fn walk_groups(nodes: &[Value]) -> Vec<&Value> {
    let mut out = Vec::new();
    for node in nodes.iter().filter(|n| n.get("group").is_some()) {
        out.push(node);
        out.extend(walk_groups(node["groups"].as_array().map(Vec::as_slice).unwrap_or_default()));
    }
    out
}

/// `walk_seats`: every seat, a group's own seats before its groups'.
pub fn walk_seats(nodes: &[Value]) -> Vec<&Value> {
    let mut out = Vec::new();
    for node in nodes {
        if node.get("group").is_some() {
            out.extend(walk_seats(node["seats"].as_array().map(Vec::as_slice).unwrap_or_default()));
            out.extend(walk_seats(node["groups"].as_array().map(Vec::as_slice).unwrap_or_default()));
        } else {
            out.push(node);
        }
    }
    out
}

pub(super) fn walk_seats_mut(nodes: &mut [Value], visit: &mut dyn FnMut(&mut Value)) {
    for node in nodes {
        if node.get("group").is_some() {
            for key in ["seats", "groups"] {
                if let Some(kids) = node[key].as_array_mut() {
                    walk_seats_mut(kids, visit);
                }
            }
        } else {
            visit(node);
        }
    }
}

/// `_line`: the text after `label:` on its line (`**Files:**`, `Files**:` too), "" when absent.
fn line(body: &str, label: &str) -> String {
    let re = Regex::new(&format!(r"(?im)^\s*(?:\*\*)?{label}(?:\*\*)?\s*:(?:\*\*)?\s*(.+)$")).expect("a line pattern");
    re.captures(body).map(|c| c[1].trim().to_string()).unwrap_or_default()
}

static TICKED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]+)`").expect("ticks"));
static SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[,;\s()]+").expect("separators"));
// A lane is a path or a glob: a slash or a '*', or a file name with an extension.
// ponytail: bare names need a 1-4 letter extension (or .verse), as Python's `_PATHISH`.
static PATHISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[/\\*]|\.(?:[A-Za-z][A-Za-z0-9]{0,3}|verse)$").expect("paths"));
static TO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+to\s+").expect("to"));

/// `_paths`: the backticked paths (spaces kept) and the bare words around them, each only
/// when it reads as a path or glob.
fn paths(text: &str) -> Vec<String> {
    let ticked = TICKED.captures_iter(text).map(|c| c[1].to_string());
    let bare = TICKED.replace_all(text, " ");
    let rest: Vec<String> = SPLIT.split(&bare).map(str::to_string).collect();
    let mut out: Vec<String> = Vec::new();
    for p in ticked.chain(rest) {
        let p = p.trim_matches([' ', '.', '`']).to_string();
        if !p.is_empty() && PATHISH.is_match(&p) && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// `os.path.splitext(p)[1].lower()`.
fn ext(p: &str) -> String {
    let base = p.rsplit(['/', '\\']).next().unwrap_or_default();
    let named = base.trim_start_matches('.');
    named.rfind('.').map(|i| named[i..].to_lowercase()).unwrap_or_default()
}

/// `_profile_for_files`: the ducky a seat's Files call for; code and anything mixed goes
/// to Developer.
fn profile_for_files(paths: &[String]) -> String {
    let kinds: std::collections::HashSet<&str> = paths
        .iter()
        .map(|p| match ext(p.trim_end_matches(['/', '*'])).as_str() {
            ".verse" => "verse-coder",
            ".blend" | ".fbx" | ".obj" | ".glb" | ".gltf" => "3d-modeler",
            _ => "developer",
        })
        .collect();
    if kinds.len() == 1 { kinds.into_iter().next().unwrap_or("developer").to_string() } else { "developer".into() }
}

fn plain(text: &str) -> String {
    text.replace(['*', '`'], "").trim().to_string()
}

fn kids(node: &Value) -> Vec<&Value> {
    node["children"].as_array().into_iter().flatten().filter(|c| c.is_object()).collect()
}

/// The `Hands over:` line split at its arrow (`→`, `->`) or at its last ` to ` outside
/// backticks, whichever comes first.
fn split_handover(hands: &str) -> Option<(String, String)> {
    let arrow = ["→", "->"].iter().filter_map(|a| hands.find(a).map(|i| (i, a.len()))).min();
    let to = TO.find_iter(hands).find(|m| !hands[m.end()..].contains('`')).map(|m| (m.start(), m.end() - m.start()));
    let (at, len) = match (arrow, to) {
        (Some(a), Some(t)) => a.min(t),
        (a, t) => a.or(t)?,
    };
    Some((hands[..at].trim_end().to_string(), hands[at + len..].trim_start().to_string()))
}

/// `seats_from_plan`: a section whose children are steps is a seat (its sub plan), one whose
/// children are sections a group, at any depth; top-level steps stay with the lead.
pub fn seats_from_plan(plan: &Value) -> Vec<Value> {
    fn seat(sec: &Value) -> Value {
        let body = s(&sec["body_markdown"]);
        let name = s(&sec["content"]).trim().to_string();
        let planned = s(&sec["planned_assignee"]).trim().to_string();
        let files = paths(&line(&body, "Files"));
        let mut profile = plain(&line(&body, "Ducky"));
        if profile.is_empty() {
            profile = if planned.is_empty() { profile_for_files(&files) } else { planned.clone() };
        }
        let steps: Vec<Value> = kids(sec).into_iter().map(|st| json!({"id": s(&st["id"]), "content": s(&st["content"]), "body_markdown": s(&st["body_markdown"])})).collect();
        let hands = line(&body, "Hands over");
        let handover = if hands.is_empty() { None } else { split_handover(&hands) }
            .map(|(given, to)| json!({"paths": paths(&given), "to": plain(&to).trim_matches([' ', '.'])}))
            .unwrap_or(Value::Null);
        let account = plain(&line(&body, "Account"));
        let thinking = {
            let t = plain(&line(&body, "Thinking"));
            if t.is_empty() { plain(&line(&body, "Effort")) } else { t }
        };
        let mut out = json!({
            "name": name, "job": name, "kind": "", "profile": profile, "model": plain(&line(&body, "Model")),
            "planned_assignee": planned, "assignee": s(&sec["assignee"]).trim(), "paths": files, "handover": handover,
            "start_after": plain(&line(&body, "Start after")),
            "sub_plan": {"id": s(&sec["id"]), "title": name, "done": 0, "total": steps.len(), "steps": steps},
        });
        if !account.is_empty() {
            out["account"] = json!(account);
        }
        if !thinking.is_empty() {
            out["thinking"] = json!(thinking);
        }
        out
    }
    fn node(sec: &Value) -> Value {
        let children = kids(sec);
        if !children.iter().any(|k| !kids(k).is_empty()) {
            return seat(sec);
        }
        // Loose steps beside sub-sections stay with the lead.
        let sub: Vec<Value> = children.into_iter().filter(|k| !kids(k).is_empty()).map(node).collect();
        let body = s(&sec["body_markdown"]);
        // The card writes "Muted: yes|no"; missing = muted.
        let muted = plain(&line(&body, "Muted")).to_lowercase();
        let (groups, seats): (Vec<Value>, Vec<Value>) = sub.into_iter().partition(|n| n.get("group").is_some());
        json!({
            "group": s(&sec["content"]).trim(), "id": s(&sec["id"]), "purpose": "",
            "muted": !["no", "false", "off"].contains(&muted.as_str()), "start_after": plain(&line(&body, "Start after")),
            "seats": seats, "groups": groups,
        })
    }
    plan["nodes"].as_array().into_iter().flatten().filter(|sec| sec.is_object() && !kids(sec).is_empty()).map(node).collect()
}

// --------------------------------------------------------------------------- validate

fn is_abs(p: &str) -> bool {
    p.starts_with('/') || (p.len() > 1 && p.as_bytes()[1] == b':')
}

/// `_relative_lane`: relative to the open project when inside it, kept full inside another
/// of the person's projects, refused anywhere else.
fn relative_lane(env: &Env, path: &str, root: &str) -> Result<String, String> {
    let mut p = path.trim().replace('\\', "/");
    if is_abs(&p) {
        let r = root.replace('\\', "/").trim_end_matches('/').to_string();
        let (pl, rl) = (p.to_lowercase(), r.to_lowercase());
        if !r.is_empty() && (pl == rl || pl.starts_with(&format!("{rl}/"))) {
            p = p[r.len()..].trim_start_matches('/').to_string();
            if p.is_empty() {
                p = "**".into();
            }
        } else {
            return lanes::normalize_glob(env, &p).map_err(|_| "lane outside project".to_string());
        }
    }
    lanes::normalize_glob(env, &p)
}

/// `validate`: every reason a build would fail halfway, checked before anything is made.
/// Lanes are rewritten project-relative in place.
pub fn validate(tree: &mut [Value], env: &Env, root: &str) -> Vec<String> {
    let mut errors = Vec::new();
    // group_create reuses a same-name group anywhere on the island: names are unique tree-wide.
    let names: Vec<String> = walk_groups(tree).iter().map(|g| s(&g["group"])).collect();
    let mut twice: Vec<&String> = names.iter().filter(|n| names.iter().filter(|m| m == n).count() > 1).collect();
    twice.sort();
    twice.dedup();
    errors.extend(twice.into_iter().map(|n| format!("two groups called {} (the second would reuse the first)", repr(&json!(n)))));
    fn check_groups(nodes: &[Value], at: &str, errors: &mut Vec<String>) {
        for g in nodes.iter().filter(|n| n.get("group").is_some()) {
            let name = repr(&g["group"]);
            if s(&g["group"]).trim().is_empty() {
                errors.push(format!("{at}: a group has no name"));
            }
            if walk_seats(std::slice::from_ref(g)).is_empty() {
                errors.push(format!("group {name}: no seats"));
            }
            let inner: Vec<Value> = [list(&g["seats"]), list(&g["groups"])].concat();
            check_groups(&inner, &format!("group {name}"), errors);
        }
    }
    check_groups(tree, "root", &mut errors);
    let (mut seen, mut owner, mut i) = (Vec::<String>::new(), std::collections::HashMap::<String, String>::new(), 0);
    walk_seats_mut(tree, &mut |seat| {
        i += 1;
        let label = format!("seat {i}");
        let name = s(&seat["name"]);
        if seen.contains(&name) {
            errors.push(format!("{label}: two seats called {}", repr(&json!(name))));
        }
        seen.push(name.clone());
        if s(&seat["profile"]).trim().is_empty() {
            errors.push(format!("{label}: no ducky profile"));
        }
        let mut fixed = Vec::new();
        for p in list(&seat["paths"]).iter().map(pystr) {
            match relative_lane(env, &p, root) {
                Ok(lane) => fixed.push(lane),
                Err(err) if err == "lane outside project" => errors.push(format!("{label}: {err}")),
                Err(err) => errors.push(format!("{label}: {err} ({p})")),
            }
        }
        fixed.sort();
        fixed.dedup();
        seat["paths"] = json!(fixed);
        let sp = &seat["sub_plan"];
        let ids = std::iter::once(s(&sp["id"])).chain(list(&sp["steps"]).into_iter().map(|st| s(&st["id"])));
        for sid in ids.filter(|sid| !sid.is_empty()) {
            let held = owner.entry(sid.clone()).or_insert_with(|| name.clone());
            if *held != name {
                errors.push(format!("{label}: step {sid} is already {held}'s"));
            }
        }
    });
    if errors.is_empty() {
        let set: Vec<(String, Option<Vec<String>>)> = walk_seats(tree).iter().map(|seat| (s(&seat["name"]), Some(list(&seat["paths"]).iter().map(pystr).collect()))).collect();
        match lanes::check_lane_set(env, &set) {
            Ok((found, _)) => errors.extend(found),
            Err(err) => errors.push(err),
        }
    }
    errors
}

// --------------------------------------------------------------------------- seating

/// `_ping_text`: the seat's first message.
pub(super) fn ping_text(seat: &Value) -> String {
    let hint: Vec<String> = list(&seat["files_hint"]).iter().map(pystr).collect();
    let files = if hint.is_empty() {
        String::new()
    } else {
        let more = if hint.len() > 20 { format!(" and {} more", hint.len() - 20) } else { String::new() };
        format!(" Your files (work in your own sandbox worktree): {}{more}.", hint[..hint.len().min(20)].join(", "))
    };
    format!("Seat check for the swarm: reply with one word, ok. Your sub plan comes next. Put every deliverable in {}/ (it outlives your sandbox and this chat).{files}", s(&seat["outputs"]))
}

/// What seating the waiting ones did: the seats started, and each sub plan to assign to
/// its new chat (`(node id, chat id)`); the caller writes those into the plan it holds.
#[derive(Debug, Default, PartialEq)]
pub struct Seated {
    pub started: Vec<String>,
    pub assign: Vec<(String, String)>,
}

/// `chat_title`: a member chat's title, its sub plan's title (the work), never the seat key ("Verse lead").
pub fn chat_title(seat: &Value) -> String {
    let title = s(&seat["sub_plan"]["title"]).trim().to_string();
    if title.is_empty() { s(&seat["name"]) } else { title }
}

/// `short_name`: the team folder's name, the goal's first line cut at a word near 60 characters.
pub fn short_name(goal: &str) -> String {
    const CAP: usize = 60;
    let line = goal.trim().lines().next().unwrap_or("").trim();
    if line.chars().count() <= CAP {
        return if line.is_empty() { "Swarm".into() } else { line.to_string() };
    }
    let head: String = line.chars().take(CAP).collect();
    let cut = head.rsplit_once(' ').map_or(head.as_str(), |(a, _)| a);
    format!("{}…", cut.trim_end_matches([' ', ',', '.', ':', ';', '-']))
}

/// `PanelSwarmApi.invite` (`ducky_group_invite` as an agent) or moving an existing planned chat
/// into `group_id` with its lane: returns the seated chat's id.
async fn seat_member(api: &Api, group_id: &str, seat: &Value) -> Result<String, String> {
    let existing = s(&seat["existing"]).trim().to_string();
    if !existing.is_empty() {
        let arc = api.handle().ok_or_else(|| "API handle unavailable".to_string())?;
        let add_args: Map<String, Value> = [("group_id".into(), json!(group_id)), ("conv_id".into(), json!(existing))].into_iter().collect();
        let added = Box::pin(crate::api::chats::group_add_member(Arc::clone(&arc), add_args)).await?;
        if added["ok"] == false {
            let err = pystr(&added["error"]);
            return Err(if err.is_empty() { "group_add_member failed".into() } else { err });
        }
        let paths = list(&seat["paths"]);
        if !paths.is_empty() {
            let lane_args: Map<String, Value> = [("group_id".into(), json!(group_id)), ("member_conv_id".into(), json!(existing)), ("write_allowed".into(), Value::Array(paths))].into_iter().collect();
            let set = seats::group_set_member_lane(arc, lane_args).await?;
            if set["ok"] == false {
                let err = pystr(&set["error"]);
                return Err(if err.is_empty() { "group_set_member_lane failed".into() } else { err });
            }
        }
        return Ok(existing);
    }
    let profile = s(&seat["profile"]);
    if crate::api::chats::for_teams::agent_profile(api, &profile).await?.is_none() {
        return Err(format!("No ducky named {}. Call ducky_list_duckies to see available duckies.", repr(&json!(profile))));
    }
    let paths = list(&seat["paths"]);
    let lane = (!paths.is_empty()).then(|| Value::Array(paths));
    let thinking = s(&seat["thinking"]);
    let res = seats::invite_with_thinking(api, group_id, &profile, &s(&seat["model"]), &s(&seat["account"]), lane.as_ref(), &chat_title(seat), true, &thinking).await?;
    if res["ok"] != true {
        let err = pystr(&res["error"]);
        return Err(if err.is_empty() { "group_invite failed".into() } else { err });
    }
    Ok(s(&res["member"]["member_conv_id"]))
}

/// Find or create a waiting group under `parent_folder` and apply its `muted` flag.
async fn create_group(api: &Api, name: &str, parent_folder: &str, muted: bool) -> Result<(String, String), String> {
    let arc = api.handle().ok_or_else(|| "API handle unavailable".to_string())?;
    let args: Map<String, Value> = [("name".into(), json!(name)), ("folder_id".into(), json!(parent_folder)), ("open_tab".into(), json!(false))].into_iter().collect();
    let res = Box::pin(crate::api::chats::group_find_or_create(Arc::clone(&arc), args)).await?;
    if res["ok"] != true {
        let err = pystr(&res["error"]);
        return Err(if err.is_empty() { "group_find_or_create failed".into() } else { err });
    }
    let (gid, folder) = (s(&res["id"]), s(&res["folder_id"]));
    if muted && !gid.is_empty() {
        let mute_args: Map<String, Value> = [("conv_id".into(), json!(gid)), ("muted".into(), json!(true))].into_iter().collect();
        let _ = crate::api::chats::set_muted(arc, mute_args).await;
    }
    Ok((gid, folder))
}

type GroupWakeFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// Create a due waiting group and seat its ready members, re-deferring any still-blocked child
/// seats or nested groups into `redeferred`.
fn wake_group<'a>(
    api: &'a Api,
    mut group: Value,
    parent_folder: String,
    plan: Option<&'a Value>,
    done_ids: &'a HashSet<String>,
    ready: &'a mut Vec<Value>,
    redeferred: &'a mut Vec<Value>,
) -> GroupWakeFuture<'a> {
    Box::pin(async move {
        let (gid, folder_id) = create_group(api, &s(&group["group"]), &parent_folder, truthy(&group["muted"])).await?;
        group["group_id"] = json!(gid);
        group["folder_id"] = json!(folder_id);
        group["start_after"] = json!("");
        for mut seat in list(&group["seats"]) {
            let explicit = s(&seat["start_after"]).trim().to_string();
            let explicit_blocked = !explicit.is_empty() && !done_ids.contains(&explicit) && !plan.is_some_and(|p| is_node_done(p, &explicit));
            let sec_id = s(&seat["sub_plan"]["id"]);
            let plan_blocked = plan.is_some_and(|p| !has_startable_step(p, &sec_id));
            if explicit_blocked || plan_blocked {
                let mut blockers = Vec::new();
                if explicit_blocked {
                    blockers.push(explicit.clone());
                }
                if let Some(p) = plan {
                    push_unique(&mut blockers, section_blockers(p, &sec_id));
                }
                let primary = primary_blocker(plan, &sec_id, if explicit_blocked { &explicit } else { "" }, &blockers);
                seat["status"] = json!("waiting");
                redeferred.push(json!({"after": primary, "after_all": blockers, "section_id": sec_id, "group_id": gid, "seat": seat}));
                continue;
            }
            seat["conv_id"] = json!(seat_member(api, &gid, &seat).await?);
            seat["created"] = json!(true);
            seat["start_after"] = json!("");
            ready.push(seat);
        }
        for sub in list(&group["groups"]) {
            let sub_after = s(&sub["start_after"]).trim().to_string();
            let sub_blocked = !sub_after.is_empty() && !done_ids.contains(&sub_after) && !plan.is_some_and(|p| is_node_done(p, &sub_after));
            if sub_blocked {
                redeferred.push(json!({"after": sub_after, "parent_folder": folder_id, "group": sub}));
            } else {
                wake_group(api, sub, folder_id.clone(), plan, done_ids, ready, redeferred).await?;
            }
        }
        Ok(())
    })
}

async fn wake_waiting(api: &Api, root: &str, plan_keys: &[String], plan: Option<&Value>, done_ids: &HashSet<String>) -> Result<Seated, String> {
    let owned = root.to_string();
    let records = tokio::task::spawn_blocking(move || read_records(&owned)).await.unwrap_or_default();
    let mut done = Seated::default();
    for mut record in records {
        if !plan_keys.iter().any(|k| !k.is_empty() && s(&record["plan_id"]) == *k) {
            continue;
        }
        let (due, mut left): (Vec<Value>, Vec<Value>) = list(&record["waiting"]).into_iter().partition(|w| is_waiting_entry_due(w, plan, done_ids));
        if due.is_empty() {
            continue;
        }
        let mut ready = Vec::new();
        let mut redeferred = Vec::new();
        for w in due {
            if let Some(group) = w.get("group").filter(|g| g.is_object()).cloned() {
                wake_group(api, group, s(&w["parent_folder"]), plan, done_ids, &mut ready, &mut redeferred).await?;
                continue;
            }
            let mut seat = w["seat"].clone();
            seat["conv_id"] = json!(seat_member(api, &s(&w["group_id"]), &seat).await?);
            seat["created"] = json!(true);
            seat["start_after"] = json!("");
            ready.push(seat);
        }
        left.extend(redeferred);
        record["waiting"] = json!(left);
        // Returning `(section_id, cid)` in `done.assign` lets `save_plan` write `assignee = cid`
        // and immediately invoke `keep::keep_members`, which wakes the seat cleanly with TASK_TEXT
        // via `seat_queue::start_seat` (never `RUNS.queue_pending`).
        for seat in &mut ready {
            let cid = s(&seat["conv_id"]);
            done.assign.push((s(&seat["sub_plan"]["id"]), cid));
            seat["status"] = json!("assigned");
            if let Some(row) = seat.as_object_mut() {
                row.shift_remove("error");
            }
            done.started.push(s(&seat["name"]));
        }
        let (owned, rec) = (root.to_string(), record.clone());
        tokio::task::spawn_blocking(move || write_record(&owned, &rec)).await.map_err(|e| e.to_string())??;
    }
    Ok(done)
}

/// `on_plan_saved`: wake every waiting seat or group of `plan`'s swarms that is now ready
/// (explicit `start_after` satisfied and `has_startable_step` true). Err stops at the first
/// failed invite, the record unsaved (what waits keeps waiting).
pub async fn on_plan_saved(api: &Api, root: &str, plan: &Value, done_ids: &HashSet<String>) -> Result<Seated, String> {
    let mut keys = Vec::new();
    for k in [s(&plan["id"]), s(&plan["chat_id"])] {
        if !k.is_empty() && !keys.contains(&k) {
            keys.push(k);
        }
    }
    if keys.is_empty() {
        return Ok(Seated::default());
    }
    Box::pin(wake_waiting(api, root, &keys, Some(plan), done_ids)).await
}

/// `on_step_completed`: seat the groups and seats of `plan_id`'s swarms that wait on
/// `step_id`: invite and hand each its sub plan. Kept compatible for direct callers/tests.
pub async fn on_step_completed(api: &Api, root: &str, plan_id: &str, step_id: &str) -> Result<Seated, String> {
    let keys = vec![plan_id.to_string()];
    let done_ids = HashSet::from([step_id.to_string()]);
    wake_waiting(api, root, &keys, None, &done_ids).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_chats_are_titled_by_their_work_and_teams_by_a_short_goal() {
        assert_eq!(chat_title(&json!({"name": "Verse lead", "sub_plan": {"title": "Verse: combat"}})), "Verse: combat");
        assert_eq!(chat_title(&json!({"name": "Tester", "sub_plan": {"title": " "}})), "Tester");
        let long = short_name("Remove every hardcoded Epic toolset name from the UEFN plugin's skill files (repo C:/x). Then more.");
        assert!(long.starts_with("Remove every") && long.ends_with('…') && long.chars().count() <= 61);
        assert_eq!(short_name("Shop island\nall the details"), "Shop island");
        assert_eq!(short_name("  "), "Swarm");
    }

    fn plan() -> Value {
        json!({"nodes": [
            {"id": "s", "content": "Shop", "body_markdown": "**Files:** `Content/Verse/Shop/**`, `shop.verse`\nHands over: `Content/Verse/Shop/api.verse` → Docs\nStart after: `a`", "children": [{"id": "s1", "content": "One", "children": []}]},
            {"id": "g", "content": "Art", "body_markdown": "Muted: no", "children": [
                {"id": "m", "content": "Meshes", "planned_assignee": "3d-modeler", "children": [{"id": "m1", "content": "Rock", "children": []}]},
                {"id": "loose", "content": "Loose", "children": []},
            ]},
            {"id": "top", "content": "Top step", "children": []},
        ]})
    }

    #[test]
    fn a_plan_reads_as_seats_and_groups() {
        let tree = seats_from_plan(&plan());
        assert_eq!(tree.len(), 2);
        let shop = &tree[0];
        // A folder and a .verse file: mixed, so Developer.
        assert_eq!((s(&shop["profile"]), s(&shop["start_after"])), ("developer".to_string(), "a".to_string()));
        assert_eq!(shop["paths"], json!(["Content/Verse/Shop/**", "shop.verse"]));
        assert_eq!(shop["handover"], json!({"paths": ["Content/Verse/Shop/api.verse"], "to": "Docs"}));
        assert_eq!(shop["sub_plan"]["total"], 1);
        let art = &tree[1];
        assert_eq!((s(&art["group"]), art["muted"].clone(), s(&art["seats"][0]["profile"])), ("Art".to_string(), json!(false), "3d-modeler".to_string()));
        assert_eq!(split_handover("`a to b` to Docs"), Some(("`a to b`".into(), "Docs".into())));
        assert_eq!(split_handover("x -> y to z"), Some(("x".into(), "y to z".into())));
        assert_eq!(profile_for_files(&[]), "developer");
        assert_eq!(ext("Content/.hidden"), "");
    }

    #[test]
    fn validation_names_every_reason_before_anything_is_made() {
        let env = Env::new(["C:/Isle".to_string()], "");
        let mut tree = seats_from_plan(&plan());
        assert_eq!(validate(&mut tree, &env, "C:/Isle"), Vec::<String>::new());
        tree[0]["paths"] = json!(["C:/Isle/Content/A", "D:/Else/x", "../up"]);
        tree[1]["seats"][0]["sub_plan"]["steps"][0]["id"] = json!("s1");
        let errors = validate(&mut tree, &env, "C:/Isle");
        assert_eq!(errors, [
            "seat 1: lane outside project",
            "seat 1: lane pattern must not contain '..': '../up' (../up)",
            "seat 2: step s1 is already Shop's",
        ]);
        tree[1]["seats"][0]["name"] = json!("Shop");
        assert!(validate(&mut tree, &env, "C:/Isle").contains(&"seat 2: two seats called 'Shop'".to_string()));
        assert_eq!(tree[0]["paths"], json!(["Content/A/**"]));
        assert!(walk_seats(&tree).len() == 2 && walk_groups(&tree).len() == 1);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_record_is_written_and_read_back() {
        let root = std::env::temp_dir().join(format!("ducky-swarm-{}", crate::api::uuid4()));
        let root = root.to_string_lossy().to_string();
        let record = json!({"id": "x", "dir": ".ducky/swarms/x", "plan_id": "p", "handovers": [{"from_section": "s", "to_section": "t", "paths": ["a"]}], "waiting": []});
        write_record(&root, &record).unwrap();
        let back = read_records(&root);
        assert_eq!(back, vec![record]);
        assert_eq!(handovers(&back, "s").len(), 1);
        assert!(read_records("").is_empty());
        let text = std::fs::read_to_string(Path::new(&root).join(".ducky/swarms/x/swarm.json")).unwrap();
        assert!(text.starts_with("{\n \"id\": \"x\""), "{text}");
    }

    #[test]
    fn has_startable_step_and_section_blockers_cover_all_edge_cases() {
        let plan = json!({"nodes": [
            {"id": "done0", "content": "Done", "status": "completed", "children": []},
            {"id": "canc0", "content": "Cancelled", "status": "cancelled", "children": []},
            {"id": "sec_a", "content": "A", "children": [{"id": "a1", "content": "A1", "status": "pending", "children": []}]},
            {"id": "sec_chain", "content": "Chain", "children": [
                {"id": "b2", "content": "B2", "status": "pending", "after": ["b1"], "children": []},
                {"id": "b1", "content": "B1", "status": "pending", "after": ["a1"], "children": []},
            ]},
            {"id": "sec_partial", "content": "Partial", "children": [
                {"id": "c1", "content": "C1", "status": "pending", "after": ["a1"], "children": []},
                {"id": "c2", "content": "C2", "status": "pending", "children": []},
            ]},
            {"id": "sec_done_dep", "content": "DoneDep", "children": [
                {"id": "d1", "content": "D1", "status": "pending", "after": ["done0", "canc0"], "children": []},
            ]},
            {"id": "grp_held", "content": "Held Group", "after": ["a1"], "children": [
                {"id": "sec_in_grp", "content": "InGrp", "children": [{"id": "g1", "content": "G1", "status": "pending", "children": []}]},
            ]},
            {"id": "sec_held", "content": "Held Sec", "after": ["sec_a"], "children": [
                {"id": "h1", "content": "H1", "status": "pending", "children": []},
            ]},
            {"id": "sec_finished", "content": "Finished", "children": [
                {"id": "f1", "content": "F1", "status": "completed", "children": []},
            ]},
        ]});
        assert!(has_startable_step(&plan, "missing") && section_blockers(&plan, "missing").is_empty());
        assert!(has_startable_step(&plan, "sec_finished") && section_blockers(&plan, "sec_finished").is_empty());
        assert!(has_startable_step(&plan, "sec_a") && section_blockers(&plan, "sec_a").is_empty());
        assert!(!has_startable_step(&plan, "sec_chain"));
        let chain_blockers = section_blockers(&plan, "sec_chain");
        assert_eq!(chain_blockers, ["b1", "a1"]);
        assert_eq!(primary_blocker(Some(&plan), "sec_chain", "", &chain_blockers), "a1", "prefers external blocker over internal step");
        assert!(has_startable_step(&plan, "sec_partial") && section_blockers(&plan, "sec_partial") == ["a1"]);
        assert!(has_startable_step(&plan, "sec_done_dep") && section_blockers(&plan, "sec_done_dep").is_empty());
        assert!(!has_startable_step(&plan, "sec_in_grp") && section_blockers(&plan, "sec_in_grp") == ["a1"]);
        assert!(!has_startable_step(&plan, "sec_held") && section_blockers(&plan, "sec_held") == ["sec_a"]);
    }

    #[test]
    fn waiting_entry_due_and_waiting_section_ids_handle_plan_and_legacy_entries() {
        let mut plan = json!({"id": "p1", "chat_id": "lead", "nodes": [
            {"id": "sec_a", "content": "A", "children": [
                {"id": "a1", "content": "A1", "status": "pending", "children": []},
                {"id": "a2", "content": "A2", "status": "pending", "children": []},
            ]},
            {"id": "sec_b", "content": "B", "children": [
                {"id": "b1", "content": "B1", "status": "pending", "after": ["a1"], "children": []},
            ]},
            {"id": "sec_both", "content": "Both", "children": [
                {"id": "x1", "content": "X1", "status": "pending", "after": ["a2"], "children": []},
            ]},
        ]});
        let entry_b = json!({"after": "a1", "after_all": ["a1"], "section_id": "sec_b", "group_id": "g1", "seat": {"name": "B", "sub_plan": {"id": "sec_b"}}});
        let entry_both = json!({"after": "P0", "after_all": ["P0", "a2"], "section_id": "sec_both", "group_id": "g1", "seat": {"name": "Both", "start_after": "P0", "sub_plan": {"id": "sec_both"}}});
        let legacy = json!({"after": "P0", "group_id": "g1", "seat": {"name": "Legacy", "sub_plan": {"id": "sec_leg"}}});
        let grp = json!({"after": "P0", "parent_folder": "f1", "group": {"group": "Engine", "id": "eng", "start_after": "P0", "seats": [{"name": "E1", "sub_plan": {"id": "sec_e1"}}], "groups": []}});

        let empty = HashSet::new();
        assert!(!is_waiting_entry_due(&entry_b, Some(&plan), &empty));
        assert!(!is_waiting_entry_due(&entry_both, Some(&plan), &HashSet::from(["P0".to_string()])), "explicit P0 done, but a2 still blocks");
        assert!(!is_waiting_entry_due(&legacy, Some(&plan), &empty));
        assert!(is_waiting_entry_due(&legacy, Some(&plan), &HashSet::from(["P0".to_string()])));
        assert!(is_waiting_entry_due(&grp, Some(&plan), &HashSet::from(["P0".to_string()])));

        // Cancelling a1 wakes sec_b!
        plan["nodes"][0]["children"][0]["status"] = json!("cancelled");
        assert!(is_waiting_entry_due(&entry_b, Some(&plan), &HashSet::from(["a1".to_string()])));

        // Completing a2 + P0 satisfies both explicit and plan `after`!
        plan["nodes"][0]["children"][1]["status"] = json!("completed");
        assert!(is_waiting_entry_due(&entry_both, Some(&plan), &HashSet::from(["P0".to_string()])));

        // Adding an unblocked step wakes a still-after-blocked section even with empty done_ids!
        plan["nodes"][0]["children"][0]["status"] = json!("pending");
        assert!(!is_waiting_entry_due(&entry_b, Some(&plan), &empty));
        plan["nodes"][1]["children"].as_array_mut().unwrap().push(json!({"id": "b2", "content": "B2", "status": "pending", "children": []}));
        assert!(is_waiting_entry_due(&entry_b, Some(&plan), &empty));

        let records = vec![
            json!({"plan_id": "p1", "waiting": [entry_b, grp]}),
            json!({"plan_id": "other", "waiting": [{"section_id": "ignored"}]}),
        ];
        let ids = waiting_section_ids(&records, &["p1".into(), "lead".into()]);
        assert_eq!(ids, HashSet::from(["sec_b".into(), "eng".into(), "sec_e1".into()]));
    }
}
