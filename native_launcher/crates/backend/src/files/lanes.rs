//! Write lanes (`backend/workspace/lanes.py`): which project paths a group member may
//! write. A lane is a list of gitignore-style globs (ADR 0001):
//!
//! - `**` spans folders; `*` and `?` never cross `/`
//! - a bare folder (`Content/Verse/Shop`) means `Content/Verse/Shop/**`
//! - matching ignores case (UEFN projects live on Windows)
//! - `None` = unrestricted, `[]` = read-only
//! - a full path names files in another of the person's Ducky projects; one outside every
//!   project is refused
//!
//! The project list and the sandboxes folder come in as [`Env`]: Python read them from
//! module-level sources.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::paths::{normalize_rel, pyrepr};
use super::writer::{Ctx, Decision, Policy, Request};
use crate::store::pyjson::pystr;

pub const MODE_OFF: &str = "off";
pub const MODE_SHADOW: &str = "shadow";
pub const MODE_ENFORCE: &str = "enforce";
pub const POLICY_NAME: &str = "lane";
pub const GUARD_LANE_DENIED: &str = "lane_denied";
pub const LANE_KEYS: [&str; 4] = ["write_allowed", "lane_set_by", "lane_set_at", "lane_root"];

/// `current_mode`: a saved mode Ducky does not know means enforce.
pub fn mode(saved: &str) -> &'static str {
    match saved.trim().to_lowercase().as_str() {
        MODE_OFF => MODE_OFF,
        MODE_SHADOW => MODE_SHADOW,
        _ => MODE_ENFORCE,
    }
}

/// The lane mode of the settings rows. A save deletes a row that equals its default, and
/// enforce is the default: no row means enforce, never shadow.
pub fn saved_mode(settings: &Map<String, Value>) -> &'static str {
    mode(&settings.get("write_lanes_mode").map(pystr).unwrap_or_default())
}

/// The person's Ducky projects (the open one first) and the folder of every chat's sandbox.
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub roots: Vec<String>,
    pub sandboxes: String,
}

impl Env {
    pub fn new(roots: impl IntoIterator<Item = String>, sandboxes: &str) -> Self {
        let roots = roots.into_iter().filter(|r| !r.trim().is_empty()).map(|r| r.replace('\\', "/").trim_end_matches('/').to_string()).collect();
        Env { roots, sandboxes: sandboxes.replace('\\', "/").trim_end_matches('/').to_string() }
    }
}

pub fn is_abs(path: &str) -> bool {
    path.starts_with('/') || (path.len() > 1 && path.as_bytes()[1] == b':')
}

pub fn inside(path: &str, root: &str) -> bool {
    let (p, r) = (path.to_lowercase(), root.to_lowercase());
    p == r || p.starts_with(&format!("{r}/"))
}

fn wild(segment: &str) -> bool {
    segment.contains(['*', '?', '['])
}

/// `own_sandbox_rest`: the part of `full_path` below `<sandboxes>/<conv_id>/work/<worktree>/`.
pub fn own_sandbox_rest(env: &Env, conv_id: &str, full_path: &str) -> Option<String> {
    let cid = conv_id.trim();
    if cid.is_empty() || cid.contains(['/', '\\']) || cid == "." || cid == ".." || env.sandboxes.is_empty() {
        return None;
    }
    let work = format!("{}/{cid}/work", env.sandboxes);
    let p = full_path.replace('\\', "/");
    if !inside(&p, &work) || p.to_lowercase() == work.to_lowercase() {
        return None;
    }
    let (_, rest) = p[work.len() + 1..].split_once('/')?;
    (!rest.is_empty() && !rest.split('/').any(|seg| seg == "..")).then(|| rest.to_string())
}

/// `path` is the member's own scratch: in its sandbox, in no git checkout there. A lane splits
/// a project's files between members; nobody else writes in this folder. Looks at the disk
/// only for a path in that sandbox.
fn own_scratch(env: &Env, conv_id: &str, path: &str, other_project: &str) -> bool {
    let cid = conv_id.trim();
    if cid.is_empty() || cid.contains(['/', '\\']) || cid == "." || cid == ".." || env.sandboxes.is_empty() {
        return false;
    }
    let p = path.replace('\\', "/");
    let full = if is_abs(&p) { p } else { format!("{}/{}", other_project.replace('\\', "/").trim_end_matches('/'), normalize_rel(&p)) };
    let own = format!("{}/{cid}", env.sandboxes);
    if !inside(&full, &own) || full.len() <= own.len() || full.split('/').any(|seg| seg == "..") {
        return false;
    }
    !Path::new(&full).ancestors().take_while(|dir| dir.as_os_str().len() > own.len()).any(|dir| dir.join(".git").exists())
}

/// A lane glob relative to its project (a full-path glob loses its project's root).
fn project_relative(env: &Env, glob: &str) -> Option<String> {
    if !is_abs(glob) {
        return Some(glob.to_string());
    }
    let mut roots = env.roots.clone();
    roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
    roots.iter().find(|root| inside(glob, root) && glob.to_lowercase() != root.to_lowercase()).map(|root| glob[root.len() + 1..].to_string())
}

/// `normalize_glob`: one lane pattern in its canonical form, or why it is unsafe.
pub fn normalize_glob(env: &Env, pattern: &str) -> Result<String, String> {
    let mut p = pattern.trim().replace('\\', "/");
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_string();
    }
    if p.is_empty() {
        return Err("empty lane pattern".into());
    }
    if p.split('/').any(|seg| seg == "..") {
        return Err(format!("lane pattern must not contain '..': {}", pyrepr(pattern)));
    }
    let absolute = is_abs(&p);
    let mut p = p.trim_end_matches('/').to_string();
    while p.contains("//") {
        p = p.replace("//", "/");
    }
    let p = p.split('/').filter(|seg| *seg != ".").collect::<Vec<_>>().join("/");
    if p.is_empty() {
        return Err("empty lane pattern".into());
    }
    let mut p = p;
    if absolute {
        if p.get(1..2) == Some(":") {
            p = format!("{}{}", p[..1].to_uppercase(), &p[1..]);
        }
        let kept = p.split('/').take_while(|seg| !wild(seg)).collect::<Vec<_>>().join("/");
        if !env.roots.iter().any(|root| inside(&kept, root)) {
            return Err(format!("lane pattern must be project-relative or inside one of your Ducky projects: {}", pyrepr(pattern)));
        }
    }
    let last = p.rsplit('/').next().unwrap_or_default();
    if !wild(&p) && !last.contains('.') {
        p = format!("{p}/**");
    }
    Ok(p)
}

/// `normalize_lane`: null stays None (unrestricted); a string splits on new lines and
/// commas; the globs come back deduplicated and sorted.
pub fn normalize_lane(env: &Env, patterns: &Value) -> Result<Option<Vec<String>>, String> {
    let raw: Vec<String> = match patterns {
        Value::Null => return Ok(None),
        Value::String(text) => text.split(['\n', ',']).map(str::to_string).collect(),
        Value::Array(items) => items.iter().map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_string)).collect(),
        other => return Err(format!("lane must be a list of globs, not {other}")),
    };
    let mut out: Vec<String> = Vec::new();
    for item in raw.iter().filter(|item| !item.trim().is_empty()) {
        let norm = normalize_glob(env, item)?;
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    out.sort();
    Ok(Some(out))
}

fn translate(pattern: &str) -> String {
    let segments: Vec<&str> = pattern.split('/').collect();
    let mut out = String::new();
    for (i, seg) in segments.iter().enumerate() {
        let last = i == segments.len() - 1;
        if *seg == "**" {
            out.push_str(if last { ".*" } else { "(?:[^/]+/)*" });
            continue;
        }
        for ch in seg.chars() {
            match ch {
                '*' => out.push_str("[^/]*"),
                '?' => out.push_str("[^/]"),
                other => out.push_str(&regex::escape(&other.to_string())),
            }
        }
        if !last {
            out.push('/');
        }
    }
    out
}

static COMPILED: LazyLock<Mutex<HashMap<String, Regex>>> = LazyLock::new(Default::default);

/// `compile_glob`: a folder glob also matches the folder itself (its rename or delete).
pub fn compile_glob(env: &Env, pattern: &str) -> Result<Regex, String> {
    let norm = normalize_glob(env, pattern)?;
    if let Some(hit) = COMPILED.lock().unwrap_or_else(|e| e.into_inner()).get(&norm) {
        return Ok(hit.clone());
    }
    let mut body = translate(&norm);
    if let Some(head) = norm.strip_suffix("/**") {
        body = format!("(?:{body})|(?:{})", translate(head));
    }
    let compiled = Regex::new(&format!("(?i)^(?:{body})$")).map_err(|err| err.to_string())?;
    COMPILED.lock().unwrap_or_else(|e| e.into_inner()).insert(norm, compiled.clone());
    Ok(compiled)
}

/// `match`. A pattern that can never be safe matches nothing.
pub fn matches(env: &Env, pattern: &str, rel_path: &str) -> bool {
    compile_glob(env, pattern).is_ok_and(|re| re.is_match(&normalize_rel(rel_path)))
}

pub fn any_match(env: &Env, patterns: &[String], rel_path: &str) -> bool {
    patterns.iter().any(|p| matches(env, p, rel_path))
}

pub fn literal_prefix(norm: &str) -> String {
    norm.split('/').take_while(|seg| !wild(seg)).collect::<Vec<_>>().join("/")
}

fn is_dir_glob(norm: &str) -> bool {
    norm.ends_with("/**")
}

fn is_exact_file(norm: &str) -> bool {
    !wild(norm)
}

fn has_mid_wildcard(norm: &str) -> bool {
    let segments: Vec<&str> = norm.split('/').collect();
    let head = &segments[..segments.len() - 1];
    head.iter().any(|seg| *seg != "**" && wild(seg)) || head.contains(&"**")
}

fn is_prefix(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    a == b || a.is_empty() || b.starts_with(&format!("{a}/"))
}

/// `overlap`: how two lane patterns collide (identical | contains | matches | maybe).
/// The first three are errors; maybe needs `force`.
pub fn overlap(env: &Env, a: &str, b: &str) -> Result<Option<&'static str>, String> {
    let (na, nb) = (normalize_glob(env, a)?, normalize_glob(env, b)?);
    if na.to_lowercase() == nb.to_lowercase() {
        return Ok(Some("identical"));
    }
    let (pa, pb) = (literal_prefix(&na), literal_prefix(&nb));
    let related = !pa.is_empty() && !pb.is_empty() && (is_prefix(&pa, &pb) || is_prefix(&pb, &pa));
    let plain_a = is_dir_glob(&na) && !has_mid_wildcard(&na);
    let plain_b = is_dir_glob(&nb) && !has_mid_wildcard(&nb);
    Ok(if plain_a && plain_b && related
        || plain_a && is_exact_file(&nb) && is_prefix(&pa, &pb)
        || plain_b && is_exact_file(&na) && is_prefix(&pb, &pa)
    {
        Some("contains")
    } else if is_exact_file(&na) && matches(env, &nb, &na) || is_exact_file(&nb) && matches(env, &na, &nb) {
        Some("matches")
    } else if (has_mid_wildcard(&na) || has_mid_wildcard(&nb)) && related {
        Some("maybe")
    } else {
        None
    })
}

/// A roster lane as stored: null = unrestricted, a list of globs otherwise.
pub fn stored_lane(value: Option<&Value>) -> Option<Vec<String>> {
    value?.as_array().map(|items| items.iter().map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_string)).collect())
}

/// `check_lane_set`: every pair of members' lanes in one group, in roster order.
pub fn check_lane_set(env: &Env, lanes: &[(String, Option<Vec<String>>)]) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    let items: Vec<(&String, &Vec<String>)> = lanes.iter().filter_map(|(member, lane)| lane.as_ref().filter(|lane| !lane.is_empty()).map(|lane| (member, lane))).collect();
    for (i, (ma, la)) in items.iter().enumerate() {
        for (mb, lb) in &items[i + 1..] {
            for ga in *la {
                for gb in *lb {
                    if let Some(kind) = overlap(env, ga, gb)? {
                        let text = format!("{ma}: {ga} overlaps {mb}: {gb} ({kind})");
                        if kind == "maybe" { warnings.push(text) } else { errors.push(text) }
                    }
                }
            }
        }
    }
    Ok((errors, warnings))
}

/// `group_check_lane` on a group's roster: the lane editor's dry run, as the panel gets it.
pub fn check_answer(env: &Env, members: &[Map<String, Value>], member_conv_id: &str, write_allowed: &Value) -> Value {
    let refused = |err: String| json!({"ok": false, "errors": [err], "warnings": [], "normalized": null});
    let lane = match normalize_lane(env, write_allowed) {
        Ok(lane) => lane,
        Err(err) => return refused(err),
    };
    // Python's dict: a later row of the same member replaces the earlier, in first place.
    let mut proposed: Vec<(String, Option<Vec<String>>)> = Vec::new();
    let mut put = |id: String, lane: Option<Vec<String>>| match proposed.iter_mut().find(|(at, _)| *at == id) {
        Some(slot) => slot.1 = lane,
        None => proposed.push((id, lane)),
    };
    for member in members {
        put(member.get("member_conv_id").and_then(Value::as_str).unwrap_or_default().to_string(), stored_lane(member.get("write_allowed")));
    }
    put(member_conv_id.trim().to_string(), lane.clone());
    match check_lane_set(env, &proposed) {
        Ok((errors, warnings)) => json!({"ok": errors.is_empty(), "normalized": lane, "errors": errors, "warnings": warnings}),
        Err(err) => refused(err),
    }
}

/// `lane_set_view`: schema `lane_set/1` for a roster.
pub fn lane_set_view(group_id: &str, members: &[Map<String, Value>]) -> Value {
    let mut lanes = Map::new();
    for member in members {
        let conv_id = member.get("member_conv_id").and_then(Value::as_str).unwrap_or_default().trim();
        if conv_id.is_empty() {
            continue;
        }
        let mut row = Map::new();
        row.insert("write_allowed".into(), member.get("write_allowed").cloned().unwrap_or(Value::Null));
        for key in ["name", "ducky_name", "lane_set_by"] {
            if let Some(value) = member.get(key).and_then(Value::as_str).filter(|v| !v.is_empty()) {
                row.insert(if key == "lane_set_by" { "set_by" } else { key }.into(), json!(value));
            }
        }
        if let Some(at) = member.get("lane_set_at").filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|at| *at != 0.0) {
            row.insert("set_at".into(), json!(at));
        }
        lanes.insert(conv_id.into(), Value::Object(row));
    }
    json!({"schema_version": 1, "group_id": group_id, "lanes": lanes})
}

/// `set_member_lane`: the roster with the member's lane set, and its warnings.
pub fn set_member_lane(env: &Env, members: &[Map<String, Value>], member_conv_id: &str, write_allowed: &Value, set_by: &str, now: f64, force: bool) -> Result<(Vec<Map<String, Value>>, Vec<String>), String> {
    let lane = normalize_lane(env, write_allowed)?;
    let mid = member_conv_id.trim();
    let id = |m: &Map<String, Value>| m.get("member_conv_id").and_then(Value::as_str).unwrap_or_default().to_string();
    if !members.iter().any(|m| id(m) == mid) {
        return Err("Member not in this group".into());
    }
    // A dict in Python: a second row of one member replaces the first's lane in place.
    let mut proposed: Vec<(String, Option<Vec<String>>)> = Vec::new();
    for m in members {
        let lane_of = if id(m) == mid { lane.clone() } else { stored_lane(m.get("write_allowed")) };
        match proposed.iter_mut().find(|(who, _)| *who == id(m)) {
            Some(row) => row.1 = lane_of,
            None => proposed.push((id(m), lane_of)),
        }
    }
    let (errors, warnings) = check_lane_set(env, &proposed)?;
    if !errors.is_empty() {
        return Err(format!("Lane overlaps another member's lane: {}", errors.join("; ")));
    }
    if !warnings.is_empty() && !force {
        return Err(format!("Lane may overlap another member's lane (pass force=true to accept): {}", warnings.join("; ")));
    }
    // The project open now is the one this lane's relative globs mean, for good.
    let relative = lane.as_ref().is_some_and(|lane| !lane.is_empty() && lane.iter().any(|g| !is_abs(g)));
    let lane_root = if relative { env.roots.first().cloned().unwrap_or_default() } else { String::new() };
    let rows = members
        .iter()
        .map(|m| {
            let mut row = m.clone();
            if id(m) == mid {
                row.insert("write_allowed".into(), json!(lane));
                row.insert("lane_set_by".into(), json!(set_by));
                row.insert("lane_set_at".into(), json!(now));
                row.insert("lane_root".into(), json!(lane_root));
            }
            row
        })
        .collect();
    Ok((rows, warnings))
}

/// `anchor_lane`: relative globs made full paths under the team's project, so they mean
/// the same files whichever project is selected.
pub fn anchor_lane(env: &Env, lane: Option<&[String]>, root: &str) -> Option<Vec<String>> {
    let lane = lane?;
    let r = root.replace('\\', "/").trim_end_matches('/').to_string();
    if r.is_empty() || !env.roots.iter().any(|known| known.to_lowercase() == r.to_lowercase()) {
        return Some(lane.to_vec());
    }
    Some(lane.iter().map(|g| if is_abs(g) { g.clone() } else { format!("{r}/{g}") }).collect())
}

fn set_at(row: &Map<String, Value>) -> f64 {
    match row.get("lane_set_at") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => 0.0,
    }
}

/// `keep_stored_lanes`: rows about to be saved, each member's lane fields from the newer
/// copy (the stored one on a tie). `setting` = members whose lane this save sets.
pub fn keep_stored_lanes(incoming: &[Value], stored: &[Value], setting: &[&str]) -> Vec<Value> {
    let id = |row: &Map<String, Value>| row.get("member_conv_id").map(|v| if v.is_string() { v.as_str().unwrap_or_default().to_string() } else if v.is_null() { String::new() } else { v.to_string() }).unwrap_or_default();
    let by_id: HashMap<String, &Map<String, Value>> = stored.iter().filter_map(Value::as_object).map(|row| (id(row), row)).collect();
    incoming
        .iter()
        .map(|row| {
            let Some(fields) = row.as_object() else { return row.clone() };
            let mid = id(fields);
            match by_id.get(&mid).filter(|_| !mid.is_empty()) {
                Some(old) if !setting.contains(&mid.as_str()) && set_at(fields) <= set_at(old) => {
                    let mut merged = fields.clone();
                    for key in LANE_KEYS {
                        merged.insert(key.into(), old.get(key).cloned().unwrap_or(Value::Null));
                    }
                    Value::Object(merged)
                }
                _ => row.clone(),
            }
        })
        .collect()
}

/// `in_lane`: relative globs cover the open project; full-path globs cover the file's
/// full path in whichever project holds it; in the member's own sandbox worktrees the
/// same patterns cover the path below the worktree.
pub fn in_lane(env: &Env, lane: &[String], path: &str, other_project: &str, conv_id: &str) -> bool {
    let rel: Vec<String> = lane.iter().filter(|g| !is_abs(g)).cloned().collect();
    let full_globs: Vec<&String> = lane.iter().filter(|g| is_abs(g)).collect();
    let p = path.replace('\\', "/");
    if other_project.is_empty() && !is_abs(&p) && any_match(env, &rel, &p) {
        return true;
    }
    let other = other_project.replace('\\', "/").trim_end_matches('/').to_string();
    if !conv_id.is_empty() && (!other_project.is_empty() || is_abs(&p)) {
        let full = if is_abs(&p) { p.clone() } else { format!("{other}/{}", normalize_rel(&p)) };
        if let Some(rest) = own_sandbox_rest(env, conv_id, &full) {
            return lane.iter().filter_map(|g| project_relative(env, g)).any(|relative| !relative.is_empty() && matches(env, &relative, &rest));
        }
    }
    if full_globs.is_empty() {
        return false;
    }
    let full = if is_abs(&p) {
        p
    } else {
        let root = if other_project.is_empty() { env.roots.first().cloned().unwrap_or_default() } else { other };
        if root.is_empty() {
            return false;
        }
        format!("{root}/{}", normalize_rel(&p))
    };
    // A glob whose project left the list covers nothing now.
    full_globs.iter().any(|g| compile_glob(env, g).is_ok_and(|re| re.is_match(&full)))
}

/// `denial_text`.
pub fn denial_text(path: &str, lane: &[String], leader_conv_id: &str) -> String {
    let shown = if lane.is_empty() { "(read-only)".to_string() } else { lane.join(", ") };
    let leader = if leader_conv_id.is_empty() { String::new() } else { format!(" (leader chat {leader_conv_id})") };
    format!(
        "Out of lane: \"{path}\" is not in your write lane [{shown}]. Only the group leader{leader} or the user can widen it — ask in the group chat or continue inside your lane. Do not retry this path."
    )
}

/// `LanePolicy`: deny (enforce) or flag (shadow) writes outside the caller's lane.
/// `ctx.lane` is the member's lane, already resolved from the group roster.
pub struct LanePolicy {
    pub mode: String,
    pub env: Env,
}

impl Policy for LanePolicy {
    fn name(&self) -> &str {
        POLICY_NAME
    }

    fn check(&self, request: &Request) -> Decision {
        let Some(ctx) = request.ctx.as_ref() else { return Decision::allow() };
        let mode = mode(&self.mode);
        if mode == MODE_OFF {
            return Decision::allow();
        }
        let Some(lane) = ctx.lane.as_ref() else { return Decision::allow() };
        let (other, conv_id) = (&request.other_project, &ctx.conv_id);
        let outside: Vec<String> = request.paths.iter().filter(|p| !in_lane(&self.env, lane, p, other, conv_id) && !own_scratch(&self.env, conv_id, p, other)).cloned().collect();
        if outside.is_empty() {
            return Decision { policy: POLICY_NAME.into(), ..Decision::allow() };
        }
        let reason = denial_text(&outside[0], lane, &ctx.leader_conv_id);
        let mut details = Map::new();
        details.insert("kind".into(), json!(GUARD_LANE_DENIED));
        details.insert("lane".into(), json!(lane));
        details.insert("paths".into(), json!(outside));
        details.insert("leader_conv_id".into(), json!(ctx.leader_conv_id));
        details.insert("mode".into(), json!(mode));
        if mode == MODE_ENFORCE {
            return Decision {
                allow: false,
                policy: POLICY_NAME.into(),
                reason,
                hint: "Do not retry this path. Stay inside your lane or ask the group leader to widen it.".into(),
                details,
                shadow_violation: false,
            };
        }
        Decision { policy: POLICY_NAME.into(), shadow_violation: true, reason, details, ..Decision::allow() }
    }
}

fn arg(args: &Map<String, Value>, name: &str) -> String {
    match args.get(name) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) if other.as_f64() == Some(0.0) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn join(parent: &str, name: &str) -> String {
    let parent = normalize_rel(parent).trim_matches('/').to_string();
    let name = name.trim().replace('\\', "/").trim_matches('/').to_string();
    if parent.is_empty() { name } else { format!("{parent}/{name}") }
}

fn or_content(args: &Map<String, Value>, name: &str) -> String {
    let value = arg(args, name);
    if value.is_empty() { "Content".into() } else { value }
}

/// `extract_paths`: (the tool's own name, the project paths it would write). Unwraps
/// `ducky_call_tool` and a nested server's prefix.
pub fn extract_paths(tool_name: &str, args: &Map<String, Value>) -> (String, Vec<String>) {
    let mut name = tool_name.to_string();
    let mut payload = args.clone();
    if name == "ducky_call_tool" {
        if let Some(inner) = args.get("arguments").and_then(Value::as_object) {
            name = arg(args, "name");
            payload = inner.clone();
        }
    }
    if let Some((_, last)) = name.rsplit_once("__") {
        name = last.to_string();
    }
    let rel = |key: &str| normalize_rel(&arg(&payload, key));
    let paths = match name.as_str() {
        "workspace_write_file" => vec![normalize_rel(&{
            let first = arg(&payload, "relative_path");
            if first.is_empty() { arg(&payload, "path") } else { first }
        })],
        "workspace_edit_file" | "workspace_multi_edit" | "workspace_replace_lines" | "workspace_delete_file" | "delete_project_entry" => vec![rel("relative_path")],
        "workspace_move_file" => vec![rel("source"), rel("destination")],
        "create_project_verse_file" => {
            let mut file = arg(&payload, "name");
            if !file.is_empty() && !file.to_lowercase().ends_with(".verse") {
                file.push_str(".verse");
            }
            vec![join(&or_content(&payload, "parent_relative"), &file)]
        }
        "create_project_file" => {
            let mut file = arg(&payload, "name");
            if !file.is_empty() && !file.rsplit('/').next().unwrap_or_default().contains('.') {
                file.push_str(".txt");
            }
            vec![join(&or_content(&payload, "parent_relative"), &file)]
        }
        "rename_project_entry" => {
            let src = rel("source_relative");
            let parent = src.rsplit_once('/').map(|(head, _)| head.to_string()).unwrap_or_default();
            vec![src.clone(), join(&parent, &arg(&payload, "new_name"))]
        }
        "move_project_entry" => {
            let src = rel("source_relative");
            let base = src.rsplit('/').next().unwrap_or_default().to_string();
            vec![src.clone(), join(&or_content(&payload, "dest_parent_relative"), &base)]
        }
        "verse_test_scaffold" => vec!["Verse/DuckyTests/ducky_test_device.verse".into()],
        _ => return (name, Vec::new()),
    };
    (name, paths.into_iter().filter(|p| !p.is_empty()).collect())
}

/// `lane_block_reason`: the agent loop's early denial, None when the call may go on.
pub fn lane_block_reason(policy: &LanePolicy, ctx: Option<&Ctx>, tool_name: &str, args: &Map<String, Value>) -> Option<Decision> {
    let ctx = ctx?;
    let (name, paths) = extract_paths(tool_name, args);
    if paths.is_empty() {
        return None;
    }
    let decision = policy.check(&Request { op: "write".into(), paths, tool: name, ctx: Some(ctx.clone()), other_project: String::new() });
    (!decision.allow).then_some(decision)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env::new(["C:/Proj".to_string(), "D:/Other".to_string()], "C:/Data/sandboxes")
    }

    #[test]
    fn globs_are_normalized() {
        let e = env();
        assert_eq!(normalize_glob(&e, "./Content/Verse/Shop/").unwrap(), "Content/Verse/Shop/**");
        assert_eq!(normalize_glob(&e, "Content//./a.verse").unwrap(), "Content/a.verse");
        assert_eq!(normalize_glob(&e, "Content/*.verse").unwrap(), "Content/*.verse");
        assert_eq!(normalize_glob(&e, "../x").unwrap_err(), "lane pattern must not contain '..': '../x'");
        assert_eq!(normalize_glob(&e, " ").unwrap_err(), "empty lane pattern");
        assert_eq!(normalize_glob(&e, "d:/Other/plugins").unwrap(), "D:/Other/plugins/**");
        assert!(normalize_glob(&e, "E:/Nowhere/x").unwrap_err().starts_with("lane pattern must be project-relative"));
        assert_eq!(normalize_lane(&e, &json!("b, a\na")).unwrap(), Some(vec!["a/**".into(), "b/**".into()]));
        assert_eq!(normalize_lane(&e, &Value::Null).unwrap(), None);
        assert_eq!(normalize_lane(&e, &json!([])).unwrap(), Some(vec![]));
    }

    #[test]
    fn globs_match_as_the_contract_says() {
        let e = env();
        assert!(matches(&e, "Content/Verse", "content/verse/a/b.verse"));
        assert!(matches(&e, "Content/Verse", "Content/Verse"));
        assert!(matches(&e, "Content/*.verse", "Content/a.verse"));
        assert!(!matches(&e, "Content/*.verse", "Content/x/a.verse"));
        assert!(matches(&e, "Content/**/a.verse", "Content/a.verse"));
        assert!(matches(&e, "Content/**/a.verse", "Content/x/y/a.verse"));
        assert!(matches(&e, "Content/a?.verse", "Content/ab.verse"));
        assert!(!matches(&e, "Content/a?.verse", "Content/a/.verse"));
    }

    #[test]
    fn overlaps_are_named() {
        let e = env();
        assert_eq!(overlap(&e, "Content/A", "content/a").unwrap(), Some("identical"));
        assert_eq!(overlap(&e, "Content", "Content/A").unwrap(), Some("contains"));
        assert_eq!(overlap(&e, "Content", "Content/a.verse").unwrap(), Some("contains"));
        assert_eq!(overlap(&e, "Content/*.verse", "Content/a.verse").unwrap(), Some("matches"));
        assert_eq!(overlap(&e, "Content/*/x.verse", "Content/B").unwrap(), Some("maybe"));
        assert_eq!(overlap(&e, "Content/A", "Content/B").unwrap(), None);
        assert_eq!(overlap(&e, "**/x/**", "Content/B").unwrap(), None);
    }

    #[test]
    fn lanes_cover_their_paths() {
        let e = env();
        let lane = vec!["Content/A/**".to_string(), "D:/Other/plugins/**".to_string()];
        assert!(in_lane(&e, &lane, "Content/A/x.verse", "", ""));
        assert!(!in_lane(&e, &lane, "Content/B/x.verse", "", ""));
        assert!(in_lane(&e, &lane, "D:/Other/plugins/p.py", "", ""));
        assert!(in_lane(&e, &lane, "plugins/p.py", "D:/Other", ""));
        assert!(!in_lane(&e, &lane, "Content/A/x.verse", "D:/Other", ""));
        // The member's own sandbox worktree: the lane's patterns below the worktree.
        assert!(in_lane(&e, &lane, "C:/Data/sandboxes/c1/work/wt/Content/A/x.verse", "", "c1"));
        assert!(in_lane(&e, &lane, "C:/Data/sandboxes/c1/work/wt/plugins/p.py", "", "c1"));
        assert!(!in_lane(&e, &lane, "C:/Data/sandboxes/c1/work/wt/Content/B/x.verse", "", "c1"));
        assert!(!in_lane(&e, &lane, "C:/Data/sandboxes/c2/work/wt/Content/A/x.verse", "", "c1"));
        assert!(!in_lane(&e, &[], "Content/A/x.verse", "", ""));
    }

    #[test]
    fn the_policy_refuses_outside_the_lane() {
        let policy = LanePolicy { mode: MODE_ENFORCE.into(), env: env() };
        let ctx = Ctx { lane: Some(vec!["Content/A/**".into()]), leader_conv_id: "lead".into(), ..Ctx::agent("c1") };
        let request = |path: &str| Request { op: "write".into(), paths: vec![path.into()], tool: String::new(), ctx: Some(ctx.clone()), other_project: String::new() };
        let denied = policy.check(&request("Content/B/x.verse"));
        assert!(!denied.allow);
        assert_eq!(denied.reason, denial_text("Content/B/x.verse", &["Content/A/**".into()], "lead"));
        assert!(denied.reason.starts_with("Out of lane: \"Content/B/x.verse\" is not in your write lane [Content/A/**]. Only the group leader (leader chat lead)"));
        let ok = policy.check(&request("Content/A/x.verse"));
        assert!(ok.allow && ok.policy == POLICY_NAME && ok.in_lane());
        let shadow = LanePolicy { mode: MODE_SHADOW.into(), env: env() }.check(&request("Content/B/x.verse"));
        assert!(shadow.allow && shadow.shadow_violation && !shadow.in_lane());
        assert!(LanePolicy { mode: MODE_OFF.into(), env: env() }.check(&request("Content/B/x.verse")).allow);
        assert_eq!(denial_text("a", &[], ""), "Out of lane: \"a\" is not in your write lane [(read-only)]. Only the group leader or the user can widen it — ask in the group chat or continue inside your lane. Do not retry this path.");
    }

    /// The writer read no row as shadow: every member could write everywhere while Settings
    /// said the lanes block.
    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn the_saved_mode_blocks_whether_enforce_was_saved_or_never_touched() {
        use crate::store::{migrate, settings::Settings, Store};
        let defaults: Map<String, Value> = serde_json::from_str(include_str!("../../../../../ducky_app/frontend/settings_defaults.json")).unwrap();
        assert_eq!(json!(saved_mode(&Map::new())), defaults["write_lanes_mode"], "no row is the default");
        let dir = std::env::temp_dir().join(format!("ducky-lane-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        migrate::ensure(&db).unwrap();
        let settings = Settings::new(Store::open(&db).unwrap());
        for picked in [MODE_ENFORCE, MODE_SHADOW, MODE_OFF, MODE_ENFORCE] {
            let save = Map::from_iter([("write_lanes_mode".to_string(), json!(picked))]);
            settings.save_fields(save, defaults.clone(), None).await.unwrap();
            assert_eq!(saved_mode(&settings.load_fields().await.unwrap()), picked);
        }
        drop(settings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_member_keeps_its_own_scratch_but_a_checkout_in_its_sandbox_follows_the_lane() {
        let base = std::env::temp_dir().join(format!("ducky-lane-scratch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("c1/work/wt/src")).unwrap();
        std::fs::write(base.join("c1/work/wt/.git"), "gitdir: x").unwrap();
        let root = base.to_string_lossy().replace('\\', "/");
        let policy = LanePolicy { mode: MODE_ENFORCE.into(), env: Env::new(["C:/Proj".to_string()], &root) };
        let allowed = |lane: &[&str], path: &str, other: &str| {
            let ctx = Ctx { lane: Some(lane.iter().map(|g| g.to_string()).collect()), ..Ctx::agent("c1") };
            policy.check(&Request { op: "write".into(), paths: vec![path.into()], tool: String::new(), ctx: Some(ctx), other_project: other.into() }).allow
        };
        let own = format!("{root}/c1");
        for lane in [&["src/a/**"][..], &[]] {
            assert!(allowed(lane, &format!("{own}/work/try.py"), ""), "scratch beside the worktree");
            assert!(allowed(lane, "work/probe/deep/try.py", &own), "scratch in a folder of its own");
            assert!(!allowed(lane, "work/wt/src/b/x.rs", &own), "the worktree outside the lane");
            assert!(!allowed(lane, &format!("{root}/c2/work/try.py"), ""), "another chat's sandbox");
            assert!(!allowed(lane, &format!("{own}/../c2/try.py"), ""));
            assert!(!allowed(lane, "src/b/x.rs", ""), "the project outside the lane");
        }
        assert!(allowed(&["src/a/**"], "work/wt/src/a/x.rs", &own), "the worktree inside the lane");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn set_member_lane_refuses_overlaps() {
        let e = env();
        let members: Vec<Map<String, Value>> = vec![
            json!({"member_conv_id": "a", "write_allowed": ["Content/A/**"]}).as_object().unwrap().clone(),
            json!({"member_conv_id": "b", "write_allowed": null}).as_object().unwrap().clone(),
        ];
        let err = set_member_lane(&e, &members, "b", &json!(["Content"]), "lead", 5.0, false).unwrap_err();
        assert_eq!(err, "Lane overlaps another member's lane: a: Content/A/** overlaps b: Content/** (contains)");
        let (rows, warnings) = set_member_lane(&e, &members, "b", &json!(["Content/B"]), "lead", 5.0, false).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(rows[1]["write_allowed"], json!(["Content/B/**"]));
        assert_eq!(rows[1]["lane_root"], json!("C:/Proj"));
        assert_eq!(set_member_lane(&e, &members, "z", &Value::Null, "lead", 5.0, false).unwrap_err(), "Member not in this group");
    }

    #[test]
    fn the_lane_editors_dry_run_names_overlaps() {
        let e = env();
        let members: Vec<Map<String, Value>> = vec![
            json!({"member_conv_id": "a", "write_allowed": ["Content/A/**"]}).as_object().unwrap().clone(),
            json!({"member_conv_id": "b", "write_allowed": null}).as_object().unwrap().clone(),
        ];
        let clash = check_answer(&e, &members, " b ", &json!(["Content"]));
        assert_eq!(clash, json!({"ok": false, "normalized": ["Content/**"], "errors": ["a: Content/A/** overlaps b: Content/** (contains)"], "warnings": []}));
        assert_eq!(check_answer(&e, &members, "b", &json!(["Content/B"]))["ok"], json!(true));
        assert_eq!(check_answer(&e, &members, "b", &json!(["../x"]))["normalized"], Value::Null);
    }

    #[test]
    fn stored_lanes_win_unless_newer_or_being_set() {
        let stored = vec![json!({"member_conv_id": "a", "write_allowed": [], "lane_set_at": 5.0})];
        let incoming = vec![json!({"member_conv_id": "a", "write_allowed": null, "lane_set_at": 1.0, "name": "x"})];
        let kept = keep_stored_lanes(&incoming, &stored, &[]);
        assert_eq!(kept[0]["write_allowed"], json!([]));
        assert_eq!(kept[0]["name"], json!("x"));
        assert_eq!(keep_stored_lanes(&incoming, &stored, &["a"])[0]["write_allowed"], Value::Null);
    }

    #[test]
    fn tool_paths_are_extracted() {
        let args = json!({"name": "workspace_move_file", "arguments": {"source": "./a.verse", "destination": "b\\c.verse"}});
        assert_eq!(extract_paths("ducky_call_tool", args.as_object().unwrap()), ("workspace_move_file".into(), vec!["a.verse".into(), "b/c.verse".into()]));
        let create = json!({"name": "shop"});
        assert_eq!(extract_paths("uefn__create_project_verse_file", create.as_object().unwrap()).1, vec!["Content/shop.verse".to_string()]);
        let rename = json!({"source_relative": "Content/a.verse", "new_name": "b.verse"});
        assert_eq!(extract_paths("rename_project_entry", rename.as_object().unwrap()).1, vec!["Content/a.verse".to_string(), "Content/b.verse".into()]);
        assert_eq!(extract_paths("web_search", &Map::new()).1, Vec::<String>::new());
    }
}
