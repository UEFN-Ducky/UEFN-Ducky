//! `ducky_swarm_create` (`tools/panel/ducky_swarm.py`, `swarm_build.py`, `swarm_preview.py`):
//! a swarm from a goal and its jobs (the questions, then the preview [`swarm_preview`] builds,
//! then a plan-first build: sub plans and steps, then seats), or the lead's own plan seated as
//! it is (`from_plan`: its preview card, the card's edits on the plan itself, the Files
//! overlaps and the schedule problems a build refuses, [`schedule::review`]). Every build is
//! all seats or none (a failed create archives what it made), and the reply is one an agent
//! can read.
//!
//! [`schedule::review`]: super::schedule::review
//!
//! [`swarm_preview`]: super::swarm_preview
//!
//! The build goes over the team and plan tools, as Python's over `_loads(tool(...))`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};

use regex::{NoExpand, Regex};
use serde_json::{json, Map, Value};

use super::{edit_agent, seat_accounts, seats, small_plan};
use super::swarm::{self, walk_groups, walk_seats};
use super::swarm_preview::{build_preview, parse_agents, price_estimate, questions_for, steps_of, Agents, Answers, DETAILS, DONE_LINE, SUGGESTED_DETAIL, SUGGESTED_MAX_AGENTS, SUGGESTED_PER_GROUP};
use super::swarm_routing::{route, OPUS, SONNET};
use super::tools::{app, caller, field, project_root, resolve_ducky_profile, save_doc, Out};
use crate::agent::plans::store::load_plan;
use crate::agent::plans::team::chat;
use crate::agent::plans::tree::{at_mut, flatten, has_open_steps, held_by, id, index_path, nodes_of, path_to};
use crate::agent::turn::agents;
use crate::agent::turn::keeper::full_body;
use crate::api::Api;
use crate::files::lanes::{self, Env};
use crate::store::pyjson::{dumps_ascii, pystr, repr, truthy};
use crate::tools::core::arg_bool;

const REPLY_MAX_CHARS: usize = 8_000;
const MAX_OVERLAPS_SHOWN: usize = 30;
const ARCHIVE: &str = "archive";
/// The preview's `next` on a small login ([`small_plan`]), which also has a `limit_note`.
const LIMIT_NEXT: &str = " Tell the person `limit_note` in your own words first, and offer to do the work alone in this chat instead of a team.";
/// What a lead does with a plan preview's `schedule` before it builds: the strategy of the
/// hand-made review in [`super::schedule`], said once where every swarm's lead reads it.
const SCHEDULE_NEXT: &str = " Before you build, read `schedule` and cut the waiting it shows: keep every task; one owner per file, \
sections split by file ownership and interface (a first \"Split:\" step publishes what the others build against, a \"Hand-off:\" step in \
the owner's section connects it); more seats starting at once and a shorter longest chain mean less idle time; every test run in \
one last phase whose `after` names every build section, on one revision; shipping stays with the person. Change the plan, preview \
again, and tell the person the two numbers.";
const PLAN_EDIT_SHAPES: &str = "{seat, profile?, paths?, model?, thinking?, account?} (seat = section title or id), {seat, rename_step|drop_step, to?}, \
{seat, to_group}, {rename, to}, {mute|unmute: group}";

/// `str(x or "")`.
fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

fn list(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

/// One tool as `_loads` reads it: its JSON, Err with its error when it raised or said ok=false.
async fn call(name: &str, args: Value, who: &Value) -> Out {
    let Some(called) = crate::tools::run(name, &args, who) else { return Err(format!("{name} is not a Rust tool")) };
    let res = called.await;
    let text = pystr(&res["content"][0]["text"]);
    if truthy(&res["isError"]) {
        let prefix = format!("Error executing tool {name}: ");
        return Err(text.strip_prefix(&prefix).unwrap_or(&text).to_string());
    }
    let data: Value = serde_json::from_str(&text).map_err(|_| text.clone())?;
    if data.get("ok") == Some(&json!(false)) {
        return Err(s(&data["error"]));
    }
    Ok(data)
}

// --------------------------------------------------------------------------- Files lines

static FILES_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*\**files\**\s*:\**\s*(.+)$").expect("files"));
static PARENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^)]*\)").expect("parens"));
static TICKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]+)`").expect("ticks"));
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r",|;|\band\b").expect("separators"));
static PATH_LIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[/\\*]|\.[A-Za-z][A-Za-z0-9]{0,4}$").expect("path like"));
static ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[A-Za-z]:)?/").expect("absolute"));
static HANDS_OVER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*\**hands over\**\s*:\**\s*(.+?)\s*(?:→|->)\s*(.+?)\s*$").expect("hands over"));
static REPO_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*(?:[-*]\s*)?(?:\*\*)?Repo(?:\*\*)?\s*:(?:\*\*)?\s*(.+)$").expect("repo"));
static NOT_SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("slug"));

/// `files_in`: the paths on a body's Files line, its backticked names (notes in parentheses
/// skipped), else its comma-separated words.
pub(super) fn files_in(body: &str) -> Vec<String> {
    let Some(found) = FILES_LINE.captures(body) else { return Vec::new() };
    let text = PARENS.replace_all(&found[1], "").to_string();
    let ticks: Vec<String> = TICKS.captures_iter(&text).map(|c| c[1].trim().to_string()).collect();
    let items = if ticks.is_empty() { SEPARATORS.split(&text).map(|p| p.trim_matches([' ', '.']).to_string()).collect() } else { ticks };
    items.into_iter().filter(|p| !p.is_empty()).collect()
}

fn norm(path: &str) -> String {
    let p = path.trim().trim_matches('`').replace('\\', "/");
    p.strip_prefix("./").map(str::to_string).unwrap_or(p)
}

/// `resolve_path`: a short path made the one repo path ending with it; several or none keep
/// it as written, with a warning. Full paths, and all of them with no repo list, stay.
fn resolve_path(path: &str, repo_files: Option<&[String]>) -> (String, String) {
    let p = norm(path);
    let Some(files) = repo_files else { return (p, String::new()) };
    if p.is_empty() || ABSOLUTE.is_match(&p) {
        return (p, String::new());
    }
    let mut literal = match p.find('*') {
        Some(at) if !p[..at].ends_with('/') => p[..at].rfind('/').map(|i| p[..=i].to_string()).unwrap_or_default(),
        Some(at) => p[..at].to_string(),
        None => p.clone(),
    };
    literal = literal.trim_end_matches('/').to_string();
    if literal.is_empty() {
        return (p, String::new());
    }
    let rest = p[literal.len()..].to_string();
    let under = format!("{literal}/");
    if files.iter().any(|f| *f == literal || f.starts_with(&under)) {
        return (p, String::new());
    }
    let (tail, inner) = (format!("/{literal}"), format!("/{literal}/"));
    let mut found = BTreeSet::new();
    for f in files {
        if f.ends_with(&tail) {
            found.insert(f.clone());
        }
        let mut from = 0;
        while let Some(i) = f[from..].find(&inner) {
            let at = from + i;
            found.insert(f[..at + 1 + literal.len()].to_string());
            from = at + 1;
        }
    }
    if found.len() == 1 {
        return (format!("{}{rest}", found.into_iter().next().unwrap_or_default()), String::new());
    }
    let why = if found.is_empty() { "no repo file ends with it".to_string() } else { format!("{} repo paths end with it", found.len()) };
    let warning = format!("{p}: {why}; kept as written");
    (p, warning)
}

/// `section_files`: the section's Files line, then its steps', in order, once each.
fn section_files(body: &str, step_bodies: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for text in std::iter::once(body).chain(step_bodies.iter().map(String::as_str)) {
        for raw in files_in(text) {
            let p = norm(&raw);
            if !p.is_empty() && PATH_LIKE.is_match(&p) && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

// --------------------------------------------------------------------------- the plan's seats

fn kids(n: &Value) -> Vec<&Value> {
    n["children"].as_array().into_iter().flatten().filter(|c| c.is_object()).collect()
}

fn leaf_ids(n: &Value) -> Vec<String> {
    let k = kids(n);
    if k.is_empty() { vec![s(&n["id"])] } else { k.into_iter().flat_map(leaf_ids).collect() }
}

fn ids(raw: &Value) -> Vec<String> {
    raw.as_array().into_iter().flatten().map(pystr).filter(|a| !a.trim().is_empty()).collect()
}

/// `plan_seats`: the graph seats of a real plan and {section id: its step ids}; a group
/// section's `after` holds for every seat inside it.
fn plan_seats(plan: &Value) -> (Vec<Value>, HashMap<String, Vec<String>>) {
    fn walk(nodes: &[&Value], inherited: &[String], seats: &mut Vec<Value>, expand: &mut HashMap<String, Vec<String>>) {
        for n in nodes {
            let children = kids(n);
            if children.is_empty() {
                continue;
            }
            let nid = s(&n["id"]);
            expand.insert(nid.clone(), leaf_ids(n));
            let after: Vec<String> = inherited.iter().cloned().chain(ids(&n["after"])).collect();
            if children.iter().any(|k| !kids(k).is_empty()) {
                walk(&children, &after, seats, expand);
                continue;
            }
            let body = s(&n["body_markdown"]);
            let name = Some(s(&n["content"])).filter(|c| !c.is_empty()).unwrap_or_else(|| nid.clone());
            let steps: Vec<Value> = children.iter().map(|k| json!({"id": s(&k["id"]), "content": s(&k["content"]), "body": s(&k["body_markdown"]), "after": ids(&k["after"])})).collect();
            seats.push(json!({"name": name, "id": nid, "lane": files_in(&body), "body": body, "after": after, "steps": steps}));
        }
    }
    let (mut seats, mut expand) = (Vec::new(), HashMap::new());
    let top: Vec<&Value> = plan["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).collect();
    walk(&top, &[], &mut seats, &mut expand);
    (seats, expand)
}

/// `seat_lanes`: each plan seat's `section_files`, resolved against the repo's files.
fn seat_lanes(plan: &Value, repo_files: Option<&[String]>) -> Vec<Value> {
    plan_seats(plan)
        .0
        .iter()
        .map(|seat| {
            let bodies: Vec<String> = list(&seat["steps"]).iter().map(|st| s(&st["body"])).collect();
            let (mut lane, mut warnings) = (Vec::<String>::new(), Vec::<String>::new());
            for p in section_files(&s(&seat["body"]), &bodies) {
                let (q, w) = resolve_path(&p, repo_files);
                if !lane.contains(&q) {
                    lane.push(q);
                }
                if !w.is_empty() {
                    warnings.push(w);
                }
            }
            json!({"name": seat["name"], "id": seat["id"], "lane": lane, "warnings": warnings})
        })
        .collect()
}

/// `step_deps`: {step id: the step ids it waits for}, from step and seat `after` refs.
pub(super) fn step_deps(seats: &[Value], expand: &HashMap<String, Vec<String>>) -> HashMap<String, Vec<String>> {
    let mut refs = expand.clone();
    for seat in seats {
        let own: Vec<String> = list(&seat["steps"]).iter().map(|st| s(&st["id"])).collect();
        refs.insert(s(&seat["id"]), own.clone());
        refs.extend(own.into_iter().map(|i| (i.clone(), vec![i])));
    }
    let mut deps = HashMap::new();
    for seat in seats {
        let steps = list(&seat["steps"]);
        let own: HashSet<String> = steps.iter().map(|st| s(&st["id"])).collect();
        let seat_wide: Vec<String> = ids(&seat["after"]).iter().flat_map(|r| refs.get(r).cloned().unwrap_or_default()).filter(|d| !own.contains(d)).collect();
        for st in &steps {
            let me = s(&st["id"]);
            let mine = ids(&st["after"]).iter().flat_map(|r| refs.get(r).cloned().unwrap_or_default()).filter(|d| *d != me).collect::<Vec<_>>();
            let mut seen = HashSet::new();
            let all: Vec<String> = seat_wide.iter().cloned().chain(mine).filter(|d| seen.insert(d.clone())).collect();
            deps.insert(me, all);
        }
    }
    deps
}

/// `_ancestors`: {step id: every step it waits for, directly or through others}.
fn ancestors(deps: &HashMap<String, Vec<String>>) -> HashMap<String, HashSet<String>> {
    fn up(sid: &str, seen: &HashSet<String>, deps: &HashMap<String, Vec<String>>, memo: &mut HashMap<String, HashSet<String>>) -> HashSet<String> {
        if let Some(known) = memo.get(sid) {
            return known.clone();
        }
        let mut got = HashSet::new();
        for d in deps.get(sid).into_iter().flatten().filter(|d| !seen.contains(*d)) {
            let mut further = seen.clone();
            further.insert(d.clone());
            got.insert(d.clone());
            got.extend(up(d, &further, deps, memo));
        }
        memo.insert(sid.to_string(), got.clone());
        got
    }
    let mut memo = HashMap::new();
    deps.keys().map(|sid| (sid.clone(), up(sid, &HashSet::from([sid.clone()]), deps, &mut memo))).collect()
}

/// `_covers`: a lane or Files entry names `path`: the same, a glob over it, or its file name.
fn covers(env: &Env, pattern: &str, path: &str) -> bool {
    pattern == path || lanes::matches(env, pattern, path) || path.ends_with(&format!("/{pattern}")) || pattern.ends_with(&format!("/{path}"))
}

/// `_shared_files` with no repo list: the narrower of each two overlapping entries.
fn shared_files(env: &Env, a: &[String], b: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in a {
        for q in b {
            let hit = if covers(env, p, q) { q } else if covers(env, q, p) { p } else { continue };
            if !out.contains(hit) {
                out.push(hit.clone());
            }
        }
    }
    out
}

/// `_handed_over`: `giver` declares `Hands over: <paths> → <taker>` for `file`, and every
/// taker step waits for the giver's last step.
fn handed_over(env: &Env, giver: &Value, taker: &Value, file: &str, anc: &HashMap<String, HashSet<String>>) -> bool {
    let (given, taken) = (list(&giver["steps"]), list(&taker["steps"]));
    let Some(last) = given.last().map(|st| s(&st["id"])) else { return false };
    if taken.is_empty() || !taken.iter().all(|st| anc.get(&s(&st["id"])).is_some_and(|a| a.contains(&last))) {
        return false;
    }
    let body = s(&giver["body"]);
    HANDS_OVER.captures_iter(&body).any(|c| {
        let to = c[2].trim_matches([' ', '`', '*', '.']);
        (to == s(&taker["name"]) || to == s(&taker["id"])) && files_in(&format!("Files: {}", &c[1])).iter().any(|p| covers(env, p, file))
    })
}

/// `plan_overlaps`: [{a, b, path}] for each path two sections' lanes both hold, unless it is
/// a declared hand-over.
fn plan_overlaps(env: &Env, plan: &Value, repo_files: Option<&[String]>) -> Vec<Value> {
    let (mut seats, expand) = plan_seats(plan);
    let resolved: HashMap<String, Value> = seat_lanes(plan, repo_files).into_iter().map(|x| (s(&x["id"]), x["lane"].clone())).collect();
    for seat in &mut seats {
        if let Some(lane) = resolved.get(&s(&seat["id"])) {
            seat["lane"] = lane.clone();
        }
    }
    let anc = ancestors(&step_deps(&seats, &expand));
    let mut out = Vec::new();
    for (i, a) in seats.iter().enumerate() {
        for b in &seats[i + 1..] {
            let lane = |x: &Value| list(&x["lane"]).iter().map(pystr).collect::<Vec<_>>();
            for f in shared_files(env, &lane(a), &lane(b)) {
                if !(handed_over(env, a, b, &f, &anc) || handed_over(env, b, a, &f, &anc)) {
                    out.push(json!({"a": a["name"], "b": b["name"], "path": f}));
                }
            }
        }
    }
    out
}

/// `plan_repo`: the repo a plan's relative Files mean, its `Repo:` line inside one of the
/// person's projects; "" when it names none.
fn plan_repo(plan: &Value, roots: &[String]) -> String {
    let mut texts: Vec<String> = ["overview", "body_markdown", "description"].iter().map(|k| s(&plan[*k])).collect();
    fn walk(nodes: &Value, out: &mut Vec<String>) {
        for n in nodes.as_array().into_iter().flatten().filter(|n| n.is_object()) {
            out.push(s(&n["body_markdown"]));
            walk(&n["children"], out);
        }
    }
    walk(&plan["nodes"], &mut texts);
    let mut known: Vec<String> = roots.iter().filter(|r| !r.is_empty()).map(|r| r.replace('\\', "/").trim_end_matches('/').to_string()).collect();
    known.sort_by_key(|r| std::cmp::Reverse(r.len()));
    for text in &texts {
        for found in REPO_LINE.captures_iter(text) {
            let line = &found[1];
            for raw in TICKS.captures_iter(line).map(|c| c[1].to_string()).chain([line.to_string()]) {
                let p = raw.trim().trim_matches(['`', '*', '.', ' ']).replace('\\', "/").trim_end_matches('/').to_string();
                if p.is_empty() {
                    continue;
                }
                let low = p.to_lowercase();
                if let Some(r) = known.iter().find(|r| low == r.to_lowercase() || low.starts_with(&format!("{}/", r.to_lowercase()))) {
                    return format!("{r}{}", &p[r.len()..]);
                }
            }
        }
    }
    String::new()
}

/// Where [`ls_files_argv`] puts the `-C` repo: a PC path the VM box maps to its own.
const ROOT_AT: usize = 1;

fn ls_files_argv(repo: &str) -> Vec<String> {
    vec!["-C".to_string(), repo.to_string(), "ls-files".to_string()]
}

/// `repo_file_list`: the repo's `git ls-files`; None when it is no git checkout.
async fn repo_file_list(repo: &str) -> Option<Vec<String>> {
    if repo.is_empty() || !tokio::fs::metadata(repo).await.is_ok_and(|m| m.is_dir()) {
        return None;
    }
    // Inside the walls (its box for a VM sandbox) when the repo is a sandbox folder; refused
    // there without walls.
    let (argv, at) = (ls_files_argv(repo), std::path::PathBuf::from(repo));
    let mut command = tokio::task::spawn_blocking(move || crate::sandbox::walls::git_command::tokio_command("git", &argv, &at, &[ROOT_AT])).await.ok()?.ok()?;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(std::time::Duration::from_secs(30), command.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// `worktree_lanes`: seats that work in their own sandbox worktree, an unrestricted lane and
/// `files_hint` = their sections' resolved Files. The path warnings, each named by its seat.
fn worktree_lanes(tree: &mut [Value], plan: &Value, repo_files: Option<&[String]>) -> Vec<String> {
    let by_id: HashMap<String, Value> = seat_lanes(plan, repo_files).into_iter().map(|x| (s(&x["id"]), x)).collect();
    let mut warnings = Vec::new();
    swarm::walk_seats_mut(tree, &mut |seat| {
        let Some(hit) = by_id.get(&s(&seat["sub_plan"]["id"])) else { return };
        seat["files_hint"] = hit["lane"].clone();
        seat["paths"] = json!([]);
        warnings.extend(list(&hit["warnings"]).iter().map(|w| format!("{}: {}", s(&seat["name"]), pystr(w))));
    });
    warnings
}

// --------------------------------------------------------------------------- the schedule

/// The schedule review of `plan` as it would be seated ([`super::schedule::review`]), its
/// `Start after:` lines included.
fn plan_schedule(plan: &Value) -> Value {
    let mut plan = plan.clone();
    let tree = swarm::seats_from_plan(&plan);
    for (nid, after) in missing_after(&plan, &tree, &section_ids(&tree)) {
        if let Some(path) = index_path(nodes_of(&plan), &nid) {
            if let Some(node) = plan["nodes"].as_array_mut().and_then(|nodes| at_mut(nodes, &path)) {
                node["after"] = json!(after);
            }
        }
    }
    let (graph, expand) = plan_seats(&plan);
    super::schedule::review(&plan, &graph, &step_deps(&graph, &expand))
}

/// Each seat's section by the seat's name.
fn section_ids(tree: &[Value]) -> HashMap<String, String> {
    walk_seats(tree).iter().map(|x| (s(&x["name"]), s(&x["sub_plan"]["id"]))).collect()
}

/// The `after` links the plan of a new team still lacks, each node's whole list: a seat's or its
/// group's `start_after`, and what a preview only drew (`Name#2`, `Name`). `ids`: those names'
/// nodes in the plan. One way to wait, so the keeper starts whoever waited; a drawn link whose
/// step an edit took away is left out, a wrong `start_after` stays for the plan to refuse.
fn missing_after(plan: &Value, tree: &[Value], ids: &HashMap<String, String>) -> Vec<(String, Vec<String>)> {
    fn wanted(nodes: &[Value], above: &[String], known: &dyn Fn(&Value) -> Vec<String>, ids: &HashMap<String, String>, out: &mut Vec<(String, Vec<String>)>) {
        for node in nodes {
            let mut waits = above.to_vec();
            let own = s(&node["start_after"]).trim().to_string();
            if !own.is_empty() {
                waits.push(ids.get(&own).cloned().unwrap_or(own));
            }
            if node.get("group").is_some() {
                wanted(&list(&node["seats"]), &waits, known, ids, out);
                wanted(&list(&node["groups"]), &waits, known, ids, out);
                continue;
            }
            let sub_plan = &node["sub_plan"];
            waits.extend(known(&sub_plan["after"]));
            out.push((s(&sub_plan["id"]), waits));
            for (i, step) in list(&sub_plan["steps"]).iter().enumerate() {
                if let Some(nid) = ids.get(&format!("{}#{}", s(&node["name"]), i + 1)) {
                    out.push((nid.clone(), known(&step["after"])));
                }
            }
        }
    }
    let nodes: HashMap<String, &Value> = flatten(nodes_of(plan)).into_iter().map(|n| (id(n), n)).collect();
    let known = |after: &Value| -> Vec<String> {
        list(after).iter().map(pystr).map(|sid| ids.get(&sid).cloned().unwrap_or(sid)).filter(|sid| nodes.contains_key(sid)).collect()
    };
    let mut rows = Vec::new();
    wanted(tree, &[], &known, ids, &mut rows);
    rows.into_iter()
        .filter_map(|(nid, waits)| {
            let mut after: Vec<String> = list(&nodes.get(&nid)?["after"]).iter().map(pystr).collect();
            let had = after.len();
            for sid in waits {
                if sid != nid && !after.contains(&sid) {
                    after.push(sid);
                }
            }
            (after.len() > had).then_some((nid, after))
        })
        .collect()
}

/// What a refused build or launch says: the review's problems in one line; None when the
/// plan can run. `again`: what to do once the plan is fixed ("confirm", "launch").
fn schedule_error(schedule: &Value, again: &str) -> Option<String> {
    let problems: Vec<String> = list(&schedule["problems"]).iter().map(pystr).collect();
    (!problems.is_empty()).then(|| format!("The plan's schedule can't run yet: {} Fix the plan, then {again} again.", problems.join(" ")))
}

// --------------------------------------------------------------------------- the card

/// `tree` with only the seats `keep` wants, and no group left without one.
fn keep_seats(tree: Vec<Value>, keep: &dyn Fn(&Value) -> bool) -> Vec<Value> {
    let mut out = Vec::new();
    for mut n in tree {
        if n.get("group").is_some() {
            n["seats"] = json!(keep_seats(list(&n["seats"]), keep));
            n["groups"] = json!(keep_seats(list(&n["groups"]), keep));
            if truthy(&n["seats"]) || truthy(&n["groups"]) {
                out.push(n);
            }
        } else if keep(&n) {
            out.push(n);
        }
    }
    out
}

/// The plan's seats with work left: a finished or cancelled section needs no chat.
fn open_seats(plan: &Value) -> Vec<Value> {
    keep_seats(swarm::seats_from_plan(plan), &|seat| has_open_steps(plan, &s(&seat["sub_plan"]["id"])))
}

/// The sections of `seats` that have their chat or group: assigned by hand, or by a build
/// before. An archived owner works nothing, so its section is free.
async fn taken(api: &Api, seats: &[&Value]) -> HashSet<String> {
    let mut out = HashSet::new();
    for seat in seats {
        if chat(api, &s(&seat["assignee"])).await.is_some_and(|owner| field(&owner, "folder_id") != ARCHIVE) {
            out.insert(s(&seat["sub_plan"]["id"]));
        }
    }
    out
}

/// `plan_preview`: the plan as it is, one seat per section of open steps, one group per section
/// of sections, nothing added.
fn plan_preview(plan: &Value) -> Value {
    let tree = open_seats(plan);
    let seats: Vec<Value> = walk_seats(&tree).into_iter().cloned().collect();
    let muted: Vec<Value> = walk_groups(&tree).into_iter().filter(|g| truthy(&g["muted"])).map(|g| g["group"].clone()).collect();
    let lanes: Map<String, Value> = seats.iter().map(|x| (s(&x["name"]), x["paths"].clone())).collect();
    let sections: Vec<Value> = seats.iter().map(|x| json!({"seat": x["name"], "id": x["sub_plan"]["id"], "title": x["sub_plan"]["title"], "steps": x["sub_plan"]["steps"]})).collect();
    let title = s(&plan["title"]);
    json!({
        "goal": Some(title.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Swarm".into()),
        "from_plan": true, "plan_id": s(&plan["id"]), "agents": seats.len(), "tree": tree, "muted": muted, "lanes": lanes,
        "plan": {"title": title, "sections": sections},
    })
}

/// `_flat_seats`: the card's seat list, each seat with its nearest group's name.
fn flat_seats(nodes: &[Value], group: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for node in nodes {
        if node.get("group").is_some() {
            let name = s(&node["group"]);
            out.extend(flat_seats(&list(&node["seats"]), &name));
            out.extend(flat_seats(&list(&node["groups"]), &name));
            continue;
        }
        let granted: Vec<Value> = node["permissions"].as_object().into_iter().flatten().filter(|(_, v)| truthy(v)).map(|(k, _)| json!(k)).collect();
        let lane = [&node["paths"], &node["files_hint"]].into_iter().find(|l| truthy(l)).cloned().unwrap_or(json!([]));
        let mut flags = if truthy(&lane) { Vec::new() } else { vec![json!("no_lane")] };
        flags.extend(granted);
        out.push(json!({"name": node["name"], "group": group, "profile": node["profile"], "model": node["model"], "lane": lane, "steps": node["sub_plan"]["total"], "flags": flags}));
    }
    out
}

/// `card`: the `ui: swarm_builder` fields for a preview.
pub(crate) fn card(status: &str, preview: &Value) -> Value {
    let mut public = preview.clone();
    if let Some(p) = public.as_object_mut() {
        p.shift_remove("jobs");
    }
    let seats = flat_seats(&list(&public["tree"]), "");
    json!({"ui": "swarm_builder", "status": status, "goal": preview["goal"], "preview": public, "seats": seats})
}

/// `PanelSwarmApi.seat_model`: the lead's own `agent:model` for a seat whose profile names
/// no model; "" when the profile has one (it wins) or the lead has none.
async fn seat_model(api: &Api, lead: &str, profile: &str) -> String {
    let favorite = resolve_ducky_profile(api, profile).await.ok().flatten().is_some_and(|p| list(&p["favorite_models"]).iter().any(|m| !s(m).trim().is_empty()));
    if favorite { String::new() } else { lead_model(api, lead).await }
}

/// `lead_model`: the lead's own `backend:model`, "" when it has none.
async fn lead_model(api: &Api, lead: &str) -> String {
    let Some(conv) = chat(api, lead).await else { return String::new() };
    let (model, agent) = (field(&conv, "model"), field(&conv, "coding_agent"));
    let backend = if !agent.is_empty() && agent != "ducky" { agent } else { field(&conv, "provider") };
    if model.is_empty() || backend.is_empty() { String::new() } else { format!("{backend}:{model}") }
}

// --------------------------------------------------------------------------- plan edits

fn is_plan_edit(e: &Map<String, Value>) -> bool {
    if e.contains_key("seat") {
        return ["rename_step", "drop_step", "model", "thinking", "account", "profile", "paths", "to_group"].iter().any(|k| e.contains_key(*k));
    }
    ["rename", "mute", "unmute"].iter().any(|k| e.contains_key(*k))
}

/// `_set_line`: `body` with its `Label: value` line replaced, or added at the end.
fn set_line(body: &str, label: &str, value: &str) -> String {
    let line = format!("{label}: {value}");
    let pat = Regex::new(&format!(r"(?im)^\s*(?:\*\*)?{}(?:\*\*)?\s*:(?:\*\*)?.*$", regex::escape(label))).expect("a label line");
    if pat.is_match(body) {
        return pat.replacen(body, 1, NoExpand(&line)).to_string();
    }
    format!("{}\n{line}", body.trim_end()).trim_start().to_string()
}

/// The plan edits a from-plan Change makes, through the plan tools.
struct PlanStore<'a> {
    who: &'a Value,
    lead: &'a str,
}

impl PlanStore<'_> {
    async fn update(&self, node_id: &str, fields: Value) -> Result<(), String> {
        let mut args = json!({"node_id": node_id, "chat_id": self.lead});
        if let (Some(a), Value::Object(f)) = (args.as_object_mut(), fields) {
            a.extend(f);
        }
        call("ducky_plan_update_node", args, self.who).await.map(drop)
    }

    async fn delete(&self, node_id: &str) -> Result<(), String> {
        call("ducky_plan_delete_node", json!({"node_id": node_id, "chat_id": self.lead}), self.who).await.map(drop)
    }

    async fn move_to(&self, node_id: &str, parent_id: &str, index: i64) -> Result<(), String> {
        call("ducky_plan_move_node", json!({"node_id": node_id, "parent_id": parent_id, "index": index, "chat_id": self.lead}), self.who).await.map(drop)
    }

    /// `swap_seat`: a new chat on `model` (with `thinking` and `account`) in the old member's group
    /// with the same lane, handed the section; the old id when its group can't be found.
    async fn swap_seat(&self, api: &Api, seat: &Value, old_id: &str, model: &str, thinking: &str, account: &str) -> Result<String, String> {
        let old = chat(api, old_id).await.unwrap_or_default();
        let group_id = field(&old, "parent_conv_id");
        if group_id.is_empty() {
            return Ok(old_id.to_string());
        }
        let lane = Some(seat["paths"].clone()).filter(truthy).unwrap_or(Value::Null);
        let name = Some(s(&old["title"])).filter(|t| !t.is_empty()).unwrap_or_else(|| s(&seat["name"]));
        let res = call("ducky_group_invite", json!({"group_id": group_id, "ducky": seat["profile"], "write_allowed": lane, "name": name, "model": model, "thinking": thinking, "account": account}), self.who).await?;
        let new = Some(s(&res["member"]["member_conv_id"])).filter(|n| !n.is_empty()).unwrap_or_else(|| old_id.to_string());
        if new != old_id {
            self.update(&s(&seat["sub_plan"]["id"]), json!({"assignee": new})).await?;
        }
        Ok(new)
    }
}

/// `retire_swapped_seat`: the swapped seat's old chat archived now (the person chose the
/// swap) and its terminals closed.
async fn retire_swapped_seat(api: &Arc<Api>, old: &str, new: &str) -> Result<(), String> {
    if old.is_empty() || old == new {
        return Ok(());
    }
    let ask: Map<String, Value> = [("conv_id".to_string(), json!(old)), ("folder_id".to_string(), json!(ARCHIVE))].into_iter().collect();
    crate::api::chats::move_conversation(Arc::clone(api), ask).await?;
    crate::terminals::manager::MANAGER.close_chat_terminals(api, &[old.to_string()], crate::terminals::session::now(), false).await;
    Ok(())
}

/// `apply_plan_edits`: the card's Change edits on the real plan. An edit of another shape is
/// refused before anything changes.
async fn apply_plan_edits(api: &Arc<Api>, store: &PlanStore<'_>, plan: &Value, edits: &[Value]) -> Result<(), String> {
    if let Some(bad) = edits.iter().find(|e| e.as_object().is_some_and(|e| !is_plan_edit(e))) {
        return Err(format!("Not a plan edit: {}. Accepted: {PLAN_EDIT_SHAPES}.", repr(bad)));
    }
    let preview = plan_preview(plan);
    let tree = list(&preview["tree"]);
    let seats: Vec<Value> = walk_seats(&tree).into_iter().cloned().collect();
    let groups: Vec<Value> = walk_groups(&tree).into_iter().cloned().collect();
    let names: Vec<String> = seats.iter().map(|x| s(&x["name"])).collect();
    let group_names: Vec<String> = groups.iter().map(|g| s(&g["group"])).collect();
    let mut bodies: HashMap<String, String> = HashMap::new();
    fn walk(nodes: &Value, bodies: &mut HashMap<String, String>) {
        for n in nodes.as_array().into_iter().flatten() {
            bodies.insert(s(&n["id"]), s(&n["body_markdown"]));
            walk(&n["children"], bodies);
        }
    }
    walk(&plan["nodes"], &mut bodies);
    let seat_of = |name: &Value| -> Result<&Value, String> {
        let key = s(name).trim().to_string();
        seats.iter().find(|x| s(&x["name"]) == key).or_else(|| seats.iter().find(|x| s(&x["sub_plan"]["id"]) == key)).ok_or_else(|| format!("No seat called {}; seats: {}", repr(name), names.join(", ")))
    };
    let group_of = |name: &str| groups.iter().find(|g| s(&g["group"]) == name);
    let no_group = |name: &Value| format!("No group called {}; groups: {}", repr(name), if group_names.is_empty() { "none".into() } else { group_names.join(", ") });
    for e in edits.iter().filter_map(Value::as_object) {
        let has = |k: &str| e.contains_key(k);
        let get = |k: &str| e.get(k).cloned().unwrap_or(Value::Null);
        if has("seat") && (has("profile") || has("paths") || has("thinking") || has("account")) {
            let seat = seat_of(&get("seat"))?;
            let sid = s(&seat["sub_plan"]["id"]);
            let profile = s(&get("profile")).trim().to_string();
            if !profile.is_empty() {
                let body = set_line(bodies.get(&sid).map_or("", String::as_str), "Ducky", &profile);
                bodies.insert(sid.clone(), body);
            }
            if has("paths") {
                let paths: Vec<String> = list(&get("paths")).iter().map(|p| pystr(p).trim().replace('\\', "/")).filter(|p| !p.is_empty()).collect();
                let shown: Vec<String> = paths.iter().map(|p| format!("`{p}`")).collect();
                let body = set_line(bodies.get(&sid).map_or("", String::as_str), "Files", &shown.join(", "));
                bodies.insert(sid.clone(), body);
            }
            let live = s(&seat["assignee"]).trim().to_string();
            // A live seat changes as it is (a new model below seats a new chat instead).
            if has("thinking") {
                let thinking = s(&get("thinking")).trim().to_string();
                if !live.is_empty() && !thinking.is_empty() && !truthy(&get("model")) {
                    call("ducky_edit_agent", json!({"conv_id": live, "thinking": thinking}), store.who).await?;
                }
                let body = set_line(bodies.get(&sid).map_or("", String::as_str), "Thinking", &thinking);
                bodies.insert(sid.clone(), body);
            }
            if has("account") {
                let account = s(&get("account")).trim().to_string();
                if !live.is_empty() && !truthy(&get("model")) {
                    call("ducky_set_account", json!({"conv_id": live, "account": account}), store.who).await?;
                }
                let body = set_line(bodies.get(&sid).map_or("", String::as_str), "Account", &account);
                bodies.insert(sid.clone(), body);
            }
            store.update(&sid, json!({"body_markdown": bodies[&sid]})).await?;
            if !truthy(&get("model")) {
                continue;
            }
        }
        if has("rename_step") || has("drop_step") {
            let seat = seat_of(&get("seat"))?;
            let key = [get("rename_step"), get("drop_step")].iter().map(s).find(|k| !k.is_empty()).unwrap_or_default().trim().to_string();
            let steps = list(&seat["sub_plan"]["steps"]);
            let Some(step) = steps.iter().find(|st| s(&st["id"]) == key || s(&st["content"]) == key) else {
                return Err(format!("{} has no step {}", s(&seat["name"]), repr(&json!(key))));
            };
            if has("drop_step") {
                store.delete(&s(&step["id"])).await?;
            } else {
                let to = Some(s(&get("to")).trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| s(&step["content"]));
                store.update(&s(&step["id"]), json!({"content": to})).await?;
            }
        } else if has("seat") && truthy(&get("model")) {
            let seat = seat_of(&get("seat"))?;
            let (sid, model) = (s(&seat["sub_plan"]["id"]), s(&get("model")).trim().to_string());
            let body = set_line(bodies.get(&sid).map_or("", String::as_str), "Model", &model);
            bodies.insert(sid.clone(), body);
            store.update(&sid, json!({"body_markdown": bodies[&sid]})).await?;
            let old = s(&seat["assignee"]).trim().to_string();
            if !old.is_empty() {
                // A live seat runs the old model: a new chat takes its section, the old one retires.
                let [thinking, account] = ["thinking", "account"].map(|name| s(&if has(name) { get(name) } else { seat[name].clone() }).trim().to_string());
                let new = store.swap_seat(api, seat, &old, &model, &thinking, &account).await?;
                retire_swapped_seat(api, &old, &new).await?;
            }
        } else if has("seat") && has("to_group") {
            let sid = s(&seat_of(&get("seat"))?["sub_plan"]["id"]);
            let target = s(&get("to_group")).trim().to_string();
            let parent = if target.is_empty() { String::new() } else { group_of(&target).map(|g| s(&g["id"])).ok_or_else(|| no_group(&json!(target)))? };
            store.move_to(&sid, &parent, 10_000).await?; // ponytail: a big index = append at the end
        } else if has("rename") {
            let name = s(&get("rename")).trim().to_string();
            let node = seats.iter().find(|x| s(&x["name"]) == name).map(|x| s(&x["sub_plan"]["id"])).or_else(|| group_of(&name).map(|g| s(&g["id"])));
            let Some(node) = node.filter(|n| !n.is_empty()) else { return Err(format!("No seat or group called {}", repr(&json!(name)))) };
            let to = Some(s(&get("to")).trim().to_string()).filter(|t| !t.is_empty()).unwrap_or(name);
            store.update(&node, json!({"content": to})).await?;
        } else if has("mute") || has("unmute") {
            let name = pystr(&[get("mute"), get("unmute")].into_iter().find(truthy).unwrap_or(Value::Null)).trim().to_string();
            let Some(gid) = group_of(&name).map(|g| s(&g["id"])) else { return Err(no_group(&json!(name))) };
            let body = set_line(bodies.get(&gid).map_or("", String::as_str), "Muted", if has("mute") { "yes" } else { "no" });
            bodies.insert(gid.clone(), body);
            store.update(&gid, json!({"body_markdown": bodies[&gid]})).await?;
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- the build

fn slug(i: usize, name: &str) -> String {
    let base = NOT_SLUG.replace_all(&name.to_lowercase(), "-").trim_matches('-').to_string();
    format!("{i}-{}", if base.is_empty() { "seat" } else { &base })
}

/// What a build made, for its roll back, and what it seats.
struct Made<'a> {
    who: &'a Value,
    made: Vec<String>,
    /// Plan nodes a preview build added.
    nodes: Vec<String>,
    seated: Vec<String>,
}

type Step<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// `seat_in`: a seat invited into its group (a launched plan's planned chat moved in with its
/// lane).
fn seat_in<'a>(group_id: String, seat: &'a mut Value, ctx: &'a mut Made<'_>) -> Step<'a> {
    Box::pin(async move {
        let existing = s(&seat["existing"]);
        let cid = if existing.is_empty() {
            let lane = Some(seat["paths"].clone()).filter(truthy).unwrap_or(Value::Null);
            let res = call("ducky_group_invite", json!({"group_id": group_id, "ducky": seat["profile"], "name": swarm::chat_title(seat), "model": seat["model"], "thinking": s(&seat["thinking"]), "account": s(&seat["account"]), "write_allowed": lane}), ctx.who).await?;
            let cid = s(&res["member"]["member_conv_id"]);
            ctx.made.push(cid.clone());
            cid
        } else {
            // Never in `made`: a moved-in chat is not archived on a roll back.
            call("ducky_group_add_member", json!({"group_id": group_id, "conv_id": existing}), ctx.who).await?;
            if truthy(&seat["paths"]) {
                call("ducky_group_set_lane", json!({"group_id": group_id, "member_conv_id": existing, "write_allowed": seat["paths"]}), ctx.who).await?;
            }
            if truthy(&seat["thinking"]) {
                call("ducky_edit_agent", json!({"conv_id": existing, "thinking": seat["thinking"]}), ctx.who).await?;
            }
            if truthy(&seat["account"]) {
                call("ducky_set_account", json!({"conv_id": existing, "account": seat["account"]}), ctx.who).await?;
            }
            existing
        };
        seat["conv_id"] = json!(cid);
        seat["created"] = json!(true);
        ctx.seated.push(cid);
        Ok(())
    })
}

/// `make`: a group made in its parent folder with its seats and groups.
fn make<'a>(node: &'a mut Value, parent_folder: String, ctx: &'a mut Made<'_>) -> Step<'a> {
    Box::pin(async move {
        let group = call("ducky_group_create", json!({"name": node["group"], "parent_folder_id": parent_folder}), ctx.who).await?;
        let (gid, folder) = (s(&group["id"]), s(&group["folder_id"]));
        if !truthy(&group["reused"]) {
            ctx.made.push(gid.clone());
        }
        node["group_id"] = json!(gid);
        node["folder_id"] = json!(folder);
        node["created"] = json!(true);
        for seat in node["seats"].as_array_mut().into_iter().flatten() {
            seat_in(gid.clone(), seat, ctx).await?;
        }
        for sub in node["groups"].as_array_mut().into_iter().flatten() {
            make(sub, folder.clone(), ctx).await?;
        }
        Ok(())
    })
}

/// `_roll_back`: the lead put back where it was, then everything made archived, newest
/// first. What could not be archived.
async fn roll_back(api: &Arc<Api>, who: &Value, lead: &str, home: Option<&Value>, made: &[String], nodes: &[String]) -> Vec<String> {
    if let Some(home) = home {
        let ask: Map<String, Value> = [("conv_id".to_string(), json!(lead)), ("folder_id".to_string(), json!(field(home, "folder_id")))].into_iter().collect();
        if crate::api::chats::move_conversation(Arc::clone(api), ask).await.is_ok() {
            if let Some(mut conv) = chat(api, lead).await {
                conv["parent_conv_id"] = json!(field(home, "parent_conv_id"));
                let _ = save_doc(api, conv, None).await; // archive the rest anyway
            }
        }
    }
    let mut left = Vec::new();
    for cid in made.iter().rev() {
        let ask: Map<String, Value> = [("conv_id".to_string(), json!(cid)), ("folder_id".to_string(), json!(ARCHIVE))].into_iter().collect();
        if crate::api::chats::move_conversation(Arc::clone(api), ask).await.is_err() {
            left.push(cid.clone());
        }
    }
    for nid in nodes.iter().rev() {
        let _ = call("ducky_plan_delete_node", json!({"node_id": nid, "chat_id": lead}), who).await; // a leftover plan node is visible and harmless
    }
    left
}

#[allow(clippy::disallowed_methods)] // on a blocking thread
fn save_outputs(root: &str, out_dir: &str, goal: &str, record: &Value) -> Result<(), String> {
    let readme = std::path::Path::new(root).join(out_dir).join("outputs").join("README.md");
    if let Some(dir) = readme.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&readme, format!("# {goal}\n\nDeliverables of this swarm, one folder per seat. Kept when the group is archived.\n")).map_err(|e| e.to_string())?;
    swarm::write_record(root, record)
}

/// `build_swarm(from_plan=plan, worktree=True)`: the plan's sections seated as they are, each
/// in its own sandbox worktree (an unrestricted lane and `files_hint`). Validates first; a
/// create that fails archives what was made.
/// ponytail: a seat's check turn is started, not waited on (`queued_ping`): a seat that runs
/// or waits in line is alive and gets its section at once, so `failed` stays empty.
async fn build_from_plan(api: &Arc<Api>, who: &Value, lead: &str, plan: &Value, files: Option<&[String]>, env: &Env, root: &str) -> Out {
    if lead.is_empty() {
        return Err("No calling chat: ducky_swarm_create must run in the lead's chat.".into());
    }
    let goal = Some(s(&plan["title"]).trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Swarm".into());
    let whole = swarm::seats_from_plan(plan);
    let known: Vec<Value> = walk_seats(&whole).into_iter().cloned().collect();
    let open = open_seats(plan);
    let taken = taken(api, &walk_seats(&open)).await;
    let mut tree = keep_seats(open, &|seat| !taken.contains(&s(&seat["sub_plan"]["id"])));
    if tree.is_empty() && !taken.is_empty() {
        return Err("Nothing to seat: every section with open steps has its chat already. A section whose assignee is cleared gets a new one.".into());
    }
    worktree_lanes(&mut tree, plan, files);
    build(api, who, lead, &goal, &s(&plan["id"]), tree, None, Some(&known), env, root).await
}

/// `_build`: `tree` seated in a root group named `goal`. With a `preview` (a goal's jobs) its
/// sub plans and steps are added to the lead's plan first, each seat's own section. `known`:
/// every section of the plan, the seats a `Hands over:` line may name (default: `tree`'s).
#[allow(clippy::too_many_arguments)]
async fn build(api: &Arc<Api>, who: &Value, lead: &str, goal: &str, plan_id: &str, mut tree: Vec<Value>, preview: Option<&Value>, known: Option<&[Value]>, env: &Env, root: &str) -> Out {
    if walk_seats(&tree).is_empty() {
        return Err("Nothing to seat: no section has steps.".into());
    }
    // ponytail: no `anchor_in_repo`: worktree seats have no lane paths to anchor.
    let errors = swarm::validate(&mut tree, env, root);
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let wanted: Vec<(String, String)> = walk_seats(&tree).iter().filter(|x| s(&x["model"]).is_empty() && !truthy(&x["existing"])).map(|x| (s(&x["name"]), s(&x["profile"]))).collect();
    let mut models = HashMap::new();
    for (name, profile) in wanted {
        models.insert(name, seat_model(api, lead, &profile).await);
    }
    swarm::walk_seats_mut(&mut tree, &mut |seat| {
        if let Some(model) = models.get(&s(&seat["name"])) {
            seat["model"] = json!(model);
        }
    });
    let seats: Vec<Value> = walk_seats(&tree).into_iter().cloned().collect();
    // A named account that can't take an agent stops the build before anything is made.
    // ponytail: a seat whose own profile names its model is only checked when it is seated.
    let mut checked = HashSet::new();
    for seat in seats.iter().filter(|x| truthy(&x["account"]) && !truthy(&x["existing"])) {
        let (account, model) = (s(&seat["account"]), s(&seat["model"]));
        let Some((backend, _)) = model.split_once(':') else { continue };
        let backend = seat_accounts::provider(backend, "");
        if checked.insert((backend.clone(), account.clone())) {
            seat_accounts::choose(&backend, &account).await.map_err(|why| format!("{}: {why}", s(&seat["name"])))?;
        }
    }
    // A thinking level its model hasn't: the same.
    let mine = if seats.iter().any(|x| truthy(&x["thinking"])) { chat(api, lead).await } else { None };
    let mut checked = HashSet::new();
    for seat in seats.iter().filter(|x| truthy(&x["thinking"]) && truthy(&x["model"]) && !truthy(&x["existing"])) {
        let (level, model) = (s(&seat["thinking"]), s(&seat["model"]));
        if checked.insert((model.clone(), level.clone())) {
            let named = |why: String| format!("{}: {why}", s(&seat["name"]));
            let choice = seats::model_for_agent(api, &model, mine.as_ref()).await.map_err(named)?;
            edit_agent::level_for_seat(&choice, &level).await.map_err(named)?;
        }
    }
    let targets = known.unwrap_or(seats.as_slice());
    let mut handovers = Vec::new();
    for seat in &seats {
        let h = &seat["handover"];
        if h.is_null() {
            continue;
        }
        let to = s(&h["to"]);
        let Some(target) = targets.iter().find(|x| s(&x["name"]) == to).or_else(|| targets.iter().find(|x| s(&x["sub_plan"]["id"]) == to)) else {
            return Err(format!("{}: hands over to {}, which is no seat", s(&seat["name"]), repr(&json!(to))));
        };
        handovers.push(json!({"from_section": seat["sub_plan"]["id"], "to_section": target["sub_plan"]["id"], "paths": h["paths"]}));
    }
    let home = chat(api, lead).await.map(|c| json!({"folder_id": field(&c, "folder_id"), "parent_conv_id": field(&c, "parent_conv_id")})).unwrap_or(json!({}));
    let mut ctx = Made { who, made: Vec::new(), nodes: Vec::new(), seated: Vec::new() };
    let store = PlanStore { who, lead };
    let live = || async { load_plan(api, lead, root).await.ok().flatten().map(Value::Object).unwrap_or_default() };
    let mut led = false;
    let built = async {
        let top = call("ducky_group_create", json!({"name": swarm::short_name(goal)}), who).await?;
        let (root_id, root_folder) = (s(&top["id"]), s(&top["folder_id"]));
        if !truthy(&top["reused"]) {
            ctx.made.push(root_id.clone());
            // Before any lane: only a leader may set them.
            call("ducky_group_add_member", json!({"group_id": root_id, "conv_id": lead, "as_leader": true, "move_folder": true}), who).await?;
            led = true; // the lead keeps its own chat name
        }
        let out_dir = format!("{}/{root_id}", swarm::SWARMS_DIR);
        let mut i = 0;
        swarm::walk_seats_mut(&mut tree, &mut |seat| {
            i += 1;
            let outputs = format!("{out_dir}/outputs/{}", slug(i, &s(&seat["name"])));
            if truthy(&seat["paths"]) && !root.is_empty() {
                // One sub-folder per seat: every seat may write outputs, no two own a file.
                let mut paths = list(&seat["paths"]);
                paths.push(json!(format!("{outputs}/**")));
                seat["paths"] = json!(paths);
            }
            seat["outputs"] = json!(outputs);
        });
        if let Some(preview) = preview {
            if load_plan(api, lead, root).await.ok().flatten().is_none() {
                call("ducky_create_plan", json!({"title": goal, "overview": format!("Swarm: {goal}"), "nodes": [], "chat_id": lead}), who).await?;
            }
            let mut ids = HashMap::new();
            for seat in walk_seats(&tree) {
                let name = s(&seat["name"]);
                let job = &preview["jobs"][&name];
                let paths: Vec<String> = list(&job["paths"]).iter().map(pystr).collect();
                let files = if paths.is_empty() { String::new() } else { format!("Files: {}", paths.join(", ")) };
                let lines = [s(&job["purpose"]), s(&job["task"]), files, format!("Outputs: {}/", s(&seat["outputs"])), DONE_LINE.to_string()];
                let body = lines.into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n");
                let res = call("ducky_plan_add_node", json!({"content": seat["sub_plan"]["title"], "chat_id": lead, "kind": "subplan", "body_markdown": body}), who).await?;
                let sid = s(&res["node"]["id"]);
                ctx.nodes.push(sid.clone());
                // Exactly the previewed steps, edits included.
                for (i, step) in list(&seat["sub_plan"]["steps"]).into_iter().enumerate() {
                    let res = call("ducky_plan_add_node", json!({"content": step["content"], "parent_id": sid, "chat_id": lead, "kind": "step", "body_markdown": step["body_markdown"]}), who).await?;
                    let nid = s(&res["node"]["id"]);
                    ctx.nodes.push(nid.clone());
                    ids.insert(format!("{name}#{}", i + 1), nid);
                }
                ids.insert(name, sid);
            }
            swarm::walk_seats_mut(&mut tree, &mut |seat| {
                if let Some(sid) = ids.get(&s(&seat["name"])) {
                    seat["sub_plan"]["id"] = json!(sid);
                }
            });
            for (nid, after) in missing_after(&live().await, &tree, &ids) {
                store.update(&nid, json!({"after": after})).await?;
            }
        } else {
            let plan = live().await;
            let whole = swarm::seats_from_plan(&plan);
            for (nid, after) in missing_after(&plan, &whole, &section_ids(&whole)) {
                store.update(&nid, json!({"after": after})).await?;
            }
        }
        for node in tree.iter_mut() {
            if node.get("group").is_some() {
                make(node, root_folder.clone(), &mut ctx).await?;
            } else {
                seat_in(root_id.clone(), node, &mut ctx).await?;
            }
        }
        for gid in walk_groups(&tree).iter().filter(|g| truthy(&g["muted"])).map(|g| s(&g["group_id"])).filter(|g| !g.is_empty()) {
            call("ducky_set_muted", json!({"conv_id": gid, "muted": true}), who).await?;
        }
        let owned = root.to_string();
        let records = tokio::task::spawn_blocking(move || swarm::read_records(&owned)).await.unwrap_or_default();
        let old = records.into_iter().find(|r| s(&r["id"]) == root_id).unwrap_or(json!({}));
        let record = json!({
            "id": root_id, "dir": out_dir, "goal": goal, "lead": lead, "plan_id": if plan_id.is_empty() { lead } else { plan_id },
            "root_group_id": root_id, "root_folder_id": root_folder, "outputs": format!("{out_dir}/outputs"),
            "handovers": ([list(&old["handovers"]), handovers.clone()].concat()), "waiting": list(&old["waiting"]),
        });
        // ponytail: with no open project there is no folder for the outputs and the record.
        if !root.is_empty() {
            let (owned, dir, title, rec) = (root.to_string(), out_dir.clone(), goal.to_string(), record.clone());
            tokio::task::spawn_blocking(move || save_outputs(&owned, &dir, &title, &rec)).await.map_err(|e| e.to_string())??;
        }
        Ok::<Value, String>(record)
    }
    .await;
    let record = match built {
        Ok(record) => record,
        Err(err) => {
            let left = roll_back(api, who, lead, led.then_some(&home), &ctx.made, &ctx.nodes).await;
            let note = if left.is_empty() { String::new() } else { format!(" (could not archive: {})", left.join(", ")) };
            return Err(format!("{err}{note}"));
        }
    };
    // `_start_seats`: each seat's check turn, then its section. A seat whose steps all wait gets
    // its section only: a chat that runs nothing costs nothing, and the keeper starts it the
    // moment one of its steps can begin (`turn::keeper::open_leaves`), after a restart too.
    let plan = live().await;
    let mut held = HashMap::new();
    swarm::walk_seats_mut(&mut tree, &mut |seat| {
        let cid = s(&seat["conv_id"]);
        if !ctx.seated.contains(&cid) {
            return;
        }
        let waits = held_by(&plan, &s(&seat["sub_plan"]["id"]));
        seat["status"] = json!(if waits.is_empty() { "assigned" } else { "waiting" });
        held.insert(cid, waits);
    });
    let seats = walk_seats(&tree);
    // A check turn loads a whole prompt to say "ok": a seat on a small login gets its section only,
    // and the seat line starts it when its login has room.
    let mut seated = Vec::new();
    for cid in &ctx.seated {
        seated.extend(chat(api, cid).await);
    }
    let small = small_plan::chats_on_one(api, &seated.iter().collect::<Vec<_>>()).await;
    for seat in seats.iter().filter(|x| x["status"] == "assigned" && !small.contains_key(&s(&x["conv_id"]))) {
        let cid = s(&seat["conv_id"]);
        agents::start_message(&cid, &swarm::ping_text(seat), "", agents::chat_turn(&cid, "agent"));
    }
    let mut waiting: Vec<String> = Vec::new();
    for seat in seats {
        let (nid, cid) = (s(&seat["sub_plan"]["id"]), s(&seat["conv_id"]));
        let Some(waits) = held.get(&cid) else { continue };
        let mut fields = json!({"assignee": cid});
        if (!waits.is_empty() || small.contains_key(&cid)) && !root.is_empty() {
            // The check turn would have named its folder: its section does.
            if let Some(node) = path_to(nodes_of(&plan), &nid).pop().cloned() {
                let owned = root.to_string();
                let body = tokio::task::spawn_blocking(move || full_body(&node, &owned)).await.map_err(|e| e.to_string())?;
                fields["body_markdown"] = json!(set_line(&body, "Outputs", &format!("{}/", s(&seat["outputs"]))));
            }
        }
        store.update(&nid, fields).await?;
        waiting.extend(waits.iter().filter(|sid| !waiting.contains(sid)).cloned().collect::<Vec<_>>());
    }
    Ok(json!({
        "root_group_id": record["root_group_id"], "lead": lead, "tree": tree, "swarm_id": record["id"], "outputs": record["outputs"],
        "handovers": handovers, "failed": [], "waiting": waiting,
    }))
}

// --------------------------------------------------------------------------- from the plan

/// `_swarm_from_plan`.
async fn from_plan(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let lead = caller(who);
    let root = project_root(&api).await;
    let load = |api: Arc<Api>, lead: String, root: String| async move { load_plan(&api, &lead, &root).await.ok().flatten().map(Value::Object) };
    let mut plan = if lead.is_empty() { None } else { load(Arc::clone(&api), lead.clone(), root.clone()).await };
    if !plan.as_ref().is_some_and(|p| truthy(&p["nodes"])) {
        return Ok(json!({"status": "error", "error": "from_plan needs a plan in the calling chat (ducky_create_plan first)."}));
    }
    let confirm = arg_bool(args, "confirm");
    let edits: Vec<Value> = list(&args["edits"]);
    let store = PlanStore { who, lead: &lead };
    // Edits land on the plan once, at preview; confirm builds what the plan now says.
    if !edits.is_empty() {
        let current = plan.clone().unwrap_or_default();
        let todo = if confirm {
            // A build sent straight with seat edits still seats them; a model the plan already
            // says is skipped, so a resent card never swaps a live seat twice.
            let preview = plan_preview(&current);
            let tree = list(&preview["tree"]);
            let models: HashMap<String, String> = walk_seats(&tree).iter().map(|x| (s(&x["name"]), s(&x["model"]))).collect();
            edits
                .iter()
                .filter(|e| e.is_object() && truthy(&e["seat"]))
                .filter_map(|e| {
                    let mut row = e.clone();
                    if models.get(s(&e["seat"]).trim()).is_some_and(|m| *m == s(&e["model"]).trim()) {
                        row.as_object_mut()?.shift_remove("model");
                    }
                    (truthy(&row["model"]) || ["profile", "paths", "thinking", "account"].iter().any(|k| row.get(*k).is_some())).then_some(row)
                })
                .collect()
        } else {
            edits
        };
        if !todo.is_empty() {
            if let Err(err) = apply_plan_edits(&api, &store, &current, &todo).await {
                return Ok(json!({"status": "error", "error": err}));
            }
            plan = load(Arc::clone(&api), lead.clone(), root.clone()).await.or(Some(current));
        }
    }
    let plan = plan.unwrap_or_default();
    let mut preview = plan_preview(&plan);
    let blank: Vec<(String, String)> = walk_seats(&list(&preview["tree"])).iter().filter(|x| !truthy(&x["model"])).map(|x| (s(&x["name"]), s(&x["profile"]))).collect();
    let mut models = HashMap::new();
    for (name, profile) in blank {
        models.insert(name, seat_model(&api, &lead, &profile).await);
    }
    let goal = preview["goal"].clone();
    if preview["agents"] == 0 {
        return Ok(json!({"status": "error", "goal": goal, "error": "Nothing to seat: no section has steps."}));
    }
    let env = super::env(&api).await?;
    let repo = Some(plan_repo(&plan, &env.roots)).filter(|r| !r.is_empty()).unwrap_or_else(|| root.clone());
    let files = repo_file_list(&repo).await;
    let mut tree = list(&preview["tree"]);
    swarm::walk_seats_mut(&mut tree, &mut |seat| {
        if let Some(model) = models.get(&s(&seat["name"])) {
            seat["model"] = json!(model);
        }
    });
    let warnings = worktree_lanes(&mut tree, &plan, files.as_deref());
    let lanes: Map<String, Value> = walk_seats(&tree).iter().map(|x| (s(&x["name"]), Some(x["files_hint"].clone()).filter(truthy).unwrap_or(json!([])))).collect();
    preview["tree"] = json!(tree);
    preview["lanes"] = json!(lanes);
    let overlaps = plan_overlaps(&env, &plan, files.as_deref());
    if !warnings.is_empty() {
        preview["warnings"] = json!(warnings);
    }
    if !overlaps.is_empty() {
        preview["overlaps"] = json!(overlaps);
    }
    // The same review a lead would do by hand before seating a big plan.
    let schedule = plan_schedule(&plan);
    let unfit = schedule_error(&schedule, "confirm");
    preview["schedule"] = schedule;
    let small = lead_is_small(&api, &lead).await;
    if small {
        preview["limit_note"] = json!(small_plan::TEAM_NOTE);
    }
    if !confirm {
        let mut next = "Show the person this preview of the plan's sections as seats. Build: same call with confirm=true. Change: same call with only the NEW edits; they change the plan itself.".to_string();
        if !overlaps.is_empty() {
            next.push_str(" Fix the Files overlaps first (one owner per file, or a Hands over: line): confirm refuses them.");
        }
        if unfit.is_some() {
            next.push_str(" Fix the schedule's problems first: confirm refuses them.");
        }
        next.push_str(SCHEDULE_NEXT);
        if small {
            next.push_str(LIMIT_NEXT);
        }
        let mut out = card("needs_confirm", &preview);
        out["next"] = json!(next);
        return Ok(out);
    }
    if !overlaps.is_empty() {
        let n = overlaps.len();
        let error = format!("{n} Files overlap{} between sections: give each file one owner (or a Hands over: line), then confirm again.", if n == 1 { "" } else { "s" });
        return Ok(json!({"error": error, "status": "error", "goal": goal, "overlaps": overlaps}));
    }
    if let Some(error) = unfit {
        return Ok(json!({"error": error, "status": "error", "goal": goal}));
    }
    match build_from_plan(&api, who, &lead, &plan, files.as_deref(), &env, &root).await {
        Ok(built) => Ok(merged(json!({"status": "started", "goal": goal, "agents": walk_seats(&list(&built["tree"])).len()}), built)),
        Err(err) => Ok(json!({"status": "error", "goal": goal, "error": err, "tree": preview["tree"]})),
    }
}

// --------------------------------------------------------------------------- launch

/// `launch_plan`'s `keep`: the sections with a planned owner and no assignee, in the groups
/// that keep any; a planned chat (`chats`) joins as it is, any other name is the profile.
fn keep_planned(nodes: Vec<Value>, chats: &HashSet<String>) -> Vec<Value> {
    let mut out = keep_seats(nodes, &|n| truthy(&n["planned_assignee"]) && !truthy(&n["assignee"]));
    swarm::walk_seats_mut(&mut out, &mut |n| {
        let planned = s(&n["planned_assignee"]);
        n[if chats.contains(&planned) { "existing" } else { "profile" }] = json!(planned);
    });
    out
}

/// `anchor_in_repo`: each seat's relative Files made full paths in the plan's `Repo:` when
/// that is not the open project.
fn anchor_in_repo(tree: &mut [Value], repo: &str, open_root: &str) {
    let r = repo.replace('\\', "/").trim_end_matches('/').to_string();
    let o = open_root.replace('\\', "/").trim_end_matches('/').to_lowercase();
    if r.is_empty() || r.to_lowercase() == o {
        return;
    }
    swarm::walk_seats_mut(tree, &mut |seat| {
        let paths: Vec<String> = list(&seat["paths"]).iter().map(pystr).map(|p| {
            let posix = p.replace('\\', "/");
            if lanes::is_abs(&posix) { p } else { format!("{r}/{}", posix.strip_prefix("./").unwrap_or(&posix)) }
        }).collect();
        seat["paths"] = json!(paths);
    });
}

/// `set_swarm_draft_trust(group_ids, True)`: the Build card's grant, so members'
/// `ducky_plugin_test` never stops on needs_trust. The file Python's plugin host reads.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn trust_drafts(group_ids: &[String]) -> Result<(), String> {
    let path = crate::app_data_dir().join("swarm_draft_trust.json");
    let old: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).filter(Value::is_object).unwrap_or(json!({}));
    let mut groups: BTreeSet<String> = list(&old["groups"]).iter().map(pystr).collect();
    groups.extend(group_ids.iter().map(|g| g.trim().to_string()).filter(|g| !g.is_empty()));
    let drafts: Map<String, Value> = old["drafts"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), json!(pystr(v)))).collect();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(&json!({"groups": groups, "drafts": drafts})).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| e.to_string())
}

/// `launch_plan`: every sub plan of `chat_id`'s plan with a `planned_assignee` and no
/// `assignee` (any depth) seated through [`build`]: groups nested as the plan (reused when
/// they exist), the planned ducky invited (or the planned chat moved in) with the section's
/// Files lane, then assigned, and started when one of its steps can begin. A second launch
/// seats nothing.
async fn launch_plan(api: &Arc<Api>, chat_id: &str) -> Out {
    let root = project_root(api).await;
    let plan = load_plan(api, chat_id, &root).await?.map(Value::Object).unwrap_or(json!({}));
    let tree = swarm::seats_from_plan(&plan);
    let known: Vec<Value> = walk_seats(&tree).into_iter().cloned().collect();
    let mut chats = HashSet::new();
    for planned in known.iter().map(|x| s(&x["planned_assignee"])).filter(|p| !p.is_empty()) {
        if !chats.contains(&planned) && chat(api, &planned).await.is_some() {
            chats.insert(planned);
        }
    }
    let mut tree = keep_planned(open_seats(&plan), &chats);
    if tree.is_empty() {
        return Ok(json!({"ok": true, "seated": [], "failed": []}));
    }
    // The person's Launch seats nobody into a plan the review refuses: steps that wait for
    // each other would sit idle, and a step whose `after` names nothing would start without
    // what it was meant to wait for.
    if let Some(error) = schedule_error(&plan_schedule(&plan), "launch") {
        return Err(error);
    }
    let env = super::env(api).await?;
    anchor_in_repo(&mut tree, &plan_repo(&plan, &env.roots), &root);
    let goal = Some(s(&plan["title"]).trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Swarm".into());
    // The person's launch: no calling chat, the plan's chat leads.
    let who = json!({});
    let built = build(api, &who, chat_id, &goal, &s(&plan["id"]), tree, None, Some(&known), &env, &root).await?;
    let tree = list(&built["tree"]);
    let mut groups = vec![s(&built["root_group_id"])];
    groups.extend(walk_groups(&tree).iter().map(|g| s(&g["group_id"])).filter(|g| !g.is_empty()));
    tokio::task::spawn_blocking(move || trust_drafts(&groups)).await.map_err(|e| e.to_string())??;
    let seated: Vec<Value> = walk_seats(&tree).iter().filter(|x| truthy(&x["conv_id"])).map(|x| x["name"].clone()).collect();
    Ok(merged(json!({"ok": true, "seated": seated}), built))
}

/// `plan_launch` (panel): [`launch_plan`]'s answer, or `{ok: false, error, created}`.
/// ponytail: `created` is 0 even when a roll back left chats it could not archive; the
/// error names them.
pub(super) async fn plan_launch(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let chat_id = s(args.get("chat_id").unwrap_or(&Value::Null)).trim().to_string();
    Ok(launch_plan(&api, &chat_id).await.unwrap_or_else(|err| json!({"ok": false, "error": err, "created": 0})))
}

/// `plan_set_planned_assignee` (panel): who launching the plan seats on this sub plan (a
/// ducky profile or chat id; "" clears), over `ducky_plan_update_node` as Python's. Starts
/// nobody: [`plan_launch`] does.
pub(super) async fn plan_set_planned_assignee(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let arg = |name: &str| s(args.get(name).unwrap_or(&Value::Null));
    let ask = json!({"node_id": arg("node_id"), "chat_id": arg("chat_id"), "planned_assignee": arg("who").trim()});
    Ok(match call("ducky_plan_update_node", ask, &json!({})).await {
        Ok(res) => json!({"ok": true, "node": res.get("node").cloned().unwrap_or(Value::Null)}),
        Err(err) => json!({"ok": false, "error": err}),
    })
}

fn merged(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}

// --------------------------------------------------------------------------- the reply

fn seat_row(x: &Value) -> Value {
    let model = s(&x["model"]);
    let (agent, name) = model.split_once(':').map_or((String::new(), model.clone()), |(a, n)| (a.to_string(), n.to_string()));
    let mut row = json!({"name": x["name"]});
    if truthy(&x["conv_id"]) {
        row["conv_id"] = x["conv_id"].clone();
    }
    let sp = &x["sub_plan"];
    let lane = [&x["paths"], &x["files_hint"]].into_iter().find(|l| truthy(l)).map_or(0, |l| list(l).len());
    let steps = sp["total"].as_i64().filter(|t| *t != 0).unwrap_or(list(&sp["steps"]).len() as i64);
    for (k, v) in [("profile", json!(s(&x["profile"]))), ("model", json!(name)), ("coding_agent", json!(agent)), ("lane_count", json!(lane)), ("steps", json!(steps))] {
        row[k] = v;
    }
    for k in ["thinking", "account", "status"].into_iter().filter(|k| truthy(&x[*k])) {
        row[k] = x[k].clone();
    }
    row
}

fn capped(overlaps: &[Value]) -> Value {
    if overlaps.len() <= MAX_OVERLAPS_SHOWN {
        return json!({"overlaps": overlaps});
    }
    json!({"overlaps": overlaps[..MAX_OVERLAPS_SHOWN], "overlaps_total": overlaps.len()})
}

/// `compact_reply`: the reply without the tree, the seats as rows; an error keeps only what
/// says what went wrong.
fn compact_reply(out: &Value) -> Value {
    let preview = &out["preview"];
    let overlaps = [&out["overlaps"], &preview["overlaps"]].into_iter().find(|o| truthy(o)).map(list).unwrap_or_default();
    if out["status"] == "error" || truthy(&out["error"]) {
        let mut reply = json!({"error": Some(s(&out["error"])).filter(|e| !e.is_empty()).unwrap_or_else(|| "error".into()), "status": "error"});
        for k in ["goal", "created", "failed"].into_iter().filter(|k| truthy(&out[*k])) {
            reply[k] = out[k].clone();
        }
        return if overlaps.is_empty() { reply } else { merged(reply, capped(&overlaps)) };
    }
    let tree = [&out["tree"], &preview["tree"]].into_iter().find(|t| truthy(t)).map(list).unwrap_or_default();
    let seats: Vec<Value> = walk_seats(&tree).into_iter().map(seat_row).collect();
    let pick = |k: &str| [&out[k], &preview[k]].into_iter().find(|v| truthy(v)).cloned();
    let mut reply = json!({"status": out["status"], "goal": pick("goal").unwrap_or(Value::Null), "agents": pick("agents").unwrap_or(json!(seats.len()))});
    if truthy(&out["root_group_id"]) {
        reply["root_group_id"] = out["root_group_id"].clone();
    }
    reply["seats"] = json!(seats);
    if !overlaps.is_empty() {
        reply = merged(reply, capped(&overlaps));
    }
    if let Some(warnings) = pick("warnings") {
        reply["warnings"] = warnings;
    }
    if let Some(note) = pick("limit_note") {
        reply["limit_note"] = note;
    }
    if let Some(schedule) = pick("schedule") {
        reply["schedule"] = schedule;
    }
    for k in ["questions", "swarm_id", "failed", "waiting", "next"].into_iter().filter(|k| truthy(&out[*k])) {
        reply[k] = out[k].clone();
    }
    reply
}

/// `reply_for`: the reply as it is when asked in full or small, else `compact_reply`; an
/// error is always compact.
/// ponytail: the size is the compact JSON's; Python measures `json.dumps` (with spaces), so a
/// reply just over 8k there may stay whole here.
fn reply_for(out: Value, full: bool) -> Value {
    if out["status"] == "error" && !full {
        return compact_reply(&out);
    }
    if full || out.to_string().len() <= REPLY_MAX_CHARS {
        return out;
    }
    compact_reply(&out)
}

// --------------------------------------------------------------------------- the suggestion

static SUGGEST_FILES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*(?:\*\*)?files(?:\*\*)?\s*:(?:\*\*)?\s*(.+)$").expect("files"));
static COMMA_SEMI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[,;]").expect("commas"));

fn leaves(node: &Value) -> Vec<&Value> {
    let below = kids(node);
    if below.is_empty() { vec![node] } else { below.into_iter().flat_map(leaves).collect() }
}

/// `_files`: a node's Files line, split on commas and semicolons, sorted.
fn listed_files(node: &Value) -> BTreeSet<String> {
    let body = s(&node["body_markdown"]);
    let Some(found) = SUGGEST_FILES.captures(&body) else { return BTreeSet::new() };
    COMMA_SEMI.split(&found[1]).map(|p| p.trim_matches([' ', '`', '.']).to_string()).filter(|p| !p.is_empty()).collect()
}

/// `ducky_swarm.suggest_swarm`: the `swarm_suggestion` a plan tool adds for a plan with 3+
/// sections or 10+ steps whose sections' Files lists don't overlap: `{agents, jobs, routes,
/// ask, call}` (`call` is the `ducky_swarm_create(...)` line to run). None for a small or
/// overlapping plan; it never refuses.
pub fn suggest_swarm(plan: &Value) -> Option<Value> {
    let nodes: Vec<&Value> = plan["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).collect();
    let sections: Vec<&Value> = nodes.iter().copied().filter(|n| truthy(&n["children"])).collect();
    let steps: usize = nodes.iter().map(|n| leaves(n).len()).sum();
    if sections.is_empty() || (sections.len() < 3 && steps < 10) {
        return None;
    }
    let mut seen = BTreeSet::new();
    for sec in &sections {
        let files = listed_files(sec);
        if files.iter().any(|f| seen.contains(f)) {
            return None;
        }
        seen.extend(files);
    }
    let (mut names, mut routes, mut calls) = (vec![], vec![], vec![]);
    for sec in &sections {
        let name = s(&sec["content"]).trim().to_string();
        let routed = route(&format!("{name}: {}", s(&sec["body_markdown"])), "", None, None, "");
        let steps: Vec<String> = leaves(sec).iter().map(|x| s(&x["content"])).collect();
        calls.push(json!({"name": name, "kind": routed["kind"], "steps": steps, "paths": listed_files(sec)}));
        routes.push(json!({"job": name, "profile": routed["profile_id"], "model": routed["model"]}));
        names.push(json!(name));
    }
    let goal = Some(s(&plan["title"]).trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Plan".into());
    Some(json!({
        "agents": names.len(), "jobs": names, "routes": routes,
        "ask": format!("Run this as a swarm of {}?", names.len()),
        "call": format!("ducky_swarm_create(goal={}, jobs={})", dumps_ascii(&json!(goal)), dumps_ascii(&json!(calls))),
    }))
}

// --------------------------------------------------------------------------- from a goal

/// `normalize_jobs`: the jobs with their route (kind, profile, suggested model) filled in.
/// `picks` is Settings' `swarm_job_models` and `profiles` the available Duckies (None when
/// they can't load); `lead_model` is what a job falls back to.
pub(crate) fn normalize_jobs(jobs: &Value, picks: Option<&Value>, profiles: Option<&[Value]>, lead_model: &str) -> Vec<Value> {
    let mut out = vec![];
    for raw in list(jobs).iter().filter(|j| j.is_object()) {
        let text = |k: &str| s(&raw[k]).trim().to_string();
        let (name, purpose, task) = (text("name"), text("purpose"), text("task"));
        if name.is_empty() {
            continue;
        }
        let routed = route(&format!("{name}: {purpose} {task}"), &s(&raw["kind"]), picks, profiles, lead_model);
        // A sub plan without steps can't be assigned: a job with none gets itself as its step.
        let mut steps = steps_of(&raw["steps"]);
        if steps.is_empty() {
            steps = steps_of(&json!([{"content": name, "body_markdown": task}]));
        }
        let paths: Vec<String> = list(&raw["paths"]).iter().map(|p| s(p).trim().to_string()).filter(|p| !p.is_empty()).collect();
        let mut job = json!({
            "name": name, "purpose": purpose, "task": task, "steps": steps, "paths": paths,
            "kind": routed["kind"], "profile": routed["profile_id"], "suggested_model": routed["model"], "model": text("model"),
        });
        for name in ["thinking", "account"].into_iter().filter(|name| !text(name).is_empty()) {
            job[name] = json!(text(name));
        }
        out.push(job);
    }
    out
}

fn int(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str().and_then(|t| t.trim().parse().ok())).unwrap_or(0)
}

/// `settle_models`: a job still on its kind's suggested model takes the lead's own when this
/// PC can't run the suggestion (a kind's usual model is a Claude name; a person with only a
/// Gemini key has nothing that runs it). A model the person or the lead picked is never
/// changed: a bad pick still errors at the build.
fn settle_models(jobs: &mut [Value], mine: &str, can_run: impl Fn(&str) -> bool) {
    if mine.trim().is_empty() {
        return;
    }
    for job in jobs {
        let suggested = pystr(&job["suggested_model"]).trim().to_string();
        if truthy(&job["model"]) || suggested.is_empty() || suggested == mine || can_run(&suggested) {
            continue;
        }
        job["suggested_model"] = json!(mine);
    }
}

/// The lead runs on a small login, and its team with it.
async fn lead_is_small(api: &Api, lead: &str) -> bool {
    match chat(api, lead).await {
        Some(conv) => small_plan::is_on_one(api, &conv).await,
        None => false,
    }
}

/// On a small login a job whose kind usually takes Opus is suggested on Sonnet; a model from
/// Settings, from the ducky's profile or picked for the job stays.
fn suggest_lighter(jobs: &mut [Value], can_run: impl Fn(&str) -> bool) {
    for job in jobs.iter_mut().filter(|job| job["suggested_model"] == OPUS && can_run(SONNET)) {
        job["suggested_model"] = json!(SONNET);
    }
}

/// `swarm_create` for a goal: needs_answers (with the questions and the suggested answers'
/// preview), needs_confirm (the preview), or the build.
async fn from_goal(args: &Value, who: &Value) -> Out {
    let goal = s(&args["goal"]).trim().to_string();
    if goal.is_empty() {
        return Err("goal is required".into());
    }
    let api = app()?;
    let lead = caller(who);
    let mine = if lead.is_empty() { String::new() } else { lead_model(&api, &lead).await };
    let settings = crate::api::settings::load(&api).await.ok();
    let picks = settings.as_ref().map(|st| st.get("swarm_job_models").clone());
    let profiles = crate::api::chats::for_teams::list_agent_profiles_available(&api).await.ok();
    let mut routed = normalize_jobs(&args["jobs"], picks.as_ref(), profiles.as_deref(), &mine);
    let small = lead_is_small(&api, &lead).await;
    let team_size = if small { small_plan::TEAM_SIZE } else { SUGGESTED_MAX_AGENTS };
    if !mine.is_empty() && settings.is_some() {
        let runnable = super::seats::runnable(&api, &lead, settings.as_ref()).await;
        if small {
            suggest_lighter(&mut routed, |model| runnable.can_run(model));
        }
        settle_models(&mut routed, &mine, |model| runnable.can_run(model));
    }
    if routed.is_empty() {
        return Err("jobs is required: [{name, purpose, task, steps[], paths[], kind?, model?}]".into());
    }
    let (max_agents, per_group, detail) = (int(&args["max_agents"]), int(&args["per_group"]), int(&args["detail"]));
    let edits = list(&args["edits"]);
    // The card's cost: each seat's model priced from the models the gateways last listed.
    let models = crate::agent::turn::pricing::Models::load(&api).await;
    let gateways = crate::agent::turn::pricing::Gateways::default();
    let price = |model: &str| models.prices(model, &models.infer_provider(model, &gateways));
    let questions = questions_for(&routed, &args["agents"], max_agents, per_group, detail, team_size);
    if !questions.is_empty() {
        // The card shows the suggested answers' preview; the agent still asks the questions.
        let agents = if parse_agents(&args["agents"]) == Agents::Unanswered { json!("auto") } else { args["agents"].clone() };
        let ask = Answers {
            agents: &agents,
            max_agents: if max_agents > 0 { max_agents } else { team_size },
            per_group: if per_group > 0 { per_group } else { SUGGESTED_PER_GROUP },
            detail: if DETAILS.iter().any(|(d, _)| *d == detail) { detail } else { SUGGESTED_DETAIL },
        };
        let mut draft = build_preview(&goal, &routed, &ask, &edits, "")?;
        price_estimate(&mut draft, &price);
        if small {
            draft["limit_note"] = json!(small_plan::TEAM_NOTE);
        }
        let routes: Vec<Value> = routed.iter().map(|j| json!({"job": j["name"], "kind": j["kind"], "profile": j["profile"], "suggested_model": j["suggested_model"]})).collect();
        let mut out = card("needs_answers", &draft);
        out["questions"] = json!(questions);
        out["next"] = json!("Ask these with ONE ducky_ask_user(questions=...), then call ducky_swarm_create again with detail (1-4), agents='auto' or a number, max_agents and per_group, and each job's chosen model in jobs[i].model. Nothing was built.".to_string() + if small { LIMIT_NEXT } else { "" });
        out["routes"] = json!(routes);
        return Ok(out);
    }
    let mut preview = build_preview(&goal, &routed, &Answers { agents: &args["agents"], max_agents, per_group, detail }, &edits, "")?;
    price_estimate(&mut preview, &price);
    if small {
        preview["limit_note"] = json!(small_plan::TEAM_NOTE);
    }
    if !arg_bool(args, "confirm") {
        let mut out = card("needs_confirm", &preview);
        out["next"] = json!("Show the person this preview. Build: same call with confirm=true. Change: same call with another detail (1-4) or edits=[{drop}, {rename, to}, {seat, model}, {mute}|{unmute}] (keep earlier edits).".to_string() + if small { LIMIT_NEXT } else { "" });
        return Ok(out);
    }
    if lead.is_empty() {
        return Ok(json!({"status": "error", "goal": goal, "error": "No calling chat: ducky_swarm_create must run in the lead's chat.", "tree": preview["tree"]}));
    }
    let root = project_root(&api).await;
    let env = super::env(&api).await?;
    match build(&api, who, &lead, &goal, "", list(&preview["tree"]), Some(&preview), None, &env, &root).await {
        Ok(built) => Ok(merged(json!({"status": "started", "goal": goal, "agents": preview["agents"]}), built)),
        // Chats made before the failure stay: say which so nobody seats them twice.
        Err(err) => Ok(json!({"status": "error", "goal": goal, "error": err, "tree": preview["tree"]})),
    }
}

/// `ducky_swarm_create`: a goal with its jobs, or `from_plan=true`.
pub(super) async fn swarm_create(args: &Value, who: &Value) -> Out {
    // FastMCP checks `jobs: list[dict]` before the tool runs.
    if let Some((at, job)) = args["jobs"].as_array().and_then(|jobs| jobs.iter().enumerate().find(|(_, j)| !j.is_object())) {
        let kind = match job {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Number(n) if n.is_f64() => "float",
            Value::Number(_) => "int",
            Value::String(_) => "str",
            _ => "list",
        };
        return Err(format!(
            "1 validation error for ducky_swarm_createArguments\njobs.{at}\n  Input should be a valid dictionary [type=dict_type, input_value={}, input_type={kind}]\n    For further information visit https://errors.pydantic.dev/2.13/v/dict_type",
            crate::store::pyjson::repr(job)
        ));
    }
    let from = arg_bool(args, "from_plan");
    let full = arg_bool(args, "full_reply") || (from && truthy(&args["detail"]));
    let out = if from { from_plan(args, who).await? } else { from_goal(args, who).await? };
    Ok(reply_for(out, full))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suggested_model_this_pc_cant_run_becomes_the_leads_and_a_picked_one_stays() {
        let job = |suggested: &str, picked: &str| json!({"name": "j", "suggested_model": suggested, "model": picked});
        let mut jobs = vec![job("claude_code:opus", ""), job("gemini:pro", ""), job("claude_code:opus", "claude_code:opus"), job("", "")];
        settle_models(&mut jobs, "gemini:pro", |model| model.starts_with("gemini:"));
        let got: Vec<String> = jobs.iter().map(|j| pystr(&j["suggested_model"])).collect();
        assert_eq!(got, ["gemini:pro", "gemini:pro", "claude_code:opus", ""]);
        let mut alone = vec![job("claude_code:opus", "")];
        settle_models(&mut alone, "", |_| false);
        assert_eq!(alone[0]["suggested_model"], "claude_code:opus", "no lead model: nothing to swap to");
    }

    #[test]
    fn on_a_small_login_opus_jobs_are_suggested_on_sonnet_and_picks_stay() {
        let job = |suggested: &str| json!({"name": "j", "suggested_model": suggested, "model": ""});
        let mut jobs = vec![job(OPUS), job(SONNET), job("claude_code:claude-opus-5-6"), job("codex:gpt-6")];
        suggest_lighter(&mut jobs, |_| true);
        let got: Vec<String> = jobs.iter().map(|j| pystr(&j["suggested_model"])).collect();
        assert_eq!(got, [SONNET, SONNET, "claude_code:claude-opus-5-6", "codex:gpt-6"]);
        let mut jobs = vec![job(OPUS)];
        suggest_lighter(&mut jobs, |_| false);
        assert_eq!(jobs[0]["suggested_model"], OPUS, "this PC has no Sonnet");
    }

    #[test]
    fn the_dash_c_repo_is_a_host_path_the_box_maps() {
        let argv = ls_files_argv("/sbx/work/repo");
        assert_eq!((argv[ROOT_AT - 1].as_str(), argv[ROOT_AT].as_str()), ("-C", "/sbx/work/repo"));
    }

    fn plan() -> Value {
        json!({"id": "p", "title": "Ship", "chat_id": "lead", "nodes": [
            {"id": "a", "content": "A", "body_markdown": "Files: `src/x.py`, `docs/**`\nHands over: `src/x.py` → B", "children": [
                {"id": "a1", "content": "one", "body_markdown": "Files: `lib/y.py`"}]},
            {"id": "b", "content": "B", "body_markdown": "Files: `src/x.py`", "children": [
                {"id": "b1", "content": "two", "body_markdown": "", "after": ["a1"]}]},
            {"id": "c", "content": "C", "body_markdown": "Files: docs/readme.md", "children": [
                {"id": "c1", "content": "three", "body_markdown": ""}]},
        ]})
    }

    #[test]
    fn a_big_plan_with_its_own_files_per_section_is_suggested_as_a_swarm() {
        let sec = |name: &str, files: &str| json!({"content": name, "body_markdown": format!("Files: {files}"), "children": [{"content": "go"}]});
        let plan = json!({"title": "Shop", "nodes": [sec("Verse: combat", "`Content/Verse/**`"), sec("UI: HUD", "Content/UI/**"), sec("Tester", "tests/**")]});
        let out = suggest_swarm(&plan).expect("a suggestion");
        assert_eq!((out["agents"].clone(), out["ask"].clone()), (json!(3), json!("Run this as a swarm of 3?")));
        assert_eq!(out["routes"][0]["profile"], "verse-coder");
        assert!(s(&out["call"]).starts_with(r#"ducky_swarm_create(goal="Shop", jobs=[{"name": "Verse: combat", "kind": "verse""#), "{}", out["call"]);
        let overlap = json!({"nodes": [sec("A", "src/**"), sec("B", "src/**"), sec("C", "docs/**")]});
        assert!(suggest_swarm(&overlap).is_none());
        assert!(suggest_swarm(&json!({"nodes": [sec("A", "a"), sec("B", "b")]})).is_none(), "2 sections and 2 steps is small");
    }

    #[test]
    fn a_files_line_reads_as_its_paths() {
        assert_eq!(files_in("x\n**Files:** `a/b.py` (new), `c/**`\n"), vec!["a/b.py", "c/**"]);
        assert_eq!(files_in("Files: a.py, b.rs and c/d"), vec!["a.py", "b.rs", "c/d"]);
        assert!(files_in("nothing").is_empty());
    }

    #[test]
    fn a_short_path_is_made_the_one_repo_path_ending_with_it() {
        let files = vec!["ducky_app/terminal/x.py".to_string(), "ducky_app/terminal/y.py".to_string(), "a/z.py".to_string(), "b/z.py".to_string()];
        assert_eq!(resolve_path("terminal/x.py", Some(&files)), ("ducky_app/terminal/x.py".into(), String::new()));
        assert_eq!(resolve_path("terminal/**", Some(&files)), ("ducky_app/terminal/**".into(), String::new()));
        assert_eq!(resolve_path("z.py", Some(&files)).1, "z.py: 2 repo paths end with it; kept as written");
        assert_eq!(resolve_path("./q.py", None), ("q.py".into(), String::new()));
    }

    #[test]
    fn an_overlap_counts_unless_it_is_handed_over_after_the_giver() {
        let env = Env::new(Vec::<String>::new(), "");
        let found = plan_overlaps(&env, &plan(), None);
        // A gives src/x.py to B, and B's step waits for A's last: only the docs overlap is left.
        assert_eq!(found, vec![json!({"a": "A", "b": "C", "path": "docs/readme.md"})]);
    }

    #[test]
    fn a_label_line_is_replaced_or_added() {
        assert_eq!(set_line("Why\n**Model:** x", "Model", "y"), "Why\nModel: y");
        assert_eq!(set_line("", "Files", "`a`"), "Files: `a`");
        assert_eq!(set_line("Why", "Muted", "C:\\1"), "Why\nMuted: C:\\1");
    }

    #[test]
    fn a_sections_account_and_thinking_lines_reach_its_seat_and_its_row() {
        let sec = |body: &str| json!({"nodes": [{"id": "a", "content": "A", "body_markdown": body, "children": [{"id": "a1", "content": "one"}]}]});
        let tree = swarm::seats_from_plan(&sec("Files: `src/**`\n**Model:** claude_code:opus\n**Thinking:** high\n**Account:** `Account 2`"));
        assert_eq!((tree[0]["account"].clone(), tree[0]["model"].clone()), (json!("Account 2"), json!("claude_code:opus")));
        let row = seat_row(&tree[0]);
        assert_eq!((&row["account"], &row["thinking"], &tree[0]["thinking"]), (&json!("Account 2"), &json!("high"), &json!("high")));
        let plain = swarm::seats_from_plan(&sec("Files: `src/**`"));
        for name in ["account", "thinking"] {
            assert_eq!((plain[0].get(name), seat_row(&plain[0]).get(name)), (None, None), "no line: as before");
            assert!(is_plan_edit(json!({"seat": "A", name: "auto"}).as_object().unwrap()));
        }
        let jobs = normalize_jobs(&json!([{"name": "Shop", "account": " auto ", "thinking": " low "}, {"name": "HUD"}]), None, None, "");
        assert_eq!((&jobs[0]["account"], &jobs[0]["thinking"]), (&json!("auto"), &json!("low")));
        assert_eq!((jobs[1].get("account"), jobs[1].get("thinking")), (None, None));
    }

    #[test]
    fn the_repo_line_names_a_known_project() {
        let p = json!({"overview": "Repo: `c:/work/App/sub/`", "nodes": []});
        assert_eq!(plan_repo(&p, &["C:/Work/App".to_string()]), "C:/Work/App/sub");
        assert_eq!(plan_repo(&p, &["D:/Else".to_string()]), "");
    }

    #[test]
    fn a_big_reply_is_cut_to_its_seat_rows() {
        let mut preview = plan_preview(&plan());
        preview["schedule"] = plan_schedule(&plan());
        assert_eq!(schedule_error(&preview["schedule"], "confirm"), None);
        let looped = json!({"nodes": [{"id": "a", "content": "A", "children": [{"id": "a1", "content": "one", "after": ["b1"]}]}, {"id": "b", "content": "B", "children": [{"id": "b1", "content": "two", "after": ["a1"]}]}]});
        assert_eq!(
            schedule_error(&plan_schedule(&looped), "launch").as_deref(),
            Some("The plan's schedule can't run yet: Steps wait for each other (one → two → one): take one of them out of an `after`. Fix the plan, then launch again.")
        );
        let mut out = card("needs_confirm", &preview);
        out["next"] = json!("x".repeat(9000));
        let small = reply_for(out, false);
        assert_eq!(small["seats"].as_array().map(Vec::len), Some(3));
        // The schedule review stays in the short reply: it is what the lead acts on.
        assert_eq!((&small["schedule"]["seats"], &small["schedule"]["starts"]), (&json!(3), &json!(2)), "B waits for a1");
        assert_eq!(small["seats"][0], json!({"name": "A", "profile": "developer", "model": "", "coding_agent": "", "lane_count": 2, "steps": 1}));
        assert_eq!(slug(2, "Tools & Tests!"), "2-tools-tests");
    }

    #[test]
    fn every_way_to_wait_becomes_after_in_the_plan() {
        let sec = |id: &str, body: &str, after: Value| json!({"id": id, "content": format!("The {id}"), "body_markdown": body, "after": after,
            "children": [{"id": format!("{id}1"), "content": "Step", "status": "pending", "children": []}]});
        let plan = json!({"nodes": [
            sec("build", "Files: `a/**`", json!([])),
            sec("docs", "Files: `b/**`\nStart after: `build1`", json!(["x"])),
            {"id": "g", "content": "Tests", "body_markdown": "Start after: The build", "children": [sec("unit", "Start after: docs1", json!([])), sec("live", "", json!(["build"]))]},
        ]});
        let tree = swarm::seats_from_plan(&plan);
        let rows = missing_after(&plan, &tree, &section_ids(&tree));
        let row = |id: &str, after: &[&str]| (id.to_string(), after.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        // A group's wait is each of its seats'; a seat may be named by its title; what is there already isn't written again.
        assert_eq!(rows, [row("docs", &["x", "build1"]), row("unit", &["build", "docs1"])]);
        let wrong = json!({"nodes": [sec("docs", "Start after: nowhere", json!([]))]});
        let tree = swarm::seats_from_plan(&wrong);
        assert_eq!(missing_after(&wrong, &tree, &section_ids(&tree)), [row("docs", &["nowhere"])], "the plan refuses it with its name");
        // Two sections that wait for each other by their lines: refused before a chat is made.
        let looped = json!({"nodes": [sec("a", "Files: `a/**`\nStart after: b1", json!([])), sec("b", "Files: `b/**`\nStart after: a1", json!([]))]});
        assert!(schedule_error(&plan_schedule(&looped), "launch").is_some());
    }

    #[test]
    fn the_links_a_preview_draws_are_saved_with_real_ids() {
        let seat = |name: &str, id: &str, after: Value, steps: Value| json!({"name": name, "sub_plan": {"id": id, "after": after, "steps": steps}});
        let tree = [
            seat("Integrator", "sec_i", json!([]), json!([{"content": "Pin"}, {"content": "Wire", "after": ["App lead#1", "App lead#9"]}])),
            json!({"group": "App", "start_after": "Integrator#1", "seats": [seat("App lead", "sec_a", json!(["Integrator#1"]), json!([{"content": "Build"}]))], "groups": []}),
        ];
        let ids = HashMap::from([("Integrator", "sec_i"), ("Integrator#1", "i1"), ("Integrator#2", "i2"), ("App lead", "sec_a"), ("App lead#1", "a1")].map(|(k, v)| (k.to_string(), v.to_string())));
        let plan = json!({"nodes": [{"id": "sec_i", "children": [{"id": "i1"}, {"id": "i2"}]}, {"id": "sec_a", "children": [{"id": "a1"}]}]});
        let rows = missing_after(&plan, &tree, &ids);
        // "App lead#9" was cut from the preview: its link goes with it.
        assert_eq!(rows, [("i2".to_string(), vec!["a1".to_string()]), ("sec_a".to_string(), vec!["i1".to_string()])]);
    }

    #[test]
    fn a_launch_keeps_only_planned_unassigned_sections_and_their_groups() {
        let sec = |id: &str, planned: &str, assignee: &str| json!({"id": id, "content": id, "planned_assignee": planned, "assignee": assignee, "body_markdown": "Files: `src/a/**`", "children": [{"id": format!("{id}1"), "content": "go"}]});
        let plan = json!({"nodes": [
            sec("api", "developer", ""),
            sec("taken", "developer", "c9"),
            sec("loose", "", ""),
            {"id": "g", "content": "Art", "children": [sec("mesh", "chat-7", ""), sec("tex", "", "")]},
            {"id": "h", "content": "Empty", "children": [sec("x", "", "")]},
        ]});
        let kept = keep_planned(swarm::seats_from_plan(&plan), &HashSet::from(["chat-7".to_string()]));
        let names: Vec<String> = walk_seats(&kept).iter().map(|x| s(&x["name"])).collect();
        assert_eq!(names, ["api", "mesh"]);
        assert_eq!((kept[0]["profile"].clone(), kept[0].get("existing").cloned()), (json!("developer"), None));
        assert_eq!(kept[1]["seats"][0]["existing"], "chat-7", "a planned chat joins as it is");
        assert_eq!(walk_groups(&kept).len(), 1, "a group with no planned section is left out");
    }

    #[tokio::test]
    async fn a_closed_section_gets_no_chat_and_an_assigned_one_keeps_its_owner() {
        let dir = std::env::temp_dir().join(format!("ducky-taken-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        for doc in [json!({"id": "by-hand", "title": "Mine", "folder_id": ""}), json!({"id": "old", "title": "Old", "folder_id": ARCHIVE})] {
            save_doc(&api, doc, None).await.unwrap();
        }
        let sec = |id: &str, status: &str, step: &str, assignee: &str| json!({"id": id, "content": id, "status": status, "assignee": assignee, "planned_assignee": "developer", "children": [{"id": format!("{id}1"), "content": "go", "status": step}]});
        let plan = json!({"nodes": [
            sec("open", "pending", "pending", ""), sec("off", "cancelled", "pending", ""), sec("done", "completed", "completed", ""),
            sec("mine", "pending", "pending", "by-hand"), sec("left", "pending", "pending", "old"), sec("gone", "pending", "pending", "deleted"),
            {"id": "g", "content": "Art", "status": "cancelled", "children": [sec("mesh", "pending", "pending", "")]},
        ]});
        let names = |tree: &[Value]| walk_seats(tree).iter().map(|x| s(&x["name"])).collect::<Vec<_>>();
        let open = open_seats(&plan);
        assert_eq!(names(&open), ["open", "mine", "left", "gone"], "a cancelled group takes its seats along");
        assert_eq!(plan_preview(&plan)["agents"], 4);
        assert_eq!(taken(&api, &walk_seats(&open)).await, HashSet::from(["mine".to_string()]), "an archived or deleted owner frees its section");
        assert_eq!(names(&keep_planned(open, &HashSet::new())), ["open"], "a launch leaves every assigned one");
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[test]
    fn a_plan_in_another_repo_anchors_its_relative_lanes_there() {
        let mut tree = vec![json!({"name": "A", "paths": ["src/**", "./docs/a.md", "D:/x/y.rs"]})];
        anchor_in_repo(&mut tree, "C:/Repo/", "C:/Isle");
        assert_eq!(tree[0]["paths"], json!(["C:/Repo/src/**", "C:/Repo/docs/a.md", "D:/x/y.rs"]));
        anchor_in_repo(&mut tree, "c:/isle", "C:/Isle");
        assert_eq!(tree[0]["paths"][0], "C:/Repo/src/**", "the open project anchors nothing");
    }
}
