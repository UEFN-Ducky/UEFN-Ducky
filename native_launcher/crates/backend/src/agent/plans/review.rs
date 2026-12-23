//! Plan review (`plan_review.py`): open steps a person can't follow — too big to show
//! progress, too thin to build from, outside their lane, or files with two owners.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::tree::{children, flatten, id, is_done, nodes_of, outline_numbers, s, status};

const TITLE_MAX: usize = 100;
const REVIEW_MAX: usize = 8;
const THIN_MIN: usize = 200;
const NEAR_CAP: usize = 100;
/// `suggest_entries`' default: at most this many memory entries per step.
const READ_FIRST_MAX: usize = 3;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a review pattern")
}

static BIG_STEP: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(all|every|everything|end[ -]to[ -]end|whole)\b"));
static FILES: LazyLock<Regex> = LazyLock::new(|| re(r"\bFiles:\**([^\n]*)"));
static DONE_WHEN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bdone[ -]when\b"));
static HANDS_OVER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bhands over:"));
static TICKED: LazyLock<Regex> = LazyLock::new(|| re(r"`([^`\s(]+)`"));
static FILE_EXT: LazyLock<Regex> = LazyLock::new(|| re(r"\.[A-Za-z]\w{0,5}$"));
static READ_FIRST: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bread first:"));
static SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^\s*split\b"));
static MAX_LINES: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^MAX_LINES\s*=\s*(\d+)"));
static CAPS: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^\s*'([^']+\.py)':\s*(\d+),"));

/// The plan protocol agents are given (`PLAN_PROTOCOL`), one copy for every prompt.
pub const PLAN_PROTOCOL: &str = concat!(
    "Followable `nodes`: Diagnose → Fix → Verify. Size each leaf as ONE outcome one agent ",
    "finishes in about 15–30 minutes; a step covering several features or checks (all, every, ",
    "end to end) becomes one step per feature or check, so progress shows and a blocker names ",
    "itself. Each leaf: `content` = a short title in plain words (under 80 characters); ",
    "`body_markdown` = a description someone can build from without asking anyone: **Why** (the ",
    "problem), **Files** (exact paths, the functions to change, line numbers when known), **Do** ",
    "(numbered), **Watch out** (only for a real trap), **Tests**, **Done when** (name the check ",
    "tool) and **Example** (one concrete result). Read the code first and name real functions. ",
    "Give each section a one-line description too. ",
    "`ducky_plan_update_node` `in_progress` BEFORE the work, in the same turn ahead of the ",
    "work's calls (a turn's calls run in order), never a turn of its own; ",
    "`completed` when Done-when is met. Mutators are blocked until a leaf is ",
    "in_progress. If the approach changes, update the tree before more mutators — ",
    "never thrash off-plan. Team plans: ONE main plan, the lead's, with one sub plan per agent ",
    "(a section whose `assignee` is that agent) holding that agent's points; members never make ",
    "plans of their own. The agent ticks its points; ticking the last one checks its sub plan off ",
    "in the main plan and tells the lead, so nobody sends reports. A sub plan's description says ",
    "**Files** (what it owns), **Done when** (the change and its tests, never evidence files, ",
    "read-backs or live checks only the person can do), **Not yours** (what to leave to others) ",
    "and **Hands over:** when its files pass to another section; `after` = ids ",
    "of steps or sub plans that must finish first. Team rules: every file has exactly one owner ",
    "section and a step's Files stay inside its section's Files; a change needed in another lane ",
    "is a separate \"Hand-off:\" step in the owner's section with `after`. Balance the seats: one ",
    "seat per group of files that can be worked at the same time; split a seat with more than ",
    "about 2× the median work, merge a seat that would only wait; seats whose work can't start in ",
    "the first wave start later, never seated idle. A hot shared file (many steps need it) gets a ",
    "first \"Split:\" step that moves parts into new modules, each handed to its own seat. ",
    "Templates: `ducky_create_plan_template` / ",
    "`ducky_instantiate_plan_template`. Plan mode: create/update then stop.",
);

/// `_files`: the paths on the first `Files:` line (backticked, with a slash or an
/// extension); None without one.
fn files(body: &str) -> Option<Vec<String>> {
    let line = FILES.captures(body)?.get(1)?.as_str().to_string();
    let paths = TICKED.captures_iter(&line).filter_map(|c| c.get(1)).map(|m| m.as_str().replace('\\', "/"));
    Some(paths.map(|p| p.strip_prefix("./").map_or(p.clone(), str::to_string)).filter(|p| p.contains('/') || FILE_EXT.is_match(p)).collect())
}

/// `_same`: paths written from different roots (`ducky_app/backend/x.py`, `backend/x.py`).
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

fn is_abs(path: &str) -> bool {
    path.starts_with('/') || path.as_bytes().get(1) == Some(&b':')
}

/// `in_lane_root`: a relative path read against a full-path lane's folder.
fn in_lane_root(path: &str, own: &str) -> String {
    if is_abs(path) || !is_abs(own) {
        return String::new();
    }
    let root = own.split(['*', '?', '[']).next().unwrap_or_default().trim_end_matches('/');
    if root == own.trim_end_matches('/') && FILE_EXT.is_match(root) {
        return String::new();
    }
    format!("{root}/{}", path.strip_prefix("./").unwrap_or(path))
}

/// `fnmatch.fnmatch` on these paths: `*` and `?` match any character, `/` too.
/// ponytail: `[...]` classes are matched as plain text; no lane on main uses one.
fn glob(path: &str, pattern: &str) -> bool {
    let fold = |text: &str| if cfg!(windows) { text.to_lowercase().replace('\\', "/") } else { text.to_string() };
    let (path, pattern) = (fold(path), fold(pattern));
    let escaped: String = pattern.chars().map(|c| match c {
        '*' => ".*".to_string(),
        '?' => ".".to_string(),
        c => regex::escape(&c.to_string()),
    }).collect();
    Regex::new(&format!("(?s)^{escaped}$")).is_ok_and(|r| r.is_match(&path))
}

fn inside(path: &str, lane: &[String]) -> bool {
    lane.iter().any(|own| {
        let rooted = in_lane_root(path, own);
        let hit = [path, rooted.as_str()].into_iter().filter(|p| !p.is_empty()).any(|p| {
            let folder = format!("{}/", own.trim_end_matches('/'));
            glob(p, own) || same(p, own) || ((own.ends_with('/') || !FILE_EXT.is_match(own)) && (p.starts_with(&folder) || p.contains(&format!("/{folder}"))))
        });
        hit
    })
}

/// `near_size_cap`: `(path, lines, cap)` for each named source file within 100 lines of
/// its `test_file_sizes.py` cap. `app` is the `ducky_app` folder; blocking.
#[allow(clippy::disallowed_methods)]
pub fn near_size_cap(paths: &[String], app: &Path) -> Vec<(String, usize, usize)> {
    let Ok(text) = std::fs::read_to_string(app.join("test_file_sizes.py")) else { return Vec::new() };
    let limit: usize = MAX_LINES.captures(&text).and_then(|c| c[1].parse().ok()).unwrap_or(0);
    let caps: Vec<(String, usize)> = CAPS.captures_iter(&text).filter_map(|c| Some((c[1].to_string(), c[2].parse().ok()?))).collect();
    let mut out = Vec::new();
    for raw in paths {
        let rel = raw.replace('\\', "/");
        let rel = rel.strip_prefix("./").unwrap_or(&rel);
        let rel = rel.strip_prefix("ducky_app/").unwrap_or(rel);
        let name = rel.rsplit('/').next().unwrap_or_default();
        if !rel.ends_with(".py") || name.starts_with("test_") || name == "conftest.py" {
            continue;
        }
        let cap = caps.iter().rev().find(|(path, _)| path == rel).map_or(limit, |(_, cap)| *cap);
        let Ok(bytes) = std::fs::read(app.join(rel)) else { continue };
        // Python counts the lines a file iterates: a last line without a newline counts too.
        let lines = bytes.split(|b| *b == b'\n').count() - usize::from(bytes.is_empty() || bytes.ends_with(b"\n"));
        if cap > 0 && lines + NEAR_CAP >= cap {
            out.push((raw.clone(), lines, cap));
        }
    }
    out
}

/// What review needs from outside the plan: the files near their size cap and the memory
/// entries a step should read first. Both are advice; the defaults give none.
pub trait Advice {
    fn near_cap(&self, _paths: &[String]) -> Vec<(String, usize, usize)> {
        Vec::new()
    }
    /// `suggest_read_first`: the plan's project-memory entries that fit a step.
    fn read_first(&self, _text: &str) -> Vec<String> {
        Vec::new()
    }
}

pub struct NoAdvice;
impl Advice for NoAdvice {}

/// Review with the size caps read from this ducky_app folder.
pub struct SizeCaps<'a>(pub &'a Path);
impl Advice for SizeCaps<'_> {
    fn near_cap(&self, paths: &[String]) -> Vec<(String, usize, usize)> {
        near_size_cap(paths, self.0)
    }
}

/// Review with the plan project's memory index (`skills::memory::list_entries`, loaded by
/// the caller: review itself never waits on the store) and, when given, the size caps.
pub struct ReviewAdvice<'a> {
    pub entries: &'a [Value],
    pub caps: Option<&'a Path>,
}
impl Advice for ReviewAdvice<'_> {
    fn near_cap(&self, paths: &[String]) -> Vec<(String, usize, usize)> {
        self.caps.map(|root| near_size_cap(paths, root)).unwrap_or_default()
    }
    fn read_first(&self, text: &str) -> Vec<String> {
        crate::skills::memory::suggest_entries(self.entries, text, READ_FIRST_MAX).into_iter().filter(|n| !n.trim().is_empty()).collect()
    }
}

fn issue(n: &str, text: String) -> Value {
    json!({"n": n, "issue": text})
}

/// `plan_review`: at most eight `{n, issue}` rows.
pub fn plan_review(plan: &Value, advice: &dyn Advice) -> Vec<Value> {
    let roots = nodes_of(plan);
    let flat = flatten(roots);
    let known: Vec<String> = flat.iter().map(|n| id(n)).collect();
    let parent_of = |child: &str| flat.iter().rev().find(|n| children(n).iter().any(|c| id(c) == child)).copied();
    let owned = |n: &Value| !s(&n["assignee"]).is_empty() || !s(&n["planned_assignee"]).is_empty();
    // A team plan (any step has an owner): an open step nobody owns is work nobody does.
    let team = flat.iter().any(|n| owned(n));
    let owned_sections: Vec<String> = flat.iter().filter(|n| owned(n)).flat_map(|n| flatten(children(n))).map(id).collect();
    let mut issues: Vec<Value> = Vec::new();
    let mut loose: Vec<(String, usize)> = Vec::new();
    for node in roots {
        let owner = s(&node["assignee"]);
        if !owner.is_empty() && children(node).is_empty() && !is_done(&s(&node["status"])) {
            match loose.iter_mut().find(|(o, _)| *o == owner) {
                Some((_, count)) => *count += 1,
                None => loose.push((owner, 1)),
            }
        }
    }
    for (owner, count) in loose.into_iter().filter(|(_, count)| *count > 1) {
        issues.push(issue("-", format!("{count} top-level steps are assigned to {owner}: put them in one sub plan assigned to that agent (its points inside).")));
    }
    let mut lanes: Vec<(String, &Value, Vec<String>)> = Vec::new();
    for (label, node) in outline_numbers(roots) {
        if is_done(&status(node)) {
            continue;
        }
        let after: Vec<String> = node["after"].as_array().into_iter().flatten().map(s).collect();
        let unknown: Vec<&str> = after.iter().filter(|sid| !known.contains(sid)).map(String::as_str).collect();
        if !unknown.is_empty() {
            issues.push(issue(&label, format!("Waits for steps that don't exist ({}): use ids from the outline.", unknown.join(", "))));
        }
        if team && children(node).is_empty() && !owned(node) && !owned_sections.contains(&id(node)) {
            issues.push(issue(&label, "No owner: set its assignee to the member who does it.".into()));
        }
        let content = s(&node["content"]).trim().to_string();
        let body = s(&node["body_markdown"]).trim().to_string();
        if !children(node).is_empty() {
            if body.is_empty() {
                issues.push(issue(&label, "Section has no description: add one line saying what it delivers.".into()));
            }
            if team && children(node).iter().any(|c| children(c).is_empty()) {
                match files(&body) {
                    None => issues.push(issue(&label, "Sub plan has no Files: name the files it owns, so no file has two owners.".into())),
                    Some(lane) => lanes.push((label.clone(), node, lane)),
                }
            }
            continue;
        }
        if BIG_STEP.is_match(&content) {
            issues.push(issue(&label, "Too big for one step: split it into one step per feature or check.".into()));
        } else if content.chars().count() > TITLE_MAX {
            issues.push(issue(&label, "Title too long: keep it short and move the details into its description.".into()));
        }
        if body.is_empty() {
            issues.push(issue(&label, "No description: write Why, Files, Do, Tests, Done when and Example.".into()));
        } else {
            let step_files = files(&body);
            let mut missing = Vec::new();
            if step_files.is_none() {
                missing.push("Files:");
            }
            if !DONE_WHEN.is_match(&body) {
                missing.push("Done when");
            }
            if !missing.is_empty() || body.chars().count() < THIN_MIN {
                let need = if missing.is_empty() { "too short".to_string() } else { format!("needs {}", missing.join(" and ")) };
                issues.push(issue(&label, format!("Too thin to build from ({need}): write Why, Files (exact paths and functions), Do, Tests, Done when and Example.")));
            }
            let section = parent_of(&id(node));
            let lane = section.filter(|_| team).and_then(|sec| files(&s(&sec["body_markdown"])));
            if let Some(lane) = lane.filter(|lane| !lane.is_empty()) {
                for path in step_files.iter().flatten() {
                    if !inside(path, &lane) {
                        issues.push(issue(&label, format!("Outside its lane: {path} is not in its sub plan's Files; make it a Hand-off: step in the owner's section.")));
                    }
                }
            }
        }
        if !SPLIT.is_match(&content) {
            for (path, lines, cap) in advice.near_cap(&files(&body).unwrap_or_default()) {
                issues.push(issue(&label, format!("Add a `Split:` step first: {path} is {lines}/{cap} lines")));
            }
        }
        if team && !READ_FIRST.is_match(&body) {
            let names = advice.read_first(&format!("{content}\n{body}"));
            if !names.is_empty() {
                issues.push(issue(&label, format!("Add `Read first: {}`", names.join(", "))));
            }
        }
        if issues.len() >= REVIEW_MAX {
            break;
        }
    }
    for (i, (_, a, a_files)) in lanes.iter().enumerate() {
        for (b_label, b, b_files) in &lanes[i + 1..] {
            if HANDS_OVER.is_match(&s(&a["body_markdown"])) || HANDS_OVER.is_match(&s(&b["body_markdown"])) {
                continue;
            }
            if let Some(path) = a_files.iter().find(|path| b_files.iter().any(|other| same(path, other))) {
                issues.push(issue(b_label, format!("Two owners: {path} in {} and {}", s(&a["content"]), s(&b["content"]))));
            }
        }
    }
    issues.truncate(REVIEW_MAX);
    issues
}

/// `with_plan_review`: `plan_review` on a reply that wrote steps, when any needs fixing.
pub fn with_plan_review(mut payload: Value, plan: &Value, advice: &dyn Advice) -> Value {
    let issues = plan_review(plan, advice);
    if !issues.is_empty() {
        payload["plan_review"] = Value::Array(issues);
        payload["plan_review_hint"] = json!("Fix these with ducky_update_plan or ducky_plan_update_node before starting the work.");
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "**Why:** it breaks. **Files:** `src/a.rs`. **Do:** fix it in the one function that breaks, with the smallest change that \
        holds, then add the test that fails without it. **Tests:** cargo test. **Done when:** the test passes. **Example:** one run.";

    #[test]
    fn steps_a_person_cant_follow_are_named() {
        let plan = json!({"nodes": [
            {"id": "a", "content": "Check every feature end to end", "status": "pending", "body_markdown": "", "children": []},
            {"id": "b", "content": "Fix it", "status": "pending", "body_markdown": GOOD, "after": ["zz"], "children": []},
            {"id": "c", "content": "Done", "status": "completed", "body_markdown": "", "children": []},
        ]});
        let rows = plan_review(&plan, &NoAdvice);
        assert_eq!(rows, [
            json!({"n": "1", "issue": "Too big for one step: split it into one step per feature or check."}),
            json!({"n": "1", "issue": "No description: write Why, Files, Do, Tests, Done when and Example."}),
            json!({"n": "2", "issue": "Waits for steps that don't exist (zz): use ids from the outline."}),
        ]);
        assert_eq!(with_plan_review(json!({"ok": true}), &json!({"nodes": []}), &NoAdvice), json!({"ok": true}));
    }

    #[test]
    fn team_plans_check_owners_and_lanes() {
        let section = |id: &str, who: &str, files: &str, steps: Value| {
            json!({"id": id, "content": id, "status": "pending", "assignee": who, "body_markdown": format!("Owns. **Files:** {files}"), "children": steps})
        };
        let step = |id: &str, body: &str| json!({"id": id, "content": id, "status": "pending", "body_markdown": body, "children": []});
        let plan = json!({"nodes": [
            section("A", "m1", "`src/a/**`, `shared.rs`", json!([step("a1", &GOOD.replace("src/a.rs", "src/b.rs"))])),
            section("B", "m2", "`shared.rs`", json!([step("b1", &GOOD.replace("src/a.rs", "shared.rs"))])),
            step("loose", GOOD),
        ]});
        let rows: Vec<String> = plan_review(&plan, &NoAdvice).iter().map(|r| format!("{} {}", s(&r["n"]), s(&r["issue"]))).collect();
        assert_eq!(rows, [
            "1.1 Outside its lane: src/b.rs is not in its sub plan's Files; make it a Hand-off: step in the owner's section.",
            "3 No owner: set its assignee to the member who does it.",
            "2 Two owners: shared.rs in A and B",
        ]);
        assert!(inside("src/a/x.rs", &["src/a/**".into()]) && inside("C:/r/src/x.rs", &["C:/r/src/**".into()]) && inside("src/x.rs", &["C:/r/src/**".into()]));
        assert!(!inside("src/b.rs", &["src/a/**".into()]));
        assert_eq!(files("x **Files:** `a.py`, `dir/`, `word`, `./b/c.rs` y"), Some(vec!["a.py".into(), "dir/".into(), "b/c.rs".into()]));
        assert!(PLAN_PROTOCOL.starts_with("Followable `nodes`"));
    }

    #[test]
    fn a_team_step_is_told_which_project_memory_notes_to_read_first() {
        let body = GOOD.replace("it breaks", "the spawn pads drop players");
        let plan = json!({"nodes": [{"id": "A", "content": "A", "status": "pending", "assignee": "m1", "body_markdown": "Owns. **Files:** `src/a.rs`",
            "children": [{"id": "a1", "content": "Fix spawn pads", "status": "pending", "body_markdown": body, "children": []}]}]});
        let entries = [
            json!({"name": "spawns", "description": "Spawn pads and teams", "subs": []}),
            json!({"name": "shop", "description": "Shop prices", "subs": []}),
        ];
        let hint = "Add `Read first: spawns`";
        let said = |advice: &dyn Advice| plan_review(&plan, advice).iter().any(|r| r["issue"] == hint);
        assert!(said(&ReviewAdvice { entries: &entries, caps: None }));
        assert!(!said(&NoAdvice));
        let read = json!({"nodes": [{"id": "A", "content": "A", "status": "pending", "assignee": "m1", "body_markdown": "Owns. **Files:** `src/a.rs`",
            "children": [{"id": "a1", "content": "Fix spawn pads", "status": "pending", "body_markdown": format!("{body} Read first: spawns"), "children": []}]}]});
        assert!(!plan_review(&read, &ReviewAdvice { entries: &entries, caps: None }).iter().any(|r| r["issue"] == hint), "already says it");
    }
}
