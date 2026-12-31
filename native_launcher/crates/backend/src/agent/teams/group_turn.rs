//! A message to a group runs its members' turns (`group_orchestrator.py`): who answers it
//! (an @name, @lead, a roll call, else the router), each member's prompt, the member's run,
//! the replies posted to the group chat and copied to every member, @mention hops, a
//! group's Stop, and the note a member's own turn leaves in the groups above it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use crate::agent::plans::team::chat;
use crate::agent::turn::run::BoxFuture;
use crate::agent::turn::state::RUNS;
use crate::api::chats::for_teams::{self as chats, author_payload};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

/// ponytail: a hard hop budget stops @mention ping-pong; raise it if roundtables need
/// longer teammate chains.
const HOP_BUDGET: usize = 4;
const TRANSCRIPT_LINES: usize = 10;
const NESTED_DEPTH: usize = 3;
const MAX_PARALLEL: usize = 8;
pub const BUSY: &str = "busy";
pub const LATER: &str = "later";
const RELAYED: [&str; 7] = ["tool", "tool_done", "file_guard", "status", "plan_updated", "thinking", "thinking_delta"];

static ROUNDTABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(who'?s?\s+(in|here|present|around|this)|who\s+are\s+(you|here)|introduce\s+(yourself|yourselves)|say\s+(hi|hello)|everyone|everybody|all\s+of\s+you|roll\s*call|what('?s| is)\s+everyone)\b",
    )
    .expect("a valid pattern")
});
// `(?<![\w@])` has no lookbehind here: the mark before the @ is matched instead.
static LEADER_MENTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[^\w@])@(?:leader|lead)\b").expect("a valid pattern"));
static SENDER_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[ducky:agent-message\] from (?:(.*?) \(chat [^)\s]+\)|chat (\S+))").expect("a valid pattern"));
static FENCE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\[ducky:untrusted-content [^\]]*\].*|<<<(?:end )?(?:untrusted:[\w-]+|agent-text)>>>)$").expect("a valid pattern"));
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z]{4,}").expect("a valid pattern"));

// --------------------------------------------------------------------------- pure parts

/// `str(row.get(key) or "").strip()`.
fn field(row: &Value, key: &str) -> String {
    row.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

/// `member_display_name`.
pub fn display(member: &Value) -> String {
    pystr(&author_payload(member)["name"])
}

fn chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// `wants_all_speakers`: a roll call, so every member answers.
pub fn wants_all_speakers(question: &str) -> bool {
    ROUNDTABLE.is_match(question)
}

fn aliases(member: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in ["name", "ducky_name"] {
        let name = field(member, key);
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `extract_mention_target`: (member, question) for the first @OtherName, longest names
/// first so "@Level Designer" is not cut at "@Level".
pub fn extract_mention_target(reply: &str, members: &[Value], self_name: &str) -> Option<(Value, String)> {
    let me = self_name.trim().to_lowercase();
    let mut rows: Vec<(String, &Value)> = members.iter().flat_map(|m| aliases(m).into_iter().map(move |a| (a, m))).collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.0.chars().count()));
    let low = reply.to_lowercase();
    let mut best: Option<(usize, &Value, usize)> = None;
    for (name, m) in rows {
        if name.to_lowercase() == me || aliases(m).iter().any(|a| a.to_lowercase() == me) {
            continue;
        }
        let needle = format!("@{}", name.to_lowercase());
        let compact = needle.replace(' ', "");
        let Some((at, end)) = low.find(&needle).map(|at| (at, at + needle.len())).or_else(|| low.find(&compact).map(|at| (at, at + compact.len()))) else { continue };
        if best.is_none_or(|(b_at, _, b_end)| at < b_at || (at == b_at && end > b_end)) {
            best = Some((at, m, end));
        }
    }
    let (_, target, end) = best?;
    // ponytail: offsets are the lowered text's; a letter whose lower case is longer shifts them.
    let skip = low[..end].chars().count();
    let rest: String = reply.chars().skip(skip).collect();
    let question = if rest.trim().is_empty() { reply.trim() } else { rest.trim() };
    Some((target.clone(), question.to_string()))
}

/// `_transcript_snippet`: the group's last messages, one line each.
pub fn transcript_snippet(messages: &[Value]) -> String {
    let first = |m: &Value, keys: [&str; 2]| keys.iter().map(|k| field(m, k)).find(|t| !t.is_empty()).unwrap_or_default();
    let mut lines = Vec::new();
    for m in &messages[messages.len().saturating_sub(TRANSCRIPT_LINES)..] {
        match m["role"].as_str() {
            Some("user") => {
                let text = first(m, ["text", "content"]);
                if !text.is_empty() {
                    lines.push(format!("User: {text}"));
                }
            }
            Some("assistant") => {
                let text = first(m, ["content", "text"]);
                if !text.is_empty() {
                    let name = field(&m["author"], "name");
                    lines.push(format!("{}: {text}", if name.is_empty() { "Ducky" } else { &name }));
                }
            }
            _ => {}
        }
    }
    lines.join("\n")
}

/// What a member's prompt is made of (`build_member_prompt`'s keywords).
#[derive(Default)]
pub struct Prompt<'a> {
    pub member_name: &'a str,
    pub members: &'a [Value],
    pub transcript: &'a str,
    pub message: &'a str,
    pub from_name: &'a str,
    pub roundtable: bool,
    pub is_leader: bool,
    /// The member's lane: null = unrestricted, else its globs.
    pub lane: Value,
    pub leader_name: &'a str,
}

/// `build_member_prompt`.
pub fn build_member_prompt(p: &Prompt) -> String {
    let name = p.member_name;
    let roster = p.members.iter().map(display).collect::<Vec<_>>().join(", ");
    let roster = if roster.is_empty() { name.to_string() } else { roster };
    let mut my_role = String::new();
    if let Some(m) = p.members.iter().find(|m| display(m) == name || field(m, "name") == name) {
        let role = field(m, "name");
        if !role.is_empty() && role.to_lowercase() != name.to_lowercase() {
            my_role = role;
        }
    }
    let others: Vec<String> = p.members.iter().filter(|m| display(m) != name && field(m, "name") != name).map(display).collect();
    let mention_hint = match others.first() {
        Some(first) => format!(
            "To ask a teammate for help, write @{first} followed by your question (other teammates: {}).",
            others.iter().map(|n| format!("@{n}")).collect::<Vec<_>>().join(", ")
        ),
        None => "You are the only ducky in this group — answer the user directly.".into(),
    };
    let role = if my_role.is_empty() { String::new() } else { format!(" (role: {my_role})") };
    let lead = if p.is_leader { " — GROUP LEADER" } else { "" };
    let mut bits = vec![
        format!("You are \"{name}\"{role}{lead} in a multi-ducky group chat with: {roster}."),
        "You keep your own tools, skills, and memory in this conversation.".into(),
        mention_hint,
        "Speak as yourself. Keep answers useful and concise for a live voice roundtable.".into(),
        "Do not pretend to be another ducky.".into(),
        "When the user asks for a plan, roadmap, or execution-ready checklist: 1) create or update a real Plan with ducky_create_plan / ducky_update_plan on THIS conversation (not chat-only text); 2) then reply in the group in 1–3 short lines: what you own, the exact plan title, and that it's ready to open — e.g. 'Plan ready: Island room kit (open my Plan tab)'. Do not invent URLs; the UI links the plan from your create_plan call.".into(),
    ];
    bits.extend(lane_prompt_bits(name, p.members, &p.lane, p.leader_name, p.is_leader));
    if p.is_leader {
        bits.push("As group leader: you speak for this group to peer/parent group leaders. Break work into ONE plan in your own chat, never a plan per member: give each member one sub plan (a section assigned to it with ducky_plan_update_node assignee=<member>, its points inside); assigning a sub plan starts its member. Before spawning parallel members, partition the work into disjoint write lanes (ducky_spawn_chat(write_allowed=[...]) or ducky_group_set_lane); keep shared files such as module_declarations.verse in your own lane; review changeset_list before compiling. Members work their sub plans alone: no status rounds, summaries or check-ins; you hear when a sub plan is finished or a member is blocked.".into());
    }
    if p.roundtable {
        bits.push("This is a roll-call / presence question. Answer in ONE short line as yourself (who you are / that you're here). Do not summarize the whole group.".into());
    }
    if !p.transcript.trim().is_empty() {
        bits.push(format!("Recent group transcript:\n{}", p.transcript.trim()));
    }
    bits.push(format!("Current message from {}:\n{}", p.from_name, p.message.trim()));
    bits.join("\n\n")
}

/// `lane_prompt_bits`: the member's write lane and its teammates' lanes.
pub fn lane_prompt_bits(member_name: &str, members: &[Value], lane: &Value, leader_name: &str, is_leader: bool) -> Vec<String> {
    let globs = |lane: &Value| lane.as_array().into_iter().flatten().map(pystr).collect::<Vec<_>>();
    let ask = if !leader_name.is_empty() && !is_leader { "end your turn with BLOCKED: <the file you need>" } else { "ask the user to change it" };
    let mut bits = Vec::new();
    if !lane.is_null() {
        let mine = globs(lane);
        let shown = if mine.is_empty() { "(read-only: no file writes)".to_string() } else { mine.join(", ") };
        bits.push(format!("Your write lane: {shown}. Every file you create, edit, rename or delete must stay inside it; out-of-lane writes are refused — do not retry them, {ask}."));
    }
    let teammates: Vec<String> = members
        .iter()
        .filter(|m| display(m) != member_name && !m["write_allowed"].is_null())
        .map(|m| {
            let theirs = globs(&m["write_allowed"]);
            format!("{} → {}", display(m), if theirs.is_empty() { "(read-only)".to_string() } else { theirs.join(", ") })
        })
        .collect();
    if !teammates.is_empty() {
        bits.push(format!("Teammate lanes (a change you need in one of them: BLOCKED: <file and change>, not a message): {}.", teammates.join("; ")));
    }
    bits
}

/// `pick_member_for_question`'s model ask: (system, user).
fn router_prompt(question: &str, members: &[Value], profiles: &[Value]) -> (String, String) {
    let lines: Vec<String> = members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let p = profile_of(m, profiles);
            let when = field(&p, "when_to_use");
            let personality = chars(&field(&p, "ducky_personality"), 200);
            let personality = if personality.is_empty() { String::new() } else { format!("; personality: {personality}") };
            format!("{}. {} — when_to_use: {}{personality}", i + 1, pystr(&m["name"]), if when.is_empty() { "(general)" } else { &when })
        })
        .collect();
    let system = "You route a user question to the best specialist ducky. Reply with ONLY the member number (an integer). No other text.";
    let user = format!("Duckies:\n{}\n\nUser question:\n{}\n\nBest member number:", lines.join("\n"), chars(question.trim(), 4000));
    (system.into(), user)
}

fn profile_of(member: &Value, profiles: &[Value]) -> Value {
    let pid = field(member, "profile_id");
    profiles.iter().rfind(|p| field(p, "id") == pid).cloned().unwrap_or(json!({}))
}

/// The router's fallback: the member whose name and profile share the most words with
/// the question, else the first.
pub fn keyword_pick(question: &str, members: &[Value], profiles: &[Value]) -> usize {
    let q = question.to_lowercase();
    let (mut best, mut best_score) = (0, 0);
    for (i, m) in members.iter().enumerate() {
        let p = profile_of(m, profiles);
        let blob = [field(m, "name"), field(&p, "when_to_use"), chars(&field(&p, "ducky_personality"), 300)].join(" ").to_lowercase();
        let score = WORD.find_iter(&blob).filter(|w| q.contains(w.as_str())).count();
        if score > best_score {
            (best, best_score) = (i, score);
        }
    }
    best
}

/// `group_leader_member`: the designated leader's row, else the first duck that is not a
/// nested group, else the first row.
pub fn group_leader_member(group: &Value, rows: &[Value]) -> Option<Value> {
    let lead = field(group, "leader_conv_id");
    let by_lead = rows.iter().find(|m| !lead.is_empty() && field(m, "member_conv_id") == lead);
    by_lead.or_else(|| rows.iter().find(|m| !truthy(&m["is_group"]))).or(rows.first()).cloned()
}

/// `is_group_turn_prompt`: a turn this runner gave a member, not a private message.
pub fn is_group_turn_prompt(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("You are \"") && t.contains("multi-ducky group chat")
}

fn message_plain_text(msg: &Value) -> String {
    if truthy(&msg["group_briefing"]) {
        return String::new();
    }
    match (&msg["text"], &msg["content"]) {
        (Value::String(t), _) if !t.trim().is_empty() => t.trim().into(),
        (_, Value::String(c)) => c.trim().into(),
        _ => String::new(),
    }
}

/// `_turn_origin`: (who asked, what they asked) for the row that started a member's turn.
pub fn turn_origin(plain: &str) -> (String, String) {
    let after = |prefix: &str| plain[prefix.len()..].trim().to_string();
    if plain.starts_with("[Team plan]") {
        return ("Team plan update".into(), after("[Team plan]"));
    }
    if plain.starts_with("[Ducky keeper]") {
        return ("Ducky keeper".into(), after("[Ducky keeper]"));
    }
    if let Some(rest) = plain.strip_prefix("Reports you have not acted on") {
        return ("Reports waiting".into(), rest.trim_matches([' ', ':', '\n']).to_string());
    }
    const NOTICE: &str = "[ducky:agent-notice]";
    const MESSAGE: &str = "[ducky:agent-message]";
    if plain.starts_with(NOTICE) {
        let first = plain.lines().find_map(|ln| ln.strip_prefix(NOTICE)).map(str::trim).unwrap_or_default();
        return ("Team notice".into(), first.to_string());
    }
    if plain.starts_with(MESSAGE) {
        let (mut sender, mut kind, mut body) = ("Another ducky".to_string(), "Message from", Vec::new());
        for line in plain.lines() {
            if let Some(found) = SENDER_LINE.captures(line.trim()) {
                sender = match (found.get(1), found.get(2)) {
                    (Some(name), _) if !name.as_str().is_empty() => name.as_str().trim().to_string(),
                    (_, id) => format!("chat {}", chars(id.map_or("", |id| id.as_str()), 8)).trim().to_string(),
                };
                continue;
            }
            if line.starts_with(MESSAGE) {
                if line.contains("assignment from your group leader") {
                    kind = "Assignment from";
                } else if line.contains("Urgent, from your group leader") {
                    kind = "Urgent from";
                } else if line.contains("This answers your request") && kind != "Assignment from" {
                    kind = "Answer from";
                }
                continue;
            }
            if !FENCE_LINE.is_match(line.trim()) {
                body.push(line);
            }
        }
        return (format!("{kind} {sender}"), body.join("\n").trim().to_string());
    }
    ("The user asked me privately".into(), plain.to_string())
}

fn truncate_brief(text: &str) -> String {
    let t = text.replace('\n', " ").trim().to_string();
    if t.chars().count() <= 1200 { t } else { chars(&t, 1199) + "…" }
}

fn waiting_note(why: &str) -> &'static str {
    if why == BUSY {
        "Busy with my current task. Your message is next in line; my answer will be posted here."
    } else {
        "Still working on it. My answer will be posted here when I'm done."
    }
}

// --------------------------------------------------------------------------- state

/// Each running group's Stop flag, in start order (`_group_sessions`).
static GROUPS: LazyLock<Mutex<Vec<(String, Arc<AtomicBool>)>>> = LazyLock::new(Mutex::default);
/// A group message a member owes an answer to: member → (group, late) (`_group_turns`).
static OWED: LazyLock<Mutex<HashMap<String, (String, bool)>>> = LazyLock::new(Mutex::default);
/// The last member turn each member's note was posted for (`_announced_turns`).
/// ponytail: the turn's (count, asked, reply) itself is kept, not its hash.
static ANNOUNCED: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
static ANNOUNCING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `is_group_running`.
pub fn is_group_running(group_id: &str) -> bool {
    lock(&GROUPS).iter().any(|(id, stop)| id == group_id && !stop.load(Ordering::SeqCst))
}

/// `cancel_group_run`: the group's round stops after the member turn it waits on.
pub fn cancel_group_run(group_id: &str) {
    if let Some((_, stop)) = lock(&GROUPS).iter().find(|(id, _)| id == group_id) {
        stop.store(true, Ordering::SeqCst);
    }
}

/// `list_group_running_ids`.
pub fn list_group_running_ids() -> Vec<String> {
    lock(&GROUPS).iter().filter(|(_, stop)| !stop.load(Ordering::SeqCst)).map(|(id, _)| id.clone()).collect()
}

fn track(member: &str, group: &str, late: bool) {
    lock(&OWED).insert(member.into(), (group.into(), late));
}

fn settle(member: &str, answered: bool) {
    let mut owed = lock(&OWED);
    if answered {
        owed.remove(member);
    } else if let Some(entry) = owed.get_mut(member) {
        entry.1 = true;
    }
}

/// `_take_late_group_turn`: the group a late answer goes to ("" when none is owed).
fn take_late(member: &str) -> String {
    let mut owed = lock(&OWED);
    match owed.get(member) {
        Some((group, true)) => {
            let group = group.clone();
            owed.remove(member);
            group
        }
        _ => String::new(),
    }
}

// --------------------------------------------------------------------------- the runner

/// One member's run for the group.
pub struct MemberTurn {
    pub member_id: String,
    pub group_id: String,
    pub badge: Value,
    pub author: Value,
    pub prompt: String,
    pub mode: String,
    pub timeout_sec: f64,
    pub cancel_on_timeout: bool,
    pub run_id: String,
    pub relay_thinking: bool,
}

/// What runs members: the app's turns, or a test's fake.
pub trait Turns: Send + Sync {
    fn busy(&self, conv_id: &str) -> bool;
    /// `{status, assistant_text, error}`; a busy member gets the prompt next in line.
    fn run(&self, turn: MemberTurn) -> BoxFuture<'static, Value>;
}

/// The member's own runner, with its hub registered while it runs.
struct Live(Arc<Api>);

impl Turns for Live {
    fn busy(&self, conv_id: &str) -> bool {
        RUNS.is_running(conv_id)
    }

    fn run(&self, t: MemberTurn) -> BoxFuture<'static, Value> {
        let api = Arc::clone(&self.0);
        Box::pin(async move {
            let before = last_reply(&api, &t.member_id).await.1;
            let since = api.push.head();
            let relay = tokio::spawn(relay(Arc::clone(&api), since, t.member_id.clone(), t.group_id.clone(), t.run_id.clone(), t.author.clone(), t.relay_thinking));
            let wait = crate::agent::turn::agents::group_member_chat_and_wait;
            let mut out = wait(&t.member_id, &t.group_id, &t.badge, &t.author, &t.prompt, &t.mode, t.timeout_sec, t.cancel_on_timeout).await;
            relay.abort();
            if out["status"] == "done" {
                let (reply, count) = last_reply(&api, &t.member_id).await;
                // A turn that wrote no reply must not answer with the one before it.
                out["assistant_text"] = json!(if count > before { reply } else { String::new() });
            }
            out
        })
    }
}

async fn last_reply(api: &Api, conv_id: &str) -> (String, i64) {
    let (Ok(who), Ok(repo)) = (api.repos.who().await, api.repos.chats().await) else { return (String::new(), 0) };
    repo.last_reply(who, conv_id.into()).await.unwrap_or_default()
}

/// `_member_push_to_group`: the member's tool, status and plan events shown on the group
/// feed as they happen.
async fn relay(api: Arc<Api>, mut since: u64, member: String, group: String, run_id: String, author: Value, thinking: bool) {
    loop {
        let page = api.push.poll(since, Duration::from_secs(20)).await;
        since = page.cursor.max(since);
        let relayed = |e: &Value| {
            let kind = pystr(&e["type"]);
            pystr(&e["conv_id"]) == member && RELAYED.contains(&kind.as_str()) && (thinking || !kind.starts_with("thinking"))
        };
        let events: Vec<Value> = page
            .events
            .into_iter()
            .filter(relayed)
            .map(|mut e| {
                e["conv_id"] = json!(group);
                e["run_id"] = json!(run_id);
                e["author"] = author.clone();
                e
            })
            .collect();
        if !events.is_empty() {
            api.publish(events);
        }
    }
}

async fn messages(api: &Api, conv_id: &str) -> Vec<Value> {
    let (Ok(who), Ok(repo)) = (api.repos.who().await, api.repos.chats().await) else { return Vec::new() };
    repo.messages_get(who, conv_id.into()).await.unwrap_or_default()
}

/// A row added to the chat's end; false when the chat is gone.
async fn append(api: &Api, conv_id: &str, message: Value) -> bool {
    let (Ok(who), Ok(repo)) = (api.repos.who().await, api.repos.chats().await) else { return false };
    let stored = repo.upsert_run_message(who, conv_id.into(), String::new(), message, crate::store::now(), None).await;
    stored.is_ok_and(|row| row.get("skipped").is_none())
}

async fn roster(api: &Api, group_id: &str) -> (Option<Value>, Vec<Value>) {
    let _ = chats::sync_group_members(api, group_id).await;
    let Some(group) = chat(api, group_id).await.filter(|g| truthy(&g["is_group"])) else { return (None, Vec::new()) };
    let roots = chats::lane_roots(api).await.unwrap_or_default();
    let rows = super::members(&group, &roots).into_iter().map(Value::Object).collect();
    (Some(group), rows)
}

/// One group round.
#[derive(Clone)]
struct Round {
    api: Arc<Api>,
    turns: Arc<dyn Turns>,
    group_id: String,
    run_id: String,
    mode: String,
    timeout_sec: f64,
    stop: Arc<AtomicBool>,
}

impl Round {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn event(&self, kind: &str, text: &str) -> Value {
        json!({"type": kind, "text": text, "conv_id": self.group_id, "run_id": self.run_id})
    }

    fn publish(&self, events: Vec<Value>) {
        self.api.publish(events);
    }
}

/// `resolve_nested_representative`: a nested group answers through its leader, shown as
/// "Subgroup — Leader". (who runs, the badge shown); no one runs for an empty group.
fn resolve<'a>(api: &'a Api, speaker: Value, seen: &'a mut HashSet<String>, depth: usize) -> BoxFuture<'a, (Option<Value>, Value)> {
    Box::pin(async move {
        if !truthy(&speaker["is_group"]) {
            return (Some(speaker.clone()), speaker);
        }
        let gid = field(&speaker, "member_conv_id");
        if gid.is_empty() || seen.contains(&gid) || depth >= NESTED_DEPTH {
            return (None, speaker);
        }
        seen.insert(gid.clone());
        let (Some(sub), leafs) = roster(api, &gid).await else { return (None, speaker) };
        let Some(pick) = group_leader_member(&sub, &leafs) else { return (None, speaker) };
        let leaf = !truthy(&pick["is_group"]);
        let (Some(run_as), publish_as) = resolve(api, pick, seen, depth + 1).await else { return (None, speaker) };
        let (group_label, rep_label) = (display(&speaker), display(&run_as));
        let mut badge = if leaf { run_as.clone() } else { publish_as };
        let name = pystr(&badge["name"]);
        badge["name"] = json!(if name.contains(" — ") { format!("{group_label} — {name}") } else { format!("{group_label} — {rep_label}") });
        let color = [field(&speaker, "color"), field(&badge, "color")].into_iter().find(|c| !c.is_empty()).unwrap_or_default();
        badge["color"] = json!(color);
        badge["is_group"] = json!(false);
        let inner = |key: &str| badge[key].as_array().into_iter().flatten().map(|x| pystr(x).trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
        let (path, ids) = (inner("group_path"), inner("group_id_path"));
        badge["group_path"] = json!(std::iter::once(group_label.clone()).chain(path.into_iter().filter(|x| *x != group_label)).collect::<Vec<_>>());
        badge["group_id_path"] = json!(std::iter::once(gid.clone()).chain(ids.into_iter().filter(|x| *x != gid)).collect::<Vec<_>>());
        (Some(run_as), badge)
    })
}

async fn prepare(r: &Round, member: Value) -> (Option<Value>, Value) {
    let mut seen = HashSet::from([r.group_id.clone()]);
    resolve(&r.api, member, &mut seen, 0).await
}

/// `pick_member_for_question`: the model picks a member by number, else the words match.
/// ponytail: the app's default model answers (Python needs an API model for it); any
/// failure or a slow answer (20 s) falls back to the words.
async fn pick_member(question: &str, members: &[Value], profiles: &[Value]) -> Option<Value> {
    if members.len() < 2 {
        return members.first().cloned();
    }
    if let Some(pool) = crate::plugins::pool() {
        let (system, user) = router_prompt(question, members, profiles);
        let fields = json!({"model": "", "system": system, "prompt": user, "usage_agent": "group_router"});
        if let Ok(out) = pool.for_plugin("").call("complete", fields, Duration::from_secs(20)).await {
            let digits: String = pystr(&out["text"]).trim().chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
            if let Some(m) = digits.parse::<usize>().ok().filter(|n| (1..=members.len()).contains(n)).map(|n| &members[n - 1]) {
                return Some(m.clone());
            }
        }
    }
    members.get(keyword_pick(question, members, profiles)).cloned()
}

/// `route_user_message`: the member @named, the leader for @lead, else the router's pick.
async fn route(group: &Value, text: &str, members: &[Value], profiles: &[Value]) -> Option<Value> {
    if let Some((named, _)) = extract_mention_target(text, members, "") {
        return Some(named);
    }
    if LEADER_MENTION.is_match(text) {
        if let Some(leader) = group_leader_member(group, members) {
            return Some(leader);
        }
    }
    pick_member(text, members, profiles).await
}

/// `_run_member_turn`: (the badge shown, the reply, why there is none).
async fn member_turn(r: &Round, speaker: &Value, badge: Value, members: &[Value], text: &str, from: &str, roundtable: bool) -> (Value, String, String) {
    if r.stopped() {
        return (badge, String::new(), "cancelled".into());
    }
    let group = chat(&r.api, &r.group_id).await;
    let transcript = if group.is_some() { transcript_snippet(&messages(&r.api, &r.group_id).await) } else { String::new() };
    let leader_id = group.as_ref().map(|g| field(g, "leader_conv_id")).unwrap_or_default();
    let member_id = field(speaker, "member_conv_id");
    let leader_name = members.iter().find(|m| field(m, "member_conv_id") == leader_id).map(display).unwrap_or_default();
    let prompt_name = display(speaker);
    let prompt = build_member_prompt(&Prompt {
        member_name: &prompt_name,
        members,
        transcript: &transcript,
        message: text,
        from_name: from,
        roundtable,
        is_leader: !leader_id.is_empty() && member_id == leader_id,
        lane: speaker["write_allowed"].clone(),
        leader_name: &leader_name,
    });
    let author = author_payload(&badge);
    let external = chat(&r.api, &member_id).await.map(|c| field(&c, "coding_agent").to_lowercase()).is_some_and(|a| !a.is_empty() && a != "ducky");
    let busy = r.turns.busy(&member_id);
    let turn = MemberTurn {
        member_id: member_id.clone(),
        group_id: r.group_id.clone(),
        badge: badge.clone(),
        author,
        prompt,
        mode: if r.mode.is_empty() { "agent".into() } else { r.mode.clone() },
        timeout_sec: r.timeout_sec,
        cancel_on_timeout: !external,
        run_id: r.run_id.clone(),
        relay_thinking: !roundtable,
    };
    // Busy with its own work: a group message never stops it. It goes next in line.
    track(&member_id, &r.group_id, busy);
    let result = r.turns.run(turn).await;
    if busy {
        return (badge, String::new(), BUSY.into());
    }
    if external && result["status"] == "timeout" && !r.stopped() {
        settle(&member_id, false);
        return (badge, String::new(), LATER.into());
    }
    settle(&member_id, true);
    if r.stopped() {
        return (badge, String::new(), "cancelled".into());
    }
    let reply = pystr(&result["assistant_text"]).trim().to_string();
    if result["status"] != "done" || reply.is_empty() {
        let err = field(&result, "error");
        return (badge, String::new(), if err.is_empty() { "Member did not reply".into() } else { err });
    }
    show_member_plan(r, &member_id, &badge).await;
    (badge, reply, String::new())
}

/// A member's plan on the group feed (no chat-to-chat nesting).
async fn show_member_plan(r: &Round, member_id: &str, badge: &Value) {
    let Ok(Some(plan)) = crate::agent::plans::store::load_plan(&r.api, member_id, "").await else { return };
    if plan.is_empty() {
        return;
    }
    crate::agent::plans::store::push_plan_updated(&r.api, &plan);
    if r.run_id.is_empty() {
        return;
    }
    let plan = Value::Object(plan);
    let title = field(&plan, "title");
    let progress = crate::agent::plans::tree::progress(&plan);
    let text = format!("{} created plan “{}” ({} steps) — open Plan tab", display(badge), if title.is_empty() { "Plan" } else { &title }, progress.get("total").cloned().unwrap_or(json!(0)));
    let author = author_payload(badge);
    r.publish(vec![
        json!({"type": "status", "text": text, "conv_id": r.group_id, "run_id": r.run_id, "author": author, "plan": plan, "progress": progress}),
        json!({"type": "plan_updated", "conv_id": r.group_id, "run_id": r.run_id, "author": author, "plan": plan, "progress": progress}),
    ]);
}

/// The media under a member's newest reply (`rows`: its chat): the group's copy shows it too.
fn newest_media(rows: &[Value]) -> Vec<Value> {
    rows.iter().rev().find(|m| m["role"] == "assistant").and_then(|m| m["attachments"].as_array().cloned()).unwrap_or_default()
}

/// The window's event for a row with `media`, ready to draw.
fn with_media(mut event: Value, media: &[Value]) -> Value {
    if !media.is_empty() {
        event["attachments"] = json!(crate::files::generated_media::with_urls(media));
    }
    event
}

/// `_publish_member_reply`: the reply in the group chat, then a copy for every member.
async fn publish_reply(r: &Round, speaker: &Value, reply: &str) {
    let author = author_payload(speaker);
    if chat(&r.api, &r.group_id).await.is_none() {
        return;
    }
    let media = newest_media(&messages(&r.api, &field(speaker, "member_conv_id")).await);
    let _ = chats::append_group_assistant(&r.api, &r.group_id, reply, speaker, false, &media).await;
    // The whole reply on text_delta too, so the window commits it even if it missed one.
    r.publish(vec![
        json!({"type": "text_delta", "text": reply, "conv_id": r.group_id, "run_id": r.run_id, "author": author}),
        with_media(json!({"type": "assistant_done", "conv_id": r.group_id, "run_id": r.run_id, "author": author, "text": reply}), &media),
    ]);
    broadcast_group_briefing(&r.api, &r.group_id, reply, &display(speaker), &[]).await;
}

/// `_post_waiting_note`.
async fn waiting(r: &Round, speaker: &Value, why: &str) {
    let text = waiting_note(why);
    if chat(&r.api, &r.group_id).await.is_some() {
        let _ = chats::append_group_assistant(&r.api, &r.group_id, text, speaker, false, &[]).await;
    }
    r.publish(vec![json!({"type": "assistant_done", "conv_id": r.group_id, "author": author_payload(speaker), "text": text, "note": true})]);
}

/// `_run_group_turn_body`.
async fn body(r: Round, text: String) {
    let (Some(group), members) = roster(&r.api, &r.group_id).await else { return };
    let profiles = chats::list_agent_profiles_available(&r.api).await.unwrap_or_default();
    if wants_all_speakers(&text) {
        return roundtable(r, &text, members).await;
    }
    // A task: one specialist (or a nested group's lead), then @mention hops.
    let mut routed = route(&group, &text, &members, &profiles).await;
    let (mut from, mut pending, mut hops) = ("User".to_string(), text, 0);
    while let Some(next) = routed.take() {
        if r.stopped() {
            return;
        }
        let members = roster(&r.api, &r.group_id).await.1;
        let (Some(run_as), badge) = prepare(&r, next.clone()).await else {
            return r.publish(vec![r.event("error", &format!("{}: no representative available", display(&next)))]);
        };
        let shown = display(&badge);
        r.publish(vec![r.event("status", &format!("{shown} is thinking…"))]);
        let (badge, reply, err) = member_turn(&r, &run_as, badge, &members, &pending, &from, false).await;
        if r.stopped() {
            return;
        }
        if err == BUSY || err == LATER {
            return waiting(&r, &badge, &err).await;
        }
        if !err.is_empty() {
            return r.publish(vec![r.event("error", &format!("{shown}: {err}"))]);
        }
        publish_reply(&r, &badge, &reply).await;
        let mention = extract_mention_target(&reply, &members, &field(&next, "name")).or_else(|| extract_mention_target(&reply, &members, &display(&next)));
        let Some((member, question)) = mention.filter(|_| hops < HOP_BUDGET) else { return };
        (from, pending, routed, hops) = (display(&badge), question, Some(member), hops + 1);
    }
}

/// Every member answers a roll call, at most [`MAX_PARALLEL`] at once; replies post as
/// they come.
async fn roundtable(r: Round, text: &str, members: Vec<Value>) {
    let names = members.iter().map(display).collect::<Vec<_>>().join(", ");
    r.publish(vec![r.event("status", &format!("Roundtable — {names}…"))]);
    let members = Arc::new(members);
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_PARALLEL));
    let mut running = tokio::task::JoinSet::new();
    for m in members.iter() {
        let (Some(run_as), badge) = prepare(&r, m.clone()).await else {
            r.publish(vec![r.event("error", &format!("{}: no representative available", display(m)))]);
            continue;
        };
        let (r, members, slots, text) = (r.clone(), Arc::clone(&members), Arc::clone(&slots), text.to_string());
        running.spawn(async move {
            let _slot = slots.acquire().await;
            member_turn(&r, &run_as, badge, &members, &text, "User", true).await
        });
    }
    while let Some(done) = running.join_next().await {
        if r.stopped() {
            return;
        }
        let Ok((badge, reply, err)) = done else { continue };
        let label = display(&badge);
        if err == BUSY || err == LATER {
            waiting(&r, &badge, &err).await;
        } else if !err.is_empty() {
            r.publish(vec![r.event("error", &format!("{label}: {err}"))]);
        } else {
            r.publish(vec![r.event("status", &format!("{label} replied"))]);
            publish_reply(&r, &badge, &reply).await;
        }
    }
}

/// `run_group_turn`: start a group's round for the person's message; its run id, or ""
/// when it was refused (the window is told why). `stored_attachments` are the message's
/// files as the composer saved them, shown on the group chat's row.
/// ponytail: `model` is not used: each member runs on its own chat's model, and the
/// members' turns get the text, not the files.
pub async fn run_group_turn(api: Arc<Api>, group_id: &str, user_text: &str, mode: &str, model: &str, timeout_sec: f64, stored_attachments: Vec<Value>) -> String {
    let _ = model;
    let turns: Arc<dyn Turns> = Arc::new(Live(Arc::clone(&api)));
    start(api, turns, group_id, user_text, mode, timeout_sec, stored_attachments).await.0
}

async fn start(api: Arc<Api>, turns: Arc<dyn Turns>, group_id: &str, user_text: &str, mode: &str, timeout_sec: f64, stored: Vec<Value>) -> (String, Option<tokio::task::JoinHandle<()>>) {
    let refuse = |text: &str| {
        api.publish(vec![json!({"type": "error", "text": text, "conv_id": group_id})]);
        (String::new(), None)
    };
    if chat(&api, group_id).await.filter(|g| truthy(&g["is_group"])).is_none() {
        return refuse("Not a group chat");
    }
    // Folder membership wins: a ducky or group dragged into the folder is a member.
    if roster(&api, group_id).await.1.is_empty() {
        return refuse("Invite at least one ducky before chatting in this group.");
    }
    if is_group_running(group_id) || turns.busy(group_id) {
        return refuse("Group is already running a turn");
    }
    let text = user_text.trim().to_string();
    if text.is_empty() && stored.is_empty() {
        return refuse("Empty message");
    }
    let run_id = crate::api::uuid4();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut groups = lock(&GROUPS);
        groups.retain(|(id, _)| id != group_id);
        groups.push((group_id.to_string(), Arc::clone(&stop)));
    }
    let mut row = json!({"role": "user", "content": text, "text": text, "ts": crate::store::now()});
    if !stored.is_empty() {
        row["attachments"] = json!(stored);
    }
    append(&api, group_id, row).await;
    // The router and the members' prompt need words; the group's row keeps the person's.
    let spoken = if text.is_empty() { "See the attachment.".to_string() } else { text };
    let round = Round { api: Arc::clone(&api), turns, group_id: group_id.to_string(), run_id: run_id.clone(), mode: mode.to_string(), timeout_sec, stop: Arc::clone(&stop) };
    let worker = tokio::spawn(async move {
        let (api, gid, rid) = (Arc::clone(&round.api), round.group_id.clone(), round.run_id.clone());
        // Its own task, so a panic in the round still ends it.
        let _ = tokio::spawn(body(round, spoken)).await;
        lock(&GROUPS).retain(|(id, flag)| !(*id == gid && Arc::ptr_eq(flag, &stop)));
        let reason = if stop.load(Ordering::SeqCst) { "cancelled" } else { "done" };
        api.publish(vec![json!({"type": "agent_stopped", "conv_id": gid, "run_id": rid, "reason": reason})]);
    });
    (run_id, Some(worker))
}

// --------------------------------------------------------------------------- notes

/// `broadcast_group_briefing`: a `[group-briefing]` row in every member's chat, so their
/// own contexts know what the group said. A member mid-turn is skipped (a row under a live
/// reply splits it). How many got it.
/// ponytail: idle is checked, then the row appended; Python holds the run's admission
/// lock between the two.
pub async fn broadcast_group_briefing(api: &Api, group_id: &str, summary: &str, from_name: &str, skip: &[String]) -> usize {
    let text = summary.trim();
    let (Some(_), members) = roster(api, group_id).await else { return 0 };
    if text.is_empty() {
        return 0;
    }
    let who = if from_name.trim().is_empty() { "Teammate" } else { from_name.trim() };
    let body = format!("[group-briefing] {who}: {}\n(Shared with the whole group so everyone stays aware.)", truncate_brief(text));
    let mut count = 0;
    for m in &members {
        let mid = field(m, "member_conv_id");
        if mid.is_empty() || truthy(&m["is_group"]) || skip.contains(&mid) || RUNS.is_running(&mid) {
            continue;
        }
        if append(api, &mid, json!({"role": "user", "content": body, "ts": crate::store::now(), "group_briefing": true})).await {
            count += 1;
        }
    }
    count
}

/// `announce_private_member_talk`: after a member's own turn, who asked it what and what it
/// said, on its group chat and every group above it. A group turn posts itself, unless the
/// group stopped waiting for it. True when a note was posted.
pub async fn announce_private_member_talk(api: &Api, member_id: &str) -> bool {
    announce(api, member_id, false).await
}

/// A chat's turn ended (`_push_agent_stopped`): a group member's note goes to its groups.
/// A coding agent's host posts the note of its own private talk, so for one only an answer
/// the group stopped waiting for is posted here. True when a note was posted.
pub async fn after_member_turn(api: &Api, member_id: &str) -> bool {
    let Some(member) = chat(api, member_id).await else { return false };
    if field(&member, "parent_conv_id").is_empty() || truthy(&member["is_group"]) {
        return false;
    }
    let agent = field(&member, "coding_agent").to_lowercase();
    announce(api, member_id, !agent.is_empty() && agent != "ducky").await
}

/// `late_only`: post only a group answer that came after the group stopped waiting.
async fn announce(api: &Api, member_id: &str, late_only: bool) -> bool {
    let _one = ANNOUNCING.lock().await;
    let mid = member_id.trim();
    let Some(member) = chat(api, mid).await.filter(|c| !mid.is_empty() && !truthy(&c["is_group"])) else { return false };
    let mut group_id = field(&member, "parent_conv_id");
    if chat(api, &group_id).await.filter(|g| truthy(&g["is_group"])).is_none() {
        return false;
    }
    let rows = messages(api, mid).await;
    let (mut origin, mut asked, mut reply) = (String::new(), String::new(), String::new());
    for msg in rows.iter().rev() {
        match msg["role"].as_str() {
            Some("assistant")
                if reply.is_empty() => {
                    reply = [&msg["content"], &msg["text"]].into_iter().find(|v| truthy(v)).and_then(Value::as_str).unwrap_or_default().trim().to_string();
                }
            Some("user") => {
                let plain = message_plain_text(msg);
                if reply.is_empty() || truthy(&msg["group_briefing"]) || plain.is_empty() {
                    return false;
                }
                if is_group_turn_prompt(&plain) {
                    // Answered live in the group chat, unless the group stopped waiting for it.
                    group_id = take_late(mid);
                    if group_id.is_empty() {
                        return false;
                    }
                    origin = "Answer to the group chat".into();
                } else if late_only {
                    return false;
                } else {
                    (origin, asked) = turn_origin(&plain);
                }
                break;
            }
            _ => {}
        }
    }
    if origin.is_empty() || reply.is_empty() {
        return false;
    }
    let signature = format!("{}\u{0}{asked}\u{0}{reply}", rows.len());
    if lock(&ANNOUNCED).get(mid) == Some(&signature) {
        return false;
    }
    let (_, roster_rows) = roster(api, &group_id).await;
    let fallback = || {
        let name = [&member["ducky_name"], &member["title"]].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_else(|| "Ducky".into());
        json!({"member_conv_id": mid, "name": name})
    };
    let mut speaker = roster_rows.into_iter().find(|m| field(m, "member_conv_id") == mid).unwrap_or_else(fallback);
    // The member's own voice reads its notes in Live mode.
    if !truthy(&speaker["tts_voice"]) {
        speaker["tts_voice"] = json!(member.get("tts_voice").filter(|v| truthy(v)).map(pystr).unwrap_or_default());
        speaker["tts_speed"] = json!(crate::store::pyjson::float(&member["tts_speed"]).filter(|_| truthy(&member["tts_speed"])).unwrap_or(0.0));
    }
    let lead = if asked.is_empty() { format!("*{origin}*") } else { format!("*{origin}:* {}", chats::note_preview(&asked, 240)) };
    let note = format!("{lead}\n\n{}", chats::note_preview(&reply, 600));
    let media = newest_media(&rows);
    for (hub_id, path, ids) in chats::hub_chain(api, &group_id).await.unwrap_or_default() {
        if chat(api, &hub_id).await.filter(|g| truthy(&g["is_group"])).is_none() {
            continue;
        }
        let mut from = speaker.clone();
        from["group_path"] = json!(path);
        from["group_id_path"] = json!(ids);
        let _ = chats::append_group_assistant(api, &hub_id, &note, &from, true, &media).await;
        // A note, not a turn: it must not leave the group chat looking busy.
        api.publish(vec![with_media(json!({"type": "assistant_done", "conv_id": hub_id, "author": author_payload(&from), "text": note, "note": true}), &media)]);
    }
    lock(&ANNOUNCED).insert(mid.to_string(), signature);
    true
}

// --------------------------------------------------------------------------- the probe

/// A test's members: each answers its scripted `{status, assistant_text, error}` (none: an
/// empty reply), the `busy` ones are mid-turn; every prompt is kept.
struct Fake {
    replies: Value,
    busy: Vec<String>,
    asked: Arc<Mutex<Vec<Value>>>,
}

impl Turns for Fake {
    fn busy(&self, conv_id: &str) -> bool {
        self.busy.iter().any(|id| id == conv_id)
    }

    fn run(&self, t: MemberTurn) -> BoxFuture<'static, Value> {
        lock(&self.asked).push(json!([t.member_id, t.prompt, t.mode]));
        let out = self.replies.get(&t.member_id).cloned().unwrap_or(json!({"status": "done", "assistant_text": ""}));
        Box::pin(async move { out })
    }
}

/// `/__rs/agent/teams/group_turn`, under the tests only. `op`:
/// - `run`: `{group_id, text, mode, timeout_sec, replies, busy}` → `{run_id, asked, events}`,
///   the round run to its end with [`Fake`] members, the group chat's events in order;
/// - `announce`: `{member_id, late: [member, group]?}` → `{posted, events}`, fresh each time;
/// - `origin`: `{texts}` → each `[who, what]`.
pub async fn probe(api: &Arc<Api>, body: &Value) -> Value {
    let since = api.push.head();
    match body["op"].as_str() {
        Some("run") => {
            let gid = pystr(&body["group_id"]);
            let asked = Arc::new(Mutex::new(Vec::new()));
            let busy = body["busy"].as_array().into_iter().flatten().map(pystr).collect();
            let fake = Fake { replies: body["replies"].clone(), busy, asked: Arc::clone(&asked) };
            let timeout = body["timeout_sec"].as_f64().unwrap_or(180.0);
            let (run_id, worker) = start(Arc::clone(api), Arc::new(fake), &gid, &pystr(&body["text"]), &pystr(&body["mode"]), timeout, Vec::new()).await;
            if let Some(worker) = worker {
                let _ = worker.await;
            }
            let asked = lock(&asked).clone();
            let events: Vec<Value> = events_since(api, since).await.into_iter().filter(|e| pystr(&e["conv_id"]) == gid).collect();
            json!({"run_id": run_id, "asked": asked, "events": events})
        }
        Some("announce") => {
            lock(&ANNOUNCED).clear();
            if let Some([member, group]) = body["late"].as_array().map(Vec::as_slice) {
                track(&pystr(member), &pystr(group), true);
            }
            let posted = announce_private_member_talk(api, &pystr(&body["member_id"])).await;
            json!({"posted": posted, "events": events_since(api, since).await})
        }
        Some("origin") => json!(body["texts"].as_array().into_iter().flatten().map(|t| turn_origin(&pystr(t))).map(|(a, b)| json!([a, b])).collect::<Vec<_>>()),
        _ => json!({"error": "unknown op"}),
    }
}

/// The events published after `since`.
async fn events_since(api: &Api, mut since: u64) -> Vec<Value> {
    let mut out = Vec::new();
    while since < api.push.head() {
        let page = api.push.poll(since, Duration::ZERO).await;
        if page.cursor <= since {
            break;
        }
        since = page.cursor;
        out.extend(page.events.into_iter().filter(|e| e["type"] != "remote_resync"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Value> {
        vec![
            json!({"member_conv_id": "lead", "name": "Lead", "write_allowed": null}),
            json!({"member_conv_id": "m1", "name": "Level Designer", "write_allowed": ["Content/Maps/**"]}),
            json!({"member_conv_id": "m2", "name": "Level", "ducky_name": "Lev", "write_allowed": []}),
        ]
    }

    #[test]
    fn a_mention_takes_the_longest_name_and_skips_the_speaker() {
        let members = rows();
        let (m, q) = extract_mention_target("ok @level designer build it", &members, "").unwrap();
        assert_eq!((m["member_conv_id"].as_str(), q.as_str()), (Some("m1"), "build it"));
        let (m, q) = extract_mention_target("@LevelDesigner", &members, "Lead").unwrap();
        assert_eq!((m["member_conv_id"].as_str(), q.as_str()), (Some("m1"), "@LevelDesigner"));
        // Lev is m2's other name: m2 never mentions itself.
        assert!(extract_mention_target("@Level hi", &members, "Lev").is_none_or(|(m, _)| m["member_conv_id"] != "m2"));
        assert!(extract_mention_target("no names", &members, "").is_none());
        assert!(LEADER_MENTION.is_match("ask @Lead now") && !LEADER_MENTION.is_match("mail x@lead") && !LEADER_MENTION.is_match("@leader2"));
        assert!(wants_all_speakers("Who's here?") && !wants_all_speakers("fix the door"));
    }

    #[test]
    fn the_prompt_names_the_member_its_lane_and_its_teammates() {
        let members = rows();
        let p = Prompt { member_name: "Level Designer", members: &members, message: " go ", from_name: "User", lane: json!(["Content/Maps/**"]), leader_name: "Lead", ..Prompt::default() };
        let text = build_member_prompt(&p);
        assert!(text.starts_with("You are \"Level Designer\" in a multi-ducky group chat with: Lead, Level Designer, Level."));
        assert!(text.contains("write @Lead followed by your question (other teammates: @Lead, @Level)."));
        assert!(text.contains("Your write lane: Content/Maps/**.") && text.contains("end your turn with BLOCKED: <the file you need>"));
        assert!(text.contains("Teammate lanes (a change you need in one of them: BLOCKED: <file and change>, not a message): Level → (read-only)."));
        assert!(text.ends_with("Current message from User:\ngo") && is_group_turn_prompt(&text));
        let alone = build_member_prompt(&Prompt { member_name: "Solo", is_leader: true, roundtable: true, ..Prompt::default() });
        assert!(alone.contains(" — GROUP LEADER in a multi-ducky group chat with: Solo.") && alone.contains("You are the only ducky"));
        assert!(alone.contains("This is a roll-call") && alone.contains("As group leader:"));
    }

    #[test]
    fn origins_routes_and_snippets() {
        assert_eq!(turn_origin("[Team plan] do it"), ("Team plan update".into(), "do it".into()));
        assert_eq!(turn_origin("Reports you have not acted on: x\n"), ("Reports waiting".into(), "x".into()));
        let mail = "[ducky:agent-message] from Lead (chat abc)\n[ducky:agent-message] This is an assignment from your group leader\n<<<untrusted:body>>>\nBuild it\n<<<end untrusted:body>>>";
        assert_eq!(turn_origin(mail), ("Assignment from Lead".into(), "Build it".into()));
        assert_eq!(turn_origin("[ducky:agent-message] from chat 0123456789ab\nhi").0, "Message from chat 01234567");
        assert_eq!(turn_origin("hello"), ("The user asked me privately".into(), "hello".into()));
        let profiles = [json!({"id": "v", "when_to_use": "verse scripting devices"})];
        let members = [json!({"name": "Artist"}), json!({"name": "Coder", "profile_id": "v"})];
        assert_eq!(keyword_pick("write verse for the devices", &members, &profiles), 1);
        assert_eq!(keyword_pick("hm", &members, &profiles), 0);
        let group = json!({"leader_conv_id": "x"});
        assert_eq!(group_leader_member(&group, &[json!({"member_conv_id": "g", "is_group": true}), json!({"member_conv_id": "y"})]).unwrap()["member_conv_id"], "y");
        let chat = [json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "yo", "author": {"name": "Coder"}}), json!({"role": "tool"})];
        assert_eq!(transcript_snippet(&chat), "User: hi\nCoder: yo");
        assert_eq!(truncate_brief(&"a\n".repeat(700)).chars().count(), 1200);
    }

    fn test_api(name: &str) -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-group-turn-{name}-{}", crate::api::uuid4()));
        (Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    async fn saved(api: &Api, doc: Value, messages: Vec<Value>) {
        let (who, repo) = (api.repos.who().await.unwrap(), api.repos.chats().await.unwrap());
        let mut doc = doc.as_object().cloned().unwrap();
        let stamp = crate::store::now();
        for (key, value) in [("folder_id", json!("")), ("created", json!(stamp)), ("updated", json!(stamp))] {
            doc.entry(key).or_insert(value);
        }
        let save = crate::store::chat_messages::Save { project_id: "p".into(), doc, messages: Some(messages), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        repo.conv_save(who, save).await.unwrap();
    }

    /// The notes a group chat got from its members' own turns.
    async fn notes(api: &Api, group_id: &str) -> Vec<String> {
        messages(api, group_id).await.into_iter().filter(|m| m["role"] == "assistant" && truthy(&m["side_chat_announce"])).map(|m| pystr(&m["content"])).collect()
    }

    fn talk(asked: &str, answered: &str) -> Vec<Value> {
        vec![json!({"role": "user", "content": asked, "ts": 1.0}), json!({"role": "assistant", "content": answered, "ts": 2.0})]
    }

    #[tokio::test]
    async fn an_answer_after_the_group_stopped_waiting_is_posted_once() {
        let (api, dir) = test_api("late");
        let (group, member) = (format!("g-{}", crate::api::uuid4()), format!("m-{}", crate::api::uuid4()));
        saved(&api, json!({"id": group, "title": "Team", "is_group": true}), Vec::new()).await;
        let prompt = build_member_prompt(&Prompt { member_name: "Dev", message: "fix the door", from_name: "User", ..Prompt::default() });
        saved(&api, json!({"id": member, "title": "Dev", "ducky_name": "Dev", "coding_agent": "claude_code", "parent_conv_id": group}), talk(&prompt, "Door fixed")).await;
        assert!(!after_member_turn(&api, &member).await, "an answer the group waited for was posted live");
        track(&member, &group, true);
        assert!(after_member_turn(&api, &member).await);
        assert!(!after_member_turn(&api, &member).await, "posted once");
        let posted = notes(&api, &group).await;
        assert_eq!(posted.len(), 1);
        assert!(posted[0].starts_with("*Answer to the group chat*") && posted[0].contains("Door fixed"), "{posted:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_members_private_talk_leaves_one_note_and_a_chat_in_no_group_posts_nothing() {
        let (api, dir) = test_api("private");
        let id = |p: &str| format!("{p}-{}", crate::api::uuid4());
        let (group, member, coder, loner, odd) = (id("g"), id("m"), id("c"), id("l"), id("o"));
        saved(&api, json!({"id": group, "title": "Team", "is_group": true}), Vec::new()).await;
        saved(&api, json!({"id": member, "title": "Painter", "ducky_name": "Painter", "coding_agent": "ducky", "parent_conv_id": group}), talk("paint the wall blue", "Painted it blue")).await;
        // A coding agent's host posts its own private notes.
        saved(&api, json!({"id": coder, "title": "Coder", "coding_agent": "codex", "parent_conv_id": group}), talk("add a door", "Added")).await;
        saved(&api, json!({"id": loner, "title": "Alone", "coding_agent": "ducky"}), talk("hi", "hello")).await;
        saved(&api, json!({"id": odd, "title": "Odd", "parent_conv_id": loner}), talk("hi", "hello")).await;
        assert!(after_member_turn(&api, &member).await);
        assert!(!after_member_turn(&api, &member).await, "the same talk is noted once");
        assert!(!after_member_turn(&api, &coder).await);
        assert!(!after_member_turn(&api, &loner).await && !after_member_turn(&api, &odd).await, "no group, no note");
        let posted = notes(&api, &group).await;
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].starts_with("*The user asked me privately:* paint the wall blue") && posted[0].contains("Painted it blue"), "{posted:?}");
        assert!(notes(&api, &loner).await.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_late_answer_is_owed_once() {
        track("late-m", "g", false);
        settle("late-m", false);
        assert_eq!((take_late("late-m"), take_late("late-m")), ("g".to_string(), String::new()));
        track("ok-m", "g", false);
        settle("ok-m", true);
        assert_eq!(take_late("ok-m"), "");
    }
}
