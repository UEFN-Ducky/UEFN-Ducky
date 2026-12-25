//! The team keeper's member side (`frontend/ui_web/team_keeper.py::_dispatch_members`): each
//! member works its sub plan alone. A member is started with one whole task when it gets
//! startable points, started again when its turn ends with points left, and left alone
//! when it ends with "BLOCKED: …" (its lead is told once; a second block without a finished
//! point goes to the person). A plan change (`plan_updated`, `plan_assignment_changed`) is
//! just the next dispatch over the kept plans: [`start_members`].
//!
//! The world (chats, seat queue, broker, notices, memory) is the [`Team`] trait, so this
//! runs unchanged in the keeper's tick, after a plan save and in the parity probe.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::Value;

use crate::agent::plans::tree::waiting_on;
use crate::store::pyjson::{pystr, truthy};

pub const MEMBER_IDLE_S: f64 = 90.0;
pub const MEMBER_TRIES: u32 = 2;
/// After its tries, a member is retried slowly (10 min, doubling, at most an hour), never dropped.
const STALL_BACKOFF_S: f64 = 600.0;
const STALL_BACKOFF_MAX_S: f64 = 3600.0;
/// A `WAITING: <run>` reply holds its continue this long: the run's end wakes it first.
const WAITING_S: f64 = 1800.0;
const TASK_BYTES: usize = 14_000;
const BRIEF_BYTES: usize = 3900;
const READ_FIRST_MAX: usize = 5;
pub const PERSON: &[&str] = &["person", "user", "owner", "you", "me", "human"];

const ONE_AT_A_TIME: &str = "Work one point at a time: mark it in_progress when you start it, and tick it completed with its notes the moment its change and tests are done, before starting the next point. Never save ticks for the end.";
pub const UNTICKED_TEXT: &str = "You finished work without ticking: tick the points you completed now.";
pub const REWRITTEN_TEXT: &str = "[Ducky] Your lead rewrote your sub plan since you last read it. Work from this text, not the old one.";
const KEEP_GOING: &str = "A background run (tests, builds) is not a reason to end your turn while other points can start: start them. If it is the only thing left, end with one line WAITING: <the run> and Ducky starts you when it ends. A context checkpoint is not a reason to stop: answer it and carry on.";

static BLOCKED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[\s>*_`-]*BLOCKED\s*[:\-]\s*(.+)$").unwrap());
static WAITING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[\s>*_`-]*WAITING\s*[:\-]\s*(.+)$").unwrap());
static COMMITTED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)\bcommit\w*\b.*?\b[0-9a-f]{7,40}\b").unwrap());
static FULL_NOTES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"…full notes: (\.ducky/plans/[\w-]+/notes/[\w-]+\.md)\s*$").unwrap());
static READ_FIRST_LINE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)\bread first:\**\s*([^\n]+)").unwrap());
static HARD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)secret|decision|interface|contract|hard rule").unwrap());

/// What the keeper asks of the rest of the app. Each call is quick and blocking-free
/// (reads come from caches); a failing call answers as Python's `except` does.
pub trait Team {
    /// `_member_chat`: the chat that works an owner's sub plan ("" = nobody, e.g. archived).
    fn member_chat(&mut self, owner: &str, project_root: &str) -> String;
    /// `_waiting`: it runs a turn or waits for a seat.
    fn waiting(&mut self, member: &str) -> bool;
    /// `a2a_broker.automatic_work_blocked`.
    fn work_blocked(&mut self, member: &str) -> bool;
    /// `_last_reply`: its last non-empty reply and how many replies it has written.
    fn last_reply(&mut self, member: &str) -> (String, i64);
    /// `_wake_member`: hand the turn to the seat queue; false when already running or
    /// waiting. `task` is its whole task, for a fresh session (`new_section`, a handoff it
    /// asked for, or past its context limit).
    fn wake(&mut self, member: &str, text: &str, task: &str, new_section: bool) -> bool;
    /// `_inherit_lead`: it runs under the lead's approvals.
    fn inherit_lead(&mut self, member: &str, lead: &str);
    /// `_resume`: clear a Stop.
    fn resume(&mut self, member: &str);
    /// The chat's shown name (`ducky_name`, else title, else the id).
    fn name(&mut self, member: &str) -> String;
    /// `a2a_client.send_notice` from the member to its lead.
    fn notice(&mut self, member: &str, lead: &str, body: &str);
    /// `notifications.alert(who, status, level="ask", kind="chat", target_id, detail)`.
    fn alert(&mut self, who: &str, status: &str, target: &str, detail: &str);
    /// Memory names matching this work (`suggest_entries`, then the `team-workflow/` ones).
    fn memory_names(&mut self, plan: &Value, text: &str) -> Vec<String>;
    /// `_has_job`: a background run of its own (terminal or sandbox program) still runs.
    fn has_job(&mut self, member: &str) -> bool;
}

/// One member's dispatch state (`_members[member]`).
#[derive(Clone, Debug)]
struct Member {
    lead: String,
    owner: String,
    idle_since: Option<f64>,
    tries: u32,
    next: f64,
    moves: String,
    task: String,
    blocked: String,
    blocked_text: Option<String>,
    cleared: String,
    cleared_mark: i64,
    told_done: Option<i64>,
    nudged: f64,
    woke_at: f64,
    done_at_wake: Option<i64>,
    /// When its tries ran out and its lead was told (slow retries since).
    stalled_at: Option<f64>,
    /// Its sub plan and points as last sent to it ([`node_texts`]): a rewrite since goes out whole.
    sent: HashMap<String, String>,
}

/// The keeper's member memory, kept between dispatches.
#[derive(Default)]
pub struct Keeper {
    members: HashMap<String, Member>,
    pub lead_told: HashMap<String, String>,
    pub person_told: HashMap<String, String>,
    had_work: HashSet<String>,
}

/// The app's one keeper.
pub static KEEPER: LazyLock<Mutex<Keeper>> = LazyLock::new(Mutex::default);

/// Start or continue the members of the kept team plans now: what the keeper's tick does
/// each minute, and what runs after a plan save (`plan_updated` / `plan_assignment_changed`)
/// and when a member is newly seated. Pass every kept plan, not only the one that changed:
/// members missing from a dispatch count as having had no work. Returns the members woken.
pub fn start_members(plans: &[Value], busy: &BTreeSet<String>, now: f64, team: &mut dyn Team) -> Vec<String> {
    let mut keeper = KEEPER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    keeper.dispatch_members(plans, busy, now, team).0
}

fn text_of(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

fn status_is(node: &Value, wanted: &[&str]) -> bool {
    node["status"].as_str().is_some_and(|s| wanted.contains(&s))
}

fn kids(node: &Value) -> &[Value] {
    node["children"].as_array().map_or(&[], Vec::as_slice)
}

/// `_moves`: the plan's status and each step's status and owner.
pub fn moves(plan: &Value) -> String {
    let mut parts = vec![text_of(&plan["status"])];
    let mut stack: Vec<&Value> = plan["nodes"].as_array().into_iter().flatten().collect();
    while let Some(node) = stack.pop() {
        if node.is_object() {
            parts.push(format!("{}:{}:{}", pystr(&node["id"]), pystr(&node["status"]), text_of(&node["assignee"])));
            stack.extend(kids(node));
        }
    }
    parts.sort();
    parts.join("|")
}

fn crc_hex(text: &str) -> String {
    let mut crc = flate2::Crc::new();
    crc.update(text.as_bytes());
    format!("{:08x}", crc.sum())
}

fn after_text(node: &Value) -> String {
    node["after"].as_array().into_iter().flatten().map(pystr).collect::<Vec<_>>().join(",")
}

/// A member's open work: its sub plan and the points that can start now.
#[derive(Clone, Debug)]
pub struct Work {
    pub section: Option<Value>,
    pub points: Vec<Value>,
}

/// `_work_text`: the sub plan and its points as written.
fn work_text(work: &Work) -> String {
    let empty = Value::Object(Default::default());
    let rows: Vec<String> = std::iter::once(work.section.as_ref().unwrap_or(&empty))
        .chain(&work.points)
        .filter(|n| n.is_object())
        .map(|n| format!("{}\0{}\0{}\0{}", pystr(&n["id"]), text_of(&n["content"]), text_of(&n["body_markdown"]), after_text(n)))
        .collect();
    crc_hex(&rows.join("\0"))
}

/// The sub plan and each open point as written, by id. A ticked point just drops out, so only
/// a node whose own text changed reads as rewritten.
fn node_texts(work: &Work) -> HashMap<String, String> {
    work.section.iter().chain(&work.points)
        .map(|n| (pystr(&n["id"]), format!("{}\0{}\0{}", text_of(&n["content"]), text_of(&n["body_markdown"]), after_text(n))))
        .collect()
}

/// `_section_text`: the sub plan's shape (ids, titles, `after`), not its ticks or notes.
fn section_text(work: &Work) -> String {
    let mut rows = Vec::new();
    let empty = Value::Object(Default::default());
    let mut stack = vec![work.section.as_ref().unwrap_or(&empty)];
    while let Some(node) = stack.pop() {
        if node.is_object() {
            rows.push(format!("{}\0{}\0{}", pystr(&node["id"]), text_of(&node["content"]), after_text(node)));
            stack.extend(kids(node));
        }
    }
    crc_hex(&rows.join("\u{1}"))
}

/// `_open_leaves`: open steps that can start now, in plan order, with their owner and sub plan.
pub fn open_leaves(plan: &Value) -> Vec<(Value, String, Option<Value>)> {
    let mut out = Vec::new();
    let mut stack: Vec<(&Value, bool, String, Option<&Value>)> =
        plan["nodes"].as_array().into_iter().flatten().map(|n| (n, false, String::new(), None)).collect();
    stack.reverse();
    while let Some((node, held, above, section)) = stack.pop() {
        if !node.is_object() {
            continue;
        }
        let held = held || !waiting_on(plan, node).is_empty();
        let own = text_of(&node["assignee"]).trim().to_string();
        let owner = if own.is_empty() { above } else { own.clone() };
        let section = if own.is_empty() { section } else { Some(node) };
        let children = kids(node);
        for kid in children.iter().rev() {
            stack.push((kid, held, owner.clone(), section));
        }
        if children.is_empty() && !held && status_is(node, &["pending", "in_progress"]) {
            out.push((node.clone(), owner, section.cloned()));
        }
    }
    out
}

/// `_work_by_member`: each owner's open work, owners in plan order.
pub fn work_by_member(plan: &Value) -> Vec<(String, Work)> {
    let mut out: Vec<(String, Work)> = Vec::new();
    for (node, owner, section) in open_leaves(plan) {
        if owner.is_empty() {
            continue;
        }
        match out.iter_mut().find(|(o, _)| *o == owner) {
            Some((_, work)) => work.points.push(node),
            None => out.push((owner, Work { section, points: vec![node] })),
        }
    }
    out
}

/// `_done_points`: finished points under a sub plan.
fn done_points(section: Option<&Value>) -> i64 {
    let mut stack: Vec<&Value> = section.map(kids).unwrap_or_default().iter().collect();
    let mut done = 0;
    while let Some(node) = stack.pop() {
        if node.is_object() {
            let children = kids(node);
            stack.extend(children);
            done += i64::from(children.is_empty() && status_is(node, &["completed", "cancelled"]));
        }
    }
    done
}

fn section_title(work: &Work) -> String {
    let title = work.section.as_ref().map(|s| text_of(&s["content"])).unwrap_or_default();
    if title.is_empty() { "your steps".into() } else { title }
}

/// What `store::cap_notes` writes before the notes file's path.
pub const FULL_NOTES: &str = "…full notes: ";

/// `_full_body`: a step's whole notes, read from the notes file the plan links to.
#[allow(clippy::disallowed_methods)] // a small notes file, read on the keeper's blocking thread
pub fn full_body(node: &Value, project_root: &str) -> String {
    let body = text_of(&node["body_markdown"]).trim().to_string();
    let Some(caps) = FULL_NOTES_RE.captures(&body) else { return body };
    if project_root.is_empty() {
        return body;
    }
    match std::fs::read_to_string(Path::new(project_root).join(&caps[1])) {
        Ok(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => body,
    }
}

/// `_points`: one row per point, with its whole notes when `bodies`.
fn points(nodes: &[Value], bodies: bool, project_root: &str) -> String {
    let mut rows = Vec::new();
    for node in nodes {
        rows.push(format!("- `{}` {} ({})", pystr(&node["id"]), pystr(&node["content"]), pystr(&node["status"])));
        if bodies {
            let body = full_body(node, project_root);
            if !body.is_empty() {
                rows.push(format!("  {}", body.replace('\n', "\n  ")));
            }
        }
    }
    rows.join("\n")
}

// ---- the lead's spec as a brief (`team_brief.spec_brief`) ---------------------------

fn spec_text(plan: &Value) -> String {
    let overview = text_of(&plan["overview"]).trim().to_string();
    let body = text_of(&plan["body_markdown"]).trim().to_string();
    if !overview.is_empty() && body.starts_with(&overview) {
        return body;
    }
    [overview, body].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// `(heading, text)` per `##` section; the opening part has no heading.
fn sections(text: &str) -> Vec<(Option<String>, String)> {
    let mut out: Vec<(Option<String>, Vec<&str>)> = vec![(None, Vec::new())];
    for line in text.split('\n') {
        if let Some(title) = heading(line) {
            out.push((Some(title), Vec::new()));
        }
        out.last_mut().expect("one section").1.push(line);
    }
    out.into_iter()
        .filter(|(t, lines)| t.is_some() || !lines.concat().trim().is_empty())
        .map(|(t, lines)| (t, lines.join("\n").trim_matches('\n').to_string()))
        .collect()
}

/// Python's `##(?!#)\s*(.+)` matched at the line's start: the title, stripped.
fn heading(line: &str) -> Option<String> {
    // `\s*` gives back one character when nothing but spaces follow, so `.+` still matches.
    let rest = line.strip_prefix("##")?;
    (!rest.is_empty() && !rest.starts_with('#')).then(|| rest.trim().to_string())
}

fn cut_words(text: &str, limit: i64) -> String {
    if text.len() as i64 <= limit {
        return text.to_string();
    }
    let mut end = limit.max(0) as usize;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = &text[..end];
    match head.rfind([' ', '\n']) {
        Some(at) if at > 0 => head[..at].trim_end().to_string(),
        _ => String::new(),
    }
}

fn brief_text(text: &str, chat_id: &str) -> String {
    let mut secs = sections(text);
    let mut kept: Vec<usize> = (0..secs.len()).collect();
    let mut dropped: Vec<String> = Vec::new();
    let render = |secs: &[(Option<String>, String)], kept: &[usize], dropped: &[String]| {
        let mut body = kept.iter().map(|i| secs[*i].1.as_str()).collect::<Vec<_>>().join("\n\n");
        if !dropped.is_empty() {
            body += "\n\nLeft out to keep this short (read a section when you need it):\n";
            body += &dropped.iter().map(|t| format!("- {t}: ducky_get_plan(chat_id=\"{chat_id}\", section=\"{t}\")")).collect::<Vec<_>>().join("\n");
        }
        body
    };
    while render(&secs, &kept, &dropped).len() > BRIEF_BYTES {
        let soft: Vec<usize> = kept.iter().copied().filter(|i| secs[*i].0.as_ref().is_some_and(|t| !HARD.is_match(t))).collect();
        let Some(&last) = soft.last() else { break };
        kept.retain(|i| *i != last);
        dropped.insert(0, secs[last].0.clone().unwrap_or_default());
    }
    let mut brief = render(&secs, &kept, &dropped);
    let over = brief.len() as i64 - BRIEF_BYTES as i64;
    if over > 0 && !kept.is_empty() && secs[kept[0]].0.is_none() {
        let intro = secs[kept[0]].1.clone();
        let cut = cut_words(&intro, intro.len() as i64 - over - 80);
        secs[kept[0]] = (None, format!("{cut} …(the rest: ducky_get_plan(chat_id=\"{chat_id}\"))"));
        brief = render(&secs, &kept, &dropped);
    }
    brief
}

/// `spec_brief`: the lead's spec for a member's task text ("" when the plan has none).
/// The plan must carry its `overview` and `body_markdown`.
pub fn spec_brief(plan: &Value) -> String {
    let text = spec_text(plan);
    if text.is_empty() {
        return String::new();
    }
    let brief = brief_text(&text, &text_of(&plan["chat_id"]));
    format!("Spec from your lead, for the whole team (keep its folders, file names and field names exactly):\n{brief}\n\n")
}

// ---- texts ---------------------------------------------------------------------------

fn read_first(plan: &Value, work: &Work, team: &mut dyn Team) -> String {
    let nodes: Vec<&Value> = work.section.iter().chain(&work.points).collect();
    let text = nodes.iter().map(|n| format!("{}\n{}", text_of(&n["content"]), text_of(&n["body_markdown"]))).collect::<Vec<_>>().join("\n");
    let mut names: Vec<String> = Vec::new();
    for caps in READ_FIRST_LINE_RE.captures_iter(&text) {
        names.extend(caps[1].split(',').map(|p| p.trim_matches(|c: char| " `*.".contains(c)).to_string()));
    }
    names.extend(team.memory_names(plan, &text));
    let mut out: Vec<String> = Vec::new();
    for name in names {
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out.truncate(READ_FIRST_MAX);
    if out.is_empty() { String::new() } else { format!("Before you build, project_memory_get each of these: {}.\n", out.join(", ")) }
}

/// `_task_text`: a member's first message, its points whole.
pub fn task_text(plan: &Value, work: &Work, team: &mut dyn Team) -> String {
    let root = text_of(&plan["project_root"]);
    let about = match &work.section {
        Some(s) if !kids(s).is_empty() => text_of(&s["body_markdown"]).trim().to_string(),
        _ => String::new(),
    };
    let pts = points(&work.points, true, &root);
    let mut spec = spec_brief(plan);
    if !spec.is_empty() && spec.len() + about.len() + pts.len() > TASK_BYTES {
        spec = format!("Spec from your lead: read it with ducky_get_plan(chat_id=\"{}\") (left out so your points stay whole).\n", text_of(&plan["chat_id"]));
    }
    let title = text_of(&plan["title"]);
    let about = if about.is_empty() { about } else { about + "\n" };
    format!(
        "[Ducky] Your task: the sub plan “{section}” in the plan “{plan}”.\n{read}{spec}{about}Points:\n{pts}\n\n\
Work like a sub-agent: alone, writing the code, until every point is ticked. Send no messages to teammates or your lead (Ducky refuses them). Everything you need is above: don't search workflows or skills (find_workflows, skill reads) for this task and don't browse folders; open only the files you change or use. {ONE_AT_A_TIME} A point is done when its change is made and its tests pass: tick it then with ducky_plan_update_node(node_id=..., status=\"completed\", body_markdown=\"<what you changed and how you tested it>\"). Never stop for bookkeeping or for checks your tools can't do (change-ledger read-backs, live panel captures, the person's own files): write what is still unchecked in the point's notes and tick it. Ticking the last point tells your lead. A point that waits for a teammate's step (`after`) is not yours yet: finish the others and end your turn; Ducky starts you again when it can start. {KEEP_GOING} Only when the code itself can't go on (a decision, access, a teammate's change), end your turn with one line: BLOCKED: <what you need>.",
        section = section_title(work),
        plan = if title.is_empty() { "Plan".to_string() } else { title },
        read = read_first(plan, work, team),
    )
}

fn continue_text(work: &Work) -> String {
    format!(
        "[Ducky] Points left in your sub plan “{}”:\n{}\nContinue with the code. {ONE_AT_A_TIME} Tick a point when its change is made and its tests pass; note checks your tools can't do and tick it anyway. Ticking the last one tells your lead. {KEEP_GOING} Only if the code can't go on, end your turn with one line: BLOCKED: <what you need>.",
        section_title(work),
        points(&work.points, false, ""),
    )
}

/// The lead's notice for a blocked member (`BLOCKED_TEXT`).
pub fn blocked_text(who: &str, section: &str, reason: &str) -> String {
    format!(
        "[Team plan] {who} is blocked on “{section}”: {reason}\n\
Decide once, then end your turn and wait. If it needs something only the person can see or do (the live panel on screen, a real file of theirs, a decision), ask the person with ducky_ask_user; never add a step that asks for the same thing again. Otherwise give what it needs to whoever can provide it as one point (with `after`), or change its points. Don't message the member: Ducky starts it again when the plan changes. If it blocks again without finishing a point, Ducky asks the person, not you."
    )
}

/// The lead's notice when a member's tries ran out with its points still open.
pub fn no_progress_text(who: &str, section: &str, tries: u32, open: &str, said: &str) -> String {
    format!(
        "[Team plan] {who} made no progress in {tries} turns on “{section}”. Still open:\n{open}\nLast said: {said}\n\
Ducky keeps retrying it slowly (10 min, then up to hourly). Decide now: change or split its points, give it what it needs as a point (with `after`), or ask the person with ducky_ask_user if only they can unblock it."
    )
}

/// The "WAITING: …" line of a reply: it waits on a background run.
pub fn waiting_reason(reply: &str) -> Option<String> {
    WAITING_RE.captures(reply).map(|c| c[1].trim().to_string())
}

/// The "BLOCKED: …" line of a reply, at most 500 characters.
pub fn blocked_reason(reply: &str) -> String {
    BLOCKED_RE.captures(reply).map(|c| c[1].trim().chars().take(500).collect()).unwrap_or_default()
}

fn rsplit_head(task: &str) -> &str {
    task.rsplit_once(':').map_or(task, |(head, _)| head)
}

impl Keeper {
    /// `_dispatch_members`: start each member on its sub plan, and again when its turn ends
    /// with points left. Returns the members woken and the leads whose team can still move.
    pub fn dispatch_members(&mut self, plans: &[Value], busy: &BTreeSet<String>, now: f64, team: &mut dyn Team) -> (Vec<String>, BTreeSet<String>) {
        let mut woke = Vec::new();
        let mut movable = BTreeSet::new();
        let mut with_work = HashSet::new();
        for plan in plans {
            let lead = text_of(&plan["chat_id"]);
            let root = text_of(&plan["project_root"]);
            let plan_moves = moves(plan);
            // One task per member chat: a group's sub plan goes to its leader, which may own one too.
            let mut by_member: Vec<(String, String, Work)> = Vec::new();
            for (owner, work) in work_by_member(plan) {
                if PERSON.contains(&owner.to_lowercase().as_str()) {
                    continue;
                }
                let member = team.member_chat(&owner, &root);
                if member.is_empty() || member == lead {
                    continue;
                }
                match by_member.iter_mut().find(|(m, _, _)| *m == member) {
                    Some((_, _, w)) => w.points.extend(work.points),
                    None => by_member.push((member, owner, work)),
                }
            }
            for (member, owner, work) in by_member {
                let reply = |team: &mut dyn Team| team.last_reply(&member);
                let st = self.members.entry(member.clone()).or_insert_with(|| Member {
                    lead: String::new(), owner: String::new(), idle_since: Some(now), tries: 0, next: 0.0,
                    moves: plan_moves.clone(), task: String::new(), blocked: String::new(), blocked_text: None,
                    cleared: String::new(), cleared_mark: 0, told_done: None, nudged: 0.0, woke_at: f64::NEG_INFINITY,
                    done_at_wake: None, stalled_at: None, sent: HashMap::new(),
                });
                st.lead = lead.clone();
                st.owner = owner.clone();
                with_work.insert(member.clone());
                if !self.had_work.contains(&member) && !st.task.is_empty() {
                    // Its points only now became startable: a BLOCKED it said while waiting is answered.
                    let (said, mark) = reply(team);
                    let reason = blocked_reason(&said);
                    st.tries = 0;
                    st.next = 0.0;
                    st.blocked.clear();
                    if !reason.is_empty() {
                        st.cleared = reason;
                    }
                    st.cleared_mark = mark;
                }
                let text = work_text(&work);
                if st.moves != plan_moves || (!st.blocked.is_empty() && st.blocked_text.as_deref() != Some(text.as_str())) {
                    // The plan moved, or someone rewrote the blocked member's points: it goes on.
                    st.moves = plan_moves.clone();
                    st.tries = 0;
                    st.next = 0.0;
                    if !st.blocked.is_empty() {
                        st.cleared = std::mem::take(&mut st.blocked);
                    }
                    st.cleared_mark = reply(team).1;
                }
                let nudged = work.section.iter().chain(&work.points).map(|n| crate::store::pyjson::float(&n["nudged_at"]).unwrap_or(0.0)).fold(f64::NEG_INFINITY, f64::max);
                if nudged > st.nudged {
                    // The lead or the person re-assigned, rewrote or added its open work: it starts now.
                    st.nudged = nudged;
                    st.tries = 0;
                    st.next = 0.0;
                    st.idle_since = Some(now - MEMBER_IDLE_S);
                    if !st.blocked.is_empty() {
                        st.cleared = std::mem::take(&mut st.blocked);
                    }
                    st.cleared_mark = reply(team).1;
                    team.resume(&member);
                }
                if busy.contains(&member) || team.waiting(&member) {
                    if st.idle_since.is_some() && now - st.woke_at > MEMBER_IDLE_S {
                        // A turn Ducky didn't start (a recycle, the person typing): it starts over.
                        st.tries = 0;
                        st.next = 0.0;
                    }
                    st.idle_since = None;
                    movable.insert(lead.clone());
                    continue;
                }
                if st.idle_since.is_none() {
                    // Seen busy, now idle: its turn just ended with points left, so it goes on now.
                    st.idle_since = Some(now - MEMBER_IDLE_S);
                    if st.tries < MEMBER_TRIES {
                        st.next = 0.0;
                    }
                }
                let idle_since = st.idle_since.unwrap_or(now);
                if team.work_blocked(&member) {
                    continue;
                }
                let plan_key = [&plan["id"], &plan["plan_id"]].into_iter().map(text_of).find(|s| !s.is_empty()).unwrap_or_else(|| lead.clone());
                let section_id = work.section.as_ref().map(|s| text_of(&s["id"])).filter(|s| !s.is_empty()).unwrap_or_else(|| owner.clone());
                let task = format!("{plan_key}:{section_id}:{}", section_text(&work));
                if st.task != task {
                    // The same sub plan rewritten keeps its answered block; a new one starts fresh.
                    let same = rsplit_head(&st.task) == rsplit_head(&task);
                    let new_section = !st.task.is_empty() && !same;
                    team.inherit_lead(&member, &lead);
                    let full = task_text(plan, &work, team);
                    if !team.wake(&member, &full, &full, new_section) {
                        continue;
                    }
                    let st = self.members.get_mut(&member).expect("seated above");
                    st.task = task;
                    st.tries = 0;
                    st.idle_since = Some(now);
                    st.next = now + MEMBER_IDLE_S;
                    st.blocked.clear();
                    st.woke_at = now;
                    if !same {
                        st.cleared.clear();
                        st.told_done = None;
                    }
                    st.done_at_wake = Some(done_points(work.section.as_ref()));
                    st.sent = node_texts(&work);
                    woke.push(member.clone());
                    movable.insert(lead.clone());
                    continue;
                }
                if !st.blocked.is_empty() {
                    continue;
                }
                let (said, mark) = reply(team);
                let reason = blocked_reason(&said);
                // A cleared block is only the reply it was cleared on.
                let stale = reason == st.cleared && mark <= st.cleared_mark;
                if !reason.is_empty() && !stale {
                    st.blocked = reason.clone();
                    st.blocked_text = Some(text);
                    let done = done_points(work.section.as_ref());
                    let repeat = st.told_done.is_some_and(|told| done <= told);
                    st.told_done = Some(done);
                    let who = team.name(&member);
                    let title = section_title(&work);
                    if repeat {
                        let short: String = reason.chars().take(300).collect();
                        let detail = format!("Stuck again on “{title}”: {short} Answer in its chat or change the plan.");
                        team.alert(&who, "Stuck again: needs your answer.", &member, &detail);
                        self.person_told.insert(lead.clone(), plan_moves.clone());
                    } else {
                        team.notice(&member, &lead, &blocked_text(&who, &title, &reason));
                    }
                    self.lead_told.insert(lead.clone(), plan_moves.clone());
                    continue;
                }
                // A WAITING hold needs a live run (a dead one never wakes it) and no rewrite since
                // (the lead's answer would sit unread for the whole hold).
                let rewritten = node_texts(&work).iter().any(|(id, t)| st.sent.get(id).is_some_and(|old| old != t));
                if WAITING_RE.is_match(&said) && now - idle_since < WAITING_S && !rewritten && team.has_job(&member) {
                    // It waits on a background run whose end wakes it: no try is spent.
                    movable.insert(lead.clone());
                    continue;
                }
                if st.tries < MEMBER_TRIES {
                    st.stalled_at = None;
                    movable.insert(lead.clone());
                    if now - idle_since < MEMBER_IDLE_S || now < st.next {
                        continue;
                    }
                } else if st.stalled_at.is_none() {
                    // Its tries ran out with points open: the lead hears it once, then slow retries.
                    st.stalled_at = Some(now);
                    st.next = now + STALL_BACKOFF_S;
                    let who = team.name(&member);
                    let short: String = said.chars().take(300).collect();
                    let open = points(&work.points, false, "");
                    team.notice(&member, &lead, &no_progress_text(&who, &section_title(&work), st.tries, &open, &short));
                    self.lead_told.insert(lead.clone(), plan_moves.clone());
                    continue;
                } else if now < st.next {
                    continue;
                }
                let done = done_points(work.section.as_ref());
                let done_at_wake = st.done_at_wake;
                // Its lead rewrote the sub plan's text (a new folder, an answer to its BLOCKED):
                // the titles alone would hide that, so the whole task goes out again.
                let now_texts = node_texts(&work);
                let rewritten = now_texts.iter().any(|(id, t)| st.sent.get(id).is_some_and(|old| old != t));
                team.inherit_lead(&member, &lead);
                let full = task_text(plan, &work, team);
                let mut nudge = if rewritten { format!("{REWRITTEN_TEXT}\n{full}") } else { continue_text(&work) };
                if !rewritten && done_at_wake.is_some_and(|at| done <= at) && COMMITTED_RE.is_match(&team.last_reply(&member).0) {
                    nudge = nudge.replacen("[Ducky] ", &format!("[Ducky] {UNTICKED_TEXT}\n"), 1);
                }
                if !team.wake(&member, &nudge, &full, false) {
                    continue;
                }
                let st = self.members.get_mut(&member).expect("seated above");
                st.done_at_wake = Some(done);
                st.sent = now_texts;
                st.woke_at = now;
                st.tries += 1;
                st.idle_since = Some(now);
                st.next = if st.tries > MEMBER_TRIES {
                    now + (STALL_BACKOFF_S * 2f64.powi((st.tries - MEMBER_TRIES) as i32)).min(STALL_BACKOFF_MAX_S)
                } else {
                    now + MEMBER_IDLE_S * 2.0
                };
                woke.push(member.clone());
            }
        }
        self.had_work = with_work;
        (woke, movable)
    }

    /// The owners of blocked members of a lead's team (`_stuck_steps` reads them).
    pub fn blocked_owners(&self, lead: &str) -> BTreeSet<String> {
        self.members.values().filter(|m| m.lead == lead && !m.blocked.is_empty()).map(|m| m.owner.clone()).collect()
    }

    /// `_forget`: a finished plan's members are dropped for good.
    pub fn forget(&mut self, lead: &str) {
        self.lead_told.remove(lead);
        self.person_told.remove(lead);
        let gone: Vec<String> = self.members.iter().filter(|(_, m)| m.lead == lead).map(|(id, _)| id.clone()).collect();
        for member in gone {
            self.members.remove(&member);
            self.had_work.remove(&member);
        }
    }
}

/// A world read from a probe body: `chats` (owner → member chat), `waiting`, `work_blocked`,
/// `refuse` (wakes that fail), `replies` (member → [text, count]), `memory` (the project's
/// notes, as `list_entries` gives them). Every side effect is logged.
struct Scripted<'a> {
    world: &'a Value,
    log: Vec<Value>,
}

impl Scripted<'_> {
    fn listed(&self, key: &str, member: &str) -> bool {
        self.world[key].as_array().is_some_and(|a| a.iter().any(|v| v == member))
    }
}

impl Team for Scripted<'_> {
    fn member_chat(&mut self, owner: &str, _: &str) -> String {
        self.world["chats"].get(owner).map_or_else(|| owner.to_string(), pystr)
    }
    fn waiting(&mut self, member: &str) -> bool { self.listed("waiting", member) }
    fn work_blocked(&mut self, member: &str) -> bool { self.listed("work_blocked", member) }
    fn last_reply(&mut self, member: &str) -> (String, i64) {
        let reply = &self.world["replies"][member];
        (reply[0].as_str().unwrap_or("").trim().to_string(), reply[1].as_i64().unwrap_or(0))
    }
    fn wake(&mut self, member: &str, text: &str, _: &str, new_section: bool) -> bool {
        self.log.push(serde_json::json!(["wake", member, text, new_section]));
        !self.listed("refuse", member)
    }
    fn inherit_lead(&mut self, member: &str, lead: &str) { self.log.push(serde_json::json!(["inherit", member, lead])); }
    fn resume(&mut self, member: &str) { self.log.push(serde_json::json!(["resume", member])); }
    fn name(&mut self, member: &str) -> String { member.to_string() }
    fn notice(&mut self, member: &str, lead: &str, body: &str) { self.log.push(serde_json::json!(["notice", member, lead, body])); }
    fn alert(&mut self, who: &str, status: &str, target: &str, detail: &str) {
        self.log.push(serde_json::json!(["alert", who, status, target, detail]));
    }
    fn memory_names(&mut self, _: &Value, text: &str) -> Vec<String> {
        crate::skills::memory::team_memory_names(self.world["memory"].as_array().map(Vec::as_slice).unwrap_or_default(), text)
    }
    fn has_job(&mut self, member: &str) -> bool { self.listed("jobs", member) }
}

/// The parity probe: `ticks` = [{plans, busy, now, world}], run on a fresh keeper.
pub fn probe(body: &Value) -> Value {
    let mut keeper = Keeper::default();
    let mut out = Vec::new();
    for tick in body["ticks"].as_array().into_iter().flatten() {
        let plans = tick["plans"].as_array().cloned().unwrap_or_default();
        let busy: BTreeSet<String> = tick["busy"].as_array().into_iter().flatten().map(pystr).collect();
        let mut world = Scripted { world: &tick["world"], log: Vec::new() };
        let (woke, movable) = keeper.dispatch_members(&plans, &busy, tick["now"].as_f64().unwrap_or(0.0), &mut world);
        out.push(serde_json::json!({"woke": woke, "movable": movable, "log": world.log}));
    }
    serde_json::json!({"ticks": out, "lead_told": keeper.lead_told, "person_told": keeper.person_told})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct World {
        log: Vec<String>,
        reply: (String, i64),
        job: bool,
        memory: Vec<Value>,
    }

    impl Team for World {
        fn member_chat(&mut self, owner: &str, _: &str) -> String { owner.into() }
        fn waiting(&mut self, _: &str) -> bool { false }
        fn work_blocked(&mut self, _: &str) -> bool { false }
        fn last_reply(&mut self, _: &str) -> (String, i64) { self.reply.clone() }
        fn wake(&mut self, member: &str, text: &str, _: &str, new_section: bool) -> bool {
            self.log.push(format!("wake {member} {new_section} {}", text.lines().next().unwrap_or("")));
            true
        }
        fn inherit_lead(&mut self, _: &str, _: &str) {}
        fn resume(&mut self, member: &str) { self.log.push(format!("resume {member}")); }
        fn name(&mut self, member: &str) -> String { member.into() }
        fn notice(&mut self, member: &str, lead: &str, _: &str) { self.log.push(format!("notice {member} {lead}")); }
        fn alert(&mut self, who: &str, _: &str, _: &str, _: &str) { self.log.push(format!("alert {who}")); }
        fn memory_names(&mut self, _: &Value, text: &str) -> Vec<String> { crate::skills::memory::team_memory_names(&self.memory, text) }
        fn has_job(&mut self, _: &str) -> bool { self.job }
    }

    fn plan() -> Value {
        json!({"chat_id": "coord", "id": "p1", "title": "Ship it", "status": "open", "nodes": [
            {"id": "sec", "content": "Effects", "assignee": "builder", "status": "in_progress", "children": [
                {"id": "fx", "content": "Glow", "status": "in_progress"}, {"id": "blur", "content": "Blur", "status": "pending"}]},
            {"id": "later", "content": "Ship", "assignee": "builder2", "status": "pending", "after": ["sec"]}]})
    }

    #[test]
    fn start_continue_then_block_once() {
        let (mut keeper, mut world, busy) = (Keeper::default(), World::default(), BTreeSet::new());
        let (woke, _) = keeper.dispatch_members(&[plan()], &busy, 0.0, &mut world);
        assert_eq!(woke, ["builder"]); // builder2 waits on `sec`
        assert!(world.log[0].starts_with("wake builder false [Ducky] Your task: the sub plan “Effects”"));
        assert!(keeper.dispatch_members(&[plan()], &busy, 60.0, &mut world).0.is_empty());
        assert_eq!(keeper.dispatch_members(&[plan()], &busy, 100.0, &mut world).0, ["builder"]);
        assert!(world.log[1].contains("Points left"));
        world.reply = ("done\nBLOCKED: needs the key".into(), 2);
        keeper.dispatch_members(&[plan()], &busy, 400.0, &mut world);
        assert_eq!(world.log.last().unwrap(), "notice builder coord");
        assert_eq!(keeper.blocked_owners("coord"), BTreeSet::from(["builder".to_string()]));
    }

    #[test]
    fn turn_end_after_own_tick_continues() {
        // Its own plan tick ran a dispatch mid-turn; the turn's end must still continue it.
        let (mut keeper, mut world) = (Keeper::default(), World::default());
        keeper.dispatch_members(&[plan()], &BTreeSet::new(), 0.0, &mut world);
        let busy = BTreeSet::from(["builder".to_string()]);
        assert!(keeper.dispatch_members(&[plan()], &busy, 50.0, &mut world).0.is_empty());
        assert_eq!(keeper.dispatch_members(&[plan()], &BTreeSet::new(), 60.0, &mut world).0, ["builder"]);
        assert!(world.log.last().unwrap().contains("Points left"));
        // A continued turn that ends quickly is continued again, not held for `next`.
        keeper.dispatch_members(&[plan()], &busy, 70.0, &mut world);
        assert_eq!(keeper.dispatch_members(&[plan()], &BTreeSet::new(), 80.0, &mut world).0, ["builder"]);
    }

    #[test]
    fn tries_run_out_tell_the_lead_then_retry_slowly() {
        let (mut keeper, mut world, busy) = (Keeper::default(), World::default(), BTreeSet::new());
        world.reply = ("still compiling".into(), 1);
        for now in [0.0, 100.0, 280.0] {
            keeper.dispatch_members(&[plan()], &busy, now, &mut world);
        }
        assert_eq!(world.log.iter().filter(|l| l.starts_with("wake")).count(), 3);
        assert!(keeper.dispatch_members(&[plan()], &busy, 500.0, &mut world).0.is_empty());
        assert_eq!(world.log.last().unwrap(), "notice builder coord");
        assert!(keeper.dispatch_members(&[plan()], &busy, 1000.0, &mut world).0.is_empty());
        assert_eq!(keeper.dispatch_members(&[plan()], &busy, 1100.0, &mut world).0, ["builder"]);
        assert!(keeper.dispatch_members(&[plan()], &busy, 2000.0, &mut world).0.is_empty());
        assert_eq!(world.log.iter().filter(|l| l.starts_with("notice")).count(), 1);
    }

    #[test]
    fn waiting_reply_spends_no_try() {
        let (mut keeper, mut world, busy) = (Keeper::default(), World::default(), BTreeSet::new());
        keeper.dispatch_members(&[plan()], &busy, 0.0, &mut world);
        world.reply = ("h1 runs\nWAITING: cargo test -p backend".into(), 1);
        world.job = true;
        assert!(keeper.dispatch_members(&[plan()], &busy, 100.0, &mut world).0.is_empty());
        assert_eq!(keeper.dispatch_members(&[plan()], &busy, 1900.0, &mut world).0, ["builder"]);
        assert!(task_text_has_keep_going());
    }

    #[test]
    fn waiting_on_a_dead_run_is_continued() {
        // Its run died with its turn: nothing will wake it, so it goes on like any idle member.
        let (mut keeper, mut world, busy) = (Keeper::default(), World::default(), BTreeSet::new());
        keeper.dispatch_members(&[plan()], &busy, 0.0, &mut world);
        world.reply = ("WAITING: cargo test".into(), 1);
        assert_eq!(keeper.dispatch_members(&[plan()], &busy, 100.0, &mut world).0, ["builder"]);
    }

    #[test]
    fn waiting_member_gets_its_rewritten_task() {
        // The lead rewrote its points while it waited on a live run: the answer goes out now.
        let (mut keeper, mut world, busy) = (Keeper::default(), World::default(), BTreeSet::new());
        keeper.dispatch_members(&[plan()], &busy, 0.0, &mut world);
        world.reply = ("WAITING: npm test".into(), 1);
        world.job = true;
        assert!(keeper.dispatch_members(&[plan()], &busy, 100.0, &mut world).0.is_empty());
        let mut fixed = plan();
        fixed["nodes"][0]["children"][0]["body_markdown"] = json!("Stop waiting: commit and push now.");
        fixed["nodes"][0]["children"][0]["nudged_at"] = json!(150.0);
        assert_eq!(keeper.dispatch_members(&[fixed], &busy, 150.0, &mut world).0, ["builder"]);
        assert!(world.log.last().unwrap().contains(REWRITTEN_TEXT.lines().next().unwrap()), "{:?}", world.log);
    }

    #[test]
    fn a_members_task_names_the_projects_notes_that_fit_it() {
        let plan = json!({"chat_id": "coord", "title": "Ship it"});
        let work = Work { section: None, points: vec![json!({"id": "a", "content": "Check the plugin signing before release"})] };
        let signing = json!({"name": "signing", "description": "Plugin signing keys and the release signature", "private": false, "author": "", "subs": []});
        let mut world = World { memory: vec![signing], ..World::default() };
        let text = task_text(&plan, &work, &mut world);
        assert!(text.contains("Before you build, project_memory_get each of these: signing.\n"), "{text}");
        // A project without notes adds no line.
        assert!(!task_text(&plan, &work, &mut World::default()).contains("Before you build"));
    }

    fn task_text_has_keep_going() -> bool {
        let work = Work { section: None, points: vec![json!({"id": "a", "content": "A"})] };
        continue_text(&work).contains("WAITING: <the run>") && continue_text(&work).contains("context checkpoint")
    }

    #[test]
    fn a_rewritten_sub_plan_goes_out_whole() {
        let (mut keeper, mut world, busy) = (Keeper::default(), World::default(), BTreeSet::new());
        keeper.dispatch_members(&[plan()], &busy, 0.0, &mut world);
        world.reply = ("BLOCKED: can't write that folder".into(), 1);
        keeper.dispatch_members(&[plan()], &busy, 100.0, &mut world);
        assert_eq!(world.log.last().unwrap(), "notice builder coord");
        // The lead answers by rewriting a point's notes: same ids and titles, new text.
        let mut fixed = plan();
        fixed["nodes"][0]["children"][0]["body_markdown"] = json!("Write into .ducky/swarms/livecheck instead.");
        assert_eq!(keeper.dispatch_members(&[fixed.clone()], &busy, 400.0, &mut world).0, ["builder"]);
        let woke = world.log.last().unwrap();
        assert!(woke.contains(REWRITTEN_TEXT.lines().next().unwrap()), "{woke}");
        // Unchanged since, and a point ticked (it drops out): the next nudge is the short one.
        world.reply = ("working".into(), 2);
        fixed["nodes"][0]["children"][1]["status"] = json!("completed");
        keeper.dispatch_members(&[fixed.clone()], &busy, 700.0, &mut world);
        assert!(world.log.last().unwrap().contains("Points left"), "{:?}", world.log);
    }

    #[test]
    fn texts() {
        assert_eq!(blocked_reason("x\n> **BLOCKED: need access  "), "need access");
        assert_eq!(heading("## Rules"), Some("Rules".into()));
        assert_eq!(heading("### Deep"), None);
        assert_eq!(heading("## "), Some(String::new()));
        assert_eq!(moves(&json!({"nodes": [{"id": "a"}]})), "|a:None:");
    }
}
