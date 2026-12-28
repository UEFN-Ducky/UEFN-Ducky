//! Swarms (`tools/panel/swarm_build.py`): the record at `.ducky/swarms/<id>/swarm.json` (its
//! `Hands over:` rows and the seats waiting on a step), the lead's plan read as a swarm tree
//! with `ducky_swarm_create`'s checks (all seats or none), and seating what waits on a step.
//!
//! The tools seat builds a swarm with [`seats_from_plan`] then [`validate`]; a plan save
//! seats the waiting ones with [`on_step_completed`].

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::seats;
use crate::agent::plans::tree::{has_open_steps, nodes_of, path_to};
use crate::agent::turn::state::RUNS;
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
        let mut out = json!({
            "name": name, "job": name, "kind": "", "profile": profile, "model": plain(&line(&body, "Model")),
            "planned_assignee": planned, "assignee": s(&sec["assignee"]).trim(), "paths": files, "handover": handover,
            "start_after": plain(&line(&body, "Start after")),
            "sub_plan": {"id": s(&sec["id"]), "title": name, "done": 0, "total": steps.len(), "steps": steps},
        });
        for (name, label) in [("thinking", "Thinking"), ("account", "Account")] {
            let said = plain(&line(&body, label));
            if !said.is_empty() {
                out[name] = json!(said);
            }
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

/// `PanelSwarmApi.ping`: the seat's first turn.
/// Hand-off: agent/turn — a public start of a chat's turn with a message (Python's
/// `run_message_and_wait` through the seat queue). Until it exists the check waits as the
/// seat's next turn's text, and the seat counts as started: its sub plan's assignment
/// (`plan_assignment_changed`) is what wakes it.
fn start_seat(conv_id: &str, text: &str) -> Result<(), String> {
    RUNS.queue_pending(conv_id, text);
    Ok(())
}

/// What seating the waiting ones did: the seats started, and each sub plan to assign to
/// its new chat (`(node id, chat id)`); the caller writes those into the plan it holds.
#[derive(Debug, Default, PartialEq)]
pub struct Seated {
    pub started: Vec<String>,
    pub assign: Vec<(String, String)>,
    /// Why a seat was not made ("" = every one was). Those before it stand all the same.
    pub failed: String,
}

/// A section that still needs a chat of its own: a step to do, and nobody assigned.
fn needs_chat(plan: &Value, section_id: &str) -> bool {
    has_open_steps(plan, section_id) && path_to(nodes_of(plan), section_id).last().is_some_and(|section| !truthy(&section["assignee"]))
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

/// `PanelSwarmApi.invite` (`ducky_group_invite` as an agent): the new chat's id.
async fn invite(api: &Api, group_id: &str, seat: &Value) -> Result<String, String> {
    let profile = s(&seat["profile"]);
    if crate::api::chats::for_teams::agent_profile(api, &profile).await?.is_none() {
        return Err(format!("No ducky named {}. Call ducky_list_duckies to see available duckies.", repr(&json!(profile))));
    }
    let paths = list(&seat["paths"]);
    let lane = (!paths.is_empty()).then(|| Value::Array(paths));
    let res = seats::invite(api, group_id, &profile, &s(&seat["model"]), &s(&seat["thinking"]), &s(&seat["account"]), lane.as_ref(), &chat_title(seat), true).await?;
    if res["ok"] != true {
        let err = pystr(&res["error"]);
        return Err(if err.is_empty() { "group_invite failed".into() } else { err });
    }
    Ok(s(&res["member"]["member_conv_id"]))
}

/// `on_step_completed`: seat the groups and seats of `plan_id`'s swarms that wait on
/// `step_id`: invite, start, and hand each its sub plan. A section of `plan` that is off, done
/// or assigned by hand gets no chat. It stops at the first failed invite: that seat and those
/// after it keep waiting, and the ones made leave the record, so no later save makes them twice.
/// ponytail: a waiting *group* needs `group_create`, which the Rust chats API has not got yet
/// (Hand-off: api/chats — group_create): seating one fails, and the lead gets the point.
pub async fn on_step_completed(api: &Api, root: &str, plan: &Value, plan_id: &str, step_id: &str) -> Seated {
    let owned = root.to_string();
    let records = tokio::task::spawn_blocking(move || read_records(&owned)).await.unwrap_or_default();
    let mut done = Seated::default();
    for mut record in records {
        if s(&record["plan_id"]) != plan_id {
            continue;
        }
        let (due, mut left): (Vec<Value>, Vec<Value>) = list(&record["waiting"]).into_iter().partition(|w| s(&w["after"]) == step_id);
        if due.is_empty() {
            continue;
        }
        let mut ready = Vec::new();
        for w in due {
            let sections = match w.get("group") {
                Some(group) => walk_seats(std::slice::from_ref(group)),
                None => vec![&w["seat"]],
            };
            if !sections.iter().any(|seat| needs_chat(plan, &s(&seat["sub_plan"]["id"]))) {
                continue;
            }
            if !done.failed.is_empty() {
                left.push(w);
                continue;
            }
            let made = if w.get("group").is_some() {
                Err(format!("seating the waiting group {} needs group_create, which this backend does not have yet", repr(&w["group"]["group"])))
            } else {
                invite(api, &s(&w["group_id"]), &w["seat"]).await
            };
            let cid = match made {
                Ok(cid) => cid,
                Err(err) => {
                    done.failed = err;
                    left.push(w);
                    continue;
                }
            };
            let mut seat = w["seat"].clone();
            seat["conv_id"] = json!(cid);
            seat["created"] = json!(true);
            seat["start_after"] = json!("");
            ready.push(seat);
        }
        record["waiting"] = json!(left);
        // `_start_seats` and `_settle`.
        for seat in &mut ready {
            let cid = s(&seat["conv_id"]);
            match start_seat(&cid, &ping_text(seat)) {
                Ok(()) => {
                    done.assign.push((s(&seat["sub_plan"]["id"]), cid));
                    seat["status"] = json!("assigned");
                    if let Some(row) = seat.as_object_mut() {
                        row.shift_remove("error");
                    }
                    done.started.push(s(&seat["name"]));
                }
                Err(err) => {
                    let by = if s(&seat["model"]).is_empty() { s(&seat["profile"]) } else { s(&seat["model"]) };
                    seat["status"] = json!("seat_failed");
                    seat["error"] = json!(format!("{} ({by}): didn't start ({err}) · Swap model", s(&seat["name"])));
                }
            }
        }
        let (owned, rec) = (root.to_string(), record.clone());
        // Unwritten, the sections just assigned still keep a later save from seating them twice.
        if let Err(err) = tokio::task::spawn_blocking(move || write_record(&owned, &rec)).await.map_err(|e| e.to_string()).flatten() {
            done.failed = err;
        }
        if !done.failed.is_empty() {
            break;
        }
    }
    done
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

    #[tokio::test]
    async fn a_failed_start_makes_no_second_chat_and_a_cancelled_or_taken_section_none() {
        let dir = std::env::temp_dir().join(format!("ducky-seated-{}", crate::api::uuid4()));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.join("store"))), std::collections::HashMap::new());
        let (repo, who) = (api.repos.chats().await.unwrap(), api.repos.who().await.unwrap());
        repo.folders_replace(who, "_no_project".into(), vec![json!({"id": "f-hub", "name": "Kit", "parent_id": "", "group_hub_id": "hub"})]).await.unwrap();
        for doc in [
            json!({"id": "lead", "title": "Lead", "folder_id": ""}),
            json!({"id": "hub", "title": "Kit", "folder_id": "f-hub", "is_group": true, "leader_conv_id": "lead", "group_members": []}),
        ] {
            super::super::tools::save_doc(&api, doc, None).await.unwrap();
        }
        let root = dir.join("isle").to_string_lossy().to_string();
        let waits = |id: &str, profile: &str| json!({"after": "a1", "group_id": "hub", "seat": {"name": id, "profile": profile, "model": "", "paths": [], "outputs": "out", "sub_plan": {"id": id, "title": id}}});
        let waiting = [waits("off", "developer"), waits("taken", "developer"), waits("docs", "developer"), waits("bad", "no-such-ducky"), waits("after", "developer")];
        write_record(&root, &json!({"id": "x", "dir": ".ducky/swarms/x", "plan_id": "p", "waiting": waiting})).unwrap();
        let section = |id: &str, status: &str, assignee: &str| json!({"id": id, "content": id, "status": status, "assignee": assignee, "children": [{"id": format!("{id}1"), "content": "go", "status": "pending"}]});
        let mut plan = json!({"nodes": [section("off", "cancelled", ""), section("taken", "pending", "by-hand"), section("docs", "pending", ""), section("bad", "pending", ""), section("after", "pending", "")]});
        let still = || read_records(&root)[0]["waiting"].as_array().unwrap().iter().map(|w| s(&w["seat"]["name"])).collect::<Vec<_>>();
        let first = on_step_completed(&api, &root, &plan, "p", "a1").await;
        assert!(first.failed.contains("no-such-ducky"), "{first:?}");
        assert_eq!(first.assign.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["docs"], "only the section that needs one");
        assert_eq!(still(), ["bad", "after"]);
        // The step opened and finished once more, the bad ducky as it was: nobody is made twice.
        plan["nodes"][2]["assignee"] = json!(first.assign[0].1);
        let again = on_step_completed(&api, &root, &plan, "p", "a1").await;
        assert!(again.assign.is_empty() && !again.failed.is_empty(), "{again:?}");
        let members = super::super::group(&api, "hub").await.unwrap()["group_members"].as_array().unwrap().len();
        assert_eq!((members, still()), (1, vec!["bad".to_string(), "after".to_string()]));
        // The lead drops the bad one: the last seat starts, and nothing waits any more.
        plan["nodes"][3]["status"] = json!("cancelled");
        let last = on_step_completed(&api, &root, &plan, "p", "a1").await;
        assert_eq!((last.assign.len(), last.failed.as_str(), still().len()), (1, "", 0));
        let _ = tokio::fs::remove_dir_all(dir).await;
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
}
