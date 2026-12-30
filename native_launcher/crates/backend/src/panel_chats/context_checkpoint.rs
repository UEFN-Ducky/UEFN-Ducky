//! Context checkpoints: at 30%, 50% and 70% of a chat's context window Ducky tells the agent
//! how big its session is and asks it to decide: compact, start fresh, or keep with a reason.
//! The advice gets stronger each time; an unanswered 70% checkpoint compacts by itself, and
//! at 95% Claude Code compacts on its own (`autoCompactWindow`). A chat on a small login (Claude
//! Pro) is asked earlier, at `small_plan::CHECKPOINTS`, unless the person set the shares.
//!
//! State per chat in `workspace_state`, key `context_checkpoint:<conv>`:
//! `{told, answered, answer, reason, repeats, at}` (tokens of the last checkpoint told and
//! the last one answered), or `{shrunk_at}` once a turn started on a smaller session.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::agent::teams::small_plan;
use crate::store::pyjson::{int, pystr, truthy};
use crate::store::{kv, Store};

pub const SHARES: [f64; 3] = [0.30, 0.50, 0.70];
pub const FORCED_SHARE: f64 = 0.95;
/// The window when the chat's model reports none.
pub const DEFAULT_WINDOW: i64 = 1_000_000;
const TABLE: &str = "workspace_state";
/// A `keep` reason shorter than this is no reason.
const MIN_REASON: usize = 10;

static KEEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[\s>*_`-]*CONTEXT\s*:\s*keep\s*[-:\u{2013}\u{2014}]\s*(.+)$").expect("keep pattern"));

/// The running turns' session size after their last step, until a tool result takes it.
static LIVE: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Mutex::default);

/// The agent's step reported its session size (the plugin host's `context_tokens` event).
pub fn note_live(conv_id: &str, tokens: i64) {
    if !conv_id.is_empty() && tokens > 0 {
        LIVE.lock().unwrap_or_else(|e| e.into_inner()).insert(conv_id.to_string(), tokens);
    }
}

fn take_live(conv_id: &str) -> Option<i64> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(conv_id)
}

fn key(conv_id: &str) -> String {
    format!("context_checkpoint:{conv_id}")
}

/// `context_checkpoint_shares` ("30,50,70"): ascending shares in (0, 0.95); bad input → [`SHARES`].
pub fn parse_shares(raw: &str) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.trim_end_matches('%').parse::<f64>() {
            Ok(n) if n > 0.0 && n < FORCED_SHARE * 100.0 => out.push(n / 100.0),
            _ => return SHARES.to_vec(),
        }
    }
    if out.is_empty() {
        return SHARES.to_vec();
    }
    out.sort_by(f64::total_cmp);
    out.dedup();
    out
}

/// The checkpoints of a window, rounded to 1,000 tokens (1M → 300K, 500K, 700K).
pub fn checkpoints(window: i64, shares: &[f64]) -> Vec<i64> {
    let window = if window > 0 { window } else { DEFAULT_WINDOW };
    shares.iter().map(|s| ((window as f64 * s) / 1_000.0).round() as i64 * 1_000).collect()
}

/// The highest checkpoint with `used >= checkpoint > last_told`: (level, tokens).
pub fn crossed(used: i64, window: i64, last_told: i64, shares: &[f64]) -> Option<(usize, i64)> {
    checkpoints(window, shares).into_iter().enumerate().rfind(|(_, at)| used >= *at && *at > last_told)
}

/// `CONTEXT: keep - <reason>` in a reply, when the reason says something.
pub fn answer_in(reply: &str) -> Option<(String, String)> {
    let reason = KEEP.captures(reply)?[1].trim().to_string();
    (reason.chars().count() >= MIN_REASON).then(|| ("keep".to_string(), reason))
}

fn k(tokens: i64) -> String {
    if tokens >= 1_000_000 && tokens % 1_000_000 == 0 {
        format!("{}M", tokens / 1_000_000)
    } else {
        format!("{}K", (tokens as f64 / 1_000.0).round() as i64)
    }
}

/// What the note says besides the sizes.
#[derive(Default, Clone)]
pub struct Facts {
    /// What one more step costs re-reading the session; None when the model has no price.
    pub cost_per_step: Option<f64>,
    pub turns: i64,
    /// "12 of 18 steps done; you are on 2.3", "" without a plan.
    pub plan: String,
}

/// The checkpoint note: the facts, the advice for this level, the three answers.
pub fn note(level: usize, levels: usize, at: i64, used: i64, window: i64, next: Option<i64>, facts: &Facts) -> String {
    let window = if window > 0 { window } else { DEFAULT_WINDOW };
    let mut lines = vec![format!("[Ducky context checkpoint] Your session holds {} of {} tokens (checkpoint {}).", k(used), k(window), k(at))];
    if let Some(cost) = facts.cost_per_step.filter(|c| *c > 0.0) {
        lines.push(format!("Every further step re-reads all of it: about ${cost:.2} per step."));
    }
    let mut status = format!("Turns: {}.", facts.turns);
    if !facts.plan.is_empty() {
        status.push_str(&format!(" Plan: {}.", facts.plan));
    }
    lines.push(status);
    let last = levels.saturating_sub(1);
    lines.push(
        if level >= last && levels > 1 {
            "STRONGLY RECOMMENDED: compact or start fresh now. Keep only with a concrete reason. With no answer, Ducky compacts before your next turn."
        } else if level == 0 {
            "CONSIDER: compact if the task changed or the early work is finished."
        } else {
            "RECOMMENDED: compact or start fresh, unless you still use the early context."
        }
        .to_string(),
    );
    lines.push("Decide now, before other work, with exactly one of:".into());
    lines.push("- `ducky_compact_session()` keeps a summary.".into());
    lines.push("- `ducky_fresh_session(handoff=\"...\")` starts clean with only the handoff.".into());
    lines.push("- one line `CONTEXT: keep - <reason>` only when you need exact earlier text.".into());
    lines.push("Before either: tick finished plan steps and write open findings into the step's notes. Survives: chat messages, plan and notes, project memory, files. Leaves your context: exact earlier text and tool output; `ducky_read_chat(<your chat id>, query=\"...\")` finds any of it in the chat's full history.".into());
    let forced = k(((window as f64 * FORCED_SHARE) / 1_000.0).round() as i64 * 1_000);
    lines.push(match next {
        Some(n) => format!("Next checkpoint: {}. At {forced} the session compacts without asking.", k(n)),
        None => format!("At {forced} the session compacts without asking."),
    });
    lines.join("\n")
}

/// The chat's checkpoint state (`{}` when none).
pub async fn load(store: &Store, conv_id: &str) -> Map<String, Value> {
    match kv::get_doc(store, TABLE, key(conv_id)).await {
        Ok(Some(Value::Object(doc))) => doc,
        _ => Map::new(),
    }
}

async fn save(store: &Store, conv_id: &str, doc: Map<String, Value>) {
    let _ = kv::set_doc(store, TABLE, key(conv_id), Value::Object(doc)).await;
}

/// The agent answered the last checkpoint told (`compact`, `fresh` or `keep`).
pub async fn mark_answered(store: &Store, conv_id: &str, answer: &str, reason: &str) {
    let mut doc = load(store, conv_id).await;
    let told = int(doc.get("told").unwrap_or(&Value::Null));
    doc.insert("answered".into(), json!(told));
    doc.insert("answer".into(), json!(answer));
    doc.insert("reason".into(), json!(reason));
    doc.insert("repeats".into(), json!(0));
    doc.insert("at".into(), json!(crate::store::now()));
    save(store, conv_id, doc).await;
}

/// The agent asked for a smaller session and its next turn has not applied that yet.
async fn shrink_asked(store: &Store, conv_id: &str) -> bool {
    for ask in ["compact_session", "fresh_session"] {
        if matches!(kv::get_doc(store, TABLE, format!("{ask}:{conv_id}")).await, Ok(Some(_))) {
            return true;
        }
    }
    false
}

/// The session is smaller than the last checkpoint told: it was compacted. The checkpoints
/// above its new size fire again; one it already sits on does not, or a small window would be
/// asked to compact right after every compact.
fn settle(state: &mut Map<String, Value>, used: i64, marks: &[i64]) -> bool {
    if int(state.get("told").unwrap_or(&Value::Null)) <= used {
        return false;
    }
    let at = marks.iter().copied().filter(|m| *m <= used).max().unwrap_or(0);
    state.clear();
    if at > 0 {
        state.insert("told".into(), json!(at));
        state.insert("answered".into(), json!(at));
    }
    true
}

/// The chat's recorded size is from before its session was made smaller.
fn stale(state: &Map<String, Value>, conv: &Value) -> bool {
    let shrunk = state.get("shrunk_at").and_then(Value::as_f64).unwrap_or(0.0);
    shrunk > 0.0 && conv["coding_agent_stats"]["updated"].as_f64().unwrap_or(0.0) <= shrunk
}

fn shrunk_now() -> Map<String, Value> {
    Map::from_iter([("shrunk_at".to_string(), json!(crate::store::now()))])
}

/// What the turn about to start gets.
#[derive(Debug, Default, PartialEq)]
pub struct Prep {
    /// Goes above the person's text; "" for none.
    pub note: String,
    /// Ducky compacts before this turn (the 70% checkpoint went unanswered).
    pub compact: bool,
    /// A status row for the chat.
    pub status: String,
}

/// The pure decision for a turn start. `state` is changed in place.
#[allow(clippy::too_many_arguments)]
pub fn decide(state: &mut Map<String, Value>, used: i64, window: i64, shares: &[f64], last_reply: &str, facts: &Facts, now: f64) -> Prep {
    let marks = checkpoints(window, shares);
    let lowest = marks.first().copied().unwrap_or(0);
    if used < lowest {
        // A compact or a fresh session shrank it: the checkpoints fire again as it grows.
        state.clear();
        return Prep::default();
    }
    settle(state, used, &marks);
    let told = int(state.get("told").unwrap_or(&Value::Null));
    let answered = int(state.get("answered").unwrap_or(&Value::Null));
    let mut prep = Prep::default();
    if told > answered {
        if let Some((answer, reason)) = answer_in(last_reply) {
            state.insert("answered".into(), json!(told));
            state.insert("answer".into(), json!(answer));
            state.insert("reason".into(), json!(reason));
        } else if marks.last().is_some_and(|last| told >= *last) {
            state.insert("answered".into(), json!(told));
            state.insert("answer".into(), json!("compact"));
            state.insert("reason".into(), json!("no answer"));
            prep.compact = true;
            prep.status = format!("Compacting: the {} checkpoint got no answer.", k(told));
            return prep;
        } else if int(state.get("repeats").unwrap_or(&Value::Null)) < 1 && crossed(used, window, told, shares).is_none() {
            state.insert("repeats".into(), json!(1));
            let level = marks.iter().position(|m| *m == told).unwrap_or(0);
            let next = marks.get(level + 1).copied();
            prep.note = format!("You did not answer the last context checkpoint. Answer it first.\n{}", note(level, marks.len(), told, used, window, next, facts));
            prep.status = format!("Context checkpoint {}: asked again.", k(told));
            return prep;
        } else {
            state.insert("answered".into(), json!(told));
            state.insert("answer".into(), json!("ignored"));
        }
    }
    let told = int(state.get("told").unwrap_or(&Value::Null));
    if let Some((level, at)) = crossed(used, window, told, shares) {
        state.insert("told".into(), json!(at));
        state.insert("repeats".into(), json!(0));
        state.insert("at".into(), json!(now));
        prep.note = note(level, marks.len(), at, used, window, marks.get(level + 1).copied(), facts);
        prep.status = format!("Context checkpoint {}: the agent decides whether to compact.", k(at));
    }
    prep
}

/// `context_checkpoints` and `context_checkpoint_shares` from the settings.
pub fn settings_shares(settings: &Map<String, Value>) -> Option<Vec<f64>> {
    if settings.get("context_checkpoints").is_some_and(|v| !v.is_null() && !truthy(v)) {
        return None;
    }
    Some(parse_shares(&settings.get("context_checkpoint_shares").map(pystr).unwrap_or_default()))
}

/// [`settings_shares`], earlier on a `small` login: at [`small_plan::CHECKPOINTS`] tokens where
/// that comes before the usual share, so a 200K window keeps 30, 50 and 70%. Shares the person
/// set stay.
fn shares_for(settings: &Map<String, Value>, window: i64, small: bool) -> Option<Vec<f64>> {
    let shares = settings_shares(settings)?;
    if !small || shares != SHARES {
        return Some(shares);
    }
    let window = (if window > 0 { window } else { DEFAULT_WINDOW }) as f64;
    Some(shares.iter().zip(small_plan::CHECKPOINTS).map(|(share, at)| share.min(at as f64 / window)).collect())
}

/// The note as a chat on a small login reads it: why it is asked this early.
fn with_reason(note: String, small: bool) -> String {
    if small && !note.is_empty() { format!("{note}\n{}", small_plan::CHECKPOINT_NOTE) } else { note }
}

/// The chat's session size and window from its `coding_agent_stats`.
pub fn sizes(conv: &Value) -> (i64, i64) {
    let stats = &conv["coding_agent_stats"];
    (int(&stats["context_tokens"]), int(&stats["context_limit"]))
}

/// A turn of `conv` is about to start: its checkpoint note, or a compact Ducky decided.
pub async fn prepare_turn(store: &Store, conv: &Value, settings: &Map<String, Value>, facts: &Facts, small: bool) -> Prep {
    let conv_id = pystr(&conv["id"]);
    let (used, window) = sizes(conv);
    let Some(shares) = shares_for(settings, window, small) else { return Prep::default() };
    if conv_id.is_empty() || used <= 0 {
        return Prep::default();
    }
    let mut state = load(store, &conv_id).await;
    if shrink_asked(store, &conv_id).await {
        // This turn applies it: the size on record is the one it leaves behind.
        save(store, &conv_id, shrunk_now()).await;
        return Prep::default();
    }
    if stale(&state, conv) {
        return Prep::default();
    }
    let before = state.clone();
    let mut prep = decide(&mut state, used, window, &shares, &last_reply(conv), facts, crate::store::now());
    prep.note = with_reason(prep.note, small);
    if prep.compact {
        state = shrunk_now();
    }
    if state != before {
        if state.is_empty() {
            let _ = kv::delete_doc(store, TABLE, key(&conv_id)).await;
        } else {
            save(store, &conv_id, state).await;
        }
    }
    prep
}

/// A coding agent's turn of `conv` starts with `text`: the text with the checkpoint note on
/// top, and whether Ducky compacts the session first.
pub async fn for_turn(api: &crate::api::Api, conv: &Value, text: String) -> (String, bool) {
    use crate::agent::turn::pricing::{Gateways, Models};
    let _ = take_live(&pystr(&conv["id"])); // the last turn's
    let Ok(store) = api.repos.store().await else { return (text, false) };
    let settings = crate::api::settings::load(api).await.map(|l| l.fields).unwrap_or_default();
    let (used, mut window) = sizes(conv);
    if used <= 0 || settings_shares(&settings).is_none() {
        return (text, false);
    }
    let (models, gateways) = (Models::load(api).await, Gateways::default());
    let model = pystr(&conv["model"]);
    let provider = models.resolve_provider(&model, &pystr(&conv["provider"]), &gateways);
    if window <= 0 {
        window = models.context_limit(&model, &provider, "").unwrap_or(0);
    }
    let mut conv = conv.clone();
    conv["coding_agent_stats"]["context_limit"] = json!(window);
    let conv_id = pystr(&conv["id"]);
    let plan = crate::agent::plans::store::stored_plan(api, &conv_id).await.ok().flatten();
    let facts = Facts {
        cost_per_step: models.estimate_cost(&provider, &model, [used, 0, used, 0], &gateways),
        turns: conv["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["role"] == "assistant").count() as i64),
        plan: plan_line(plan.as_ref().map(|p| &p["nodes"])),
    };
    let small = small_plan::is_on_one(api, &conv).await;
    let prep = prepare_turn(store, &conv, &settings, &facts, small).await;
    if !prep.status.is_empty() {
        api.publish(vec![json!({"type": "status", "text": prep.status, "conv_id": conv_id})]);
    }
    let text = if prep.note.is_empty() { text } else { format!("{}\n\n{text}", prep.note) };
    (text, prep.compact)
}

/// The checkpoint note for a tool result of `conv_id`'s running turn, "" for none: asked only
/// when a step reported a new session size.
pub async fn for_tool_result(api: &crate::api::Api, conv_id: &str) -> String {
    match take_live(conv_id) {
        Some(tokens) => take_mid_turn(api, conv_id, tokens, 0).await,
        None => String::new(),
    }
}

/// Mid-turn: the running turn of `conv_id` reports `tokens` of a `window`. The note when a
/// checkpoint is newly crossed (it rides on the agent's next tool result), else "".
pub async fn take_mid_turn(api: &crate::api::Api, conv_id: &str, tokens: i64, window: i64) -> String {
    let Ok(store) = api.repos.store().await else { return String::new() };
    let settings = crate::api::settings::load(api).await.map(|l| l.fields).unwrap_or_default();
    if settings_shares(&settings).is_none() {
        return String::new();
    }
    if shrink_asked(store, conv_id).await {
        return String::new(); // it answered already; its next turn is smaller
    }
    let mut state = load(store, conv_id).await;
    let (chats, who) = match (api.repos.chats().await, api.repos.who().await) {
        (Ok(c), Ok(w)) => (c, w),
        _ => return String::new(),
    };
    let head = chats.conv_get(who.clone(), conv_id.to_string(), None, false).await.ok().flatten().unwrap_or(Value::Null);
    // The window the last turn reported; the default (1M) before any.
    let window = if window > 0 { window } else { sizes(&head).1 };
    let small = small_plan::is_on_one(api, &head).await;
    let Some(shares) = shares_for(&settings, window, small) else { return String::new() };
    if settle(&mut state, tokens, &checkpoints(window, &shares)) {
        save(store, conv_id, state.clone()).await;
    }
    let told = int(state.get("told").unwrap_or(&Value::Null));
    let Some((level, at)) = crossed(tokens, window, told, &shares) else { return String::new() };
    let conv = chats.conv_get(who, conv_id.to_string(), None, true).await.ok().flatten().unwrap_or(head);
    let plan = crate::agent::plans::store::stored_plan(api, conv_id).await.ok().flatten();
    let facts = Facts {
        cost_per_step: None,
        turns: conv["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["role"] == "assistant").count() as i64),
        plan: plan_line(plan.as_ref().map(|p| &p["nodes"])),
    };
    state.insert("told".into(), json!(at));
    state.insert("repeats".into(), json!(0));
    state.insert("at".into(), json!(crate::store::now()));
    save(store, conv_id, state).await;
    let marks = checkpoints(window, &shares);
    api.publish(vec![json!({"type": "status", "text": format!("Context checkpoint {}: the agent decides whether to compact.", k(at)), "conv_id": conv_id})]);
    with_reason(note(level, marks.len(), at, tokens, window, marks.get(level + 1).copied(), &facts), small)
}

/// The agent's last reply in the chat.
fn last_reply(conv: &Value) -> String {
    conv["messages"].as_array().into_iter().flatten().rev().find(|m| m["role"] == "assistant").map(|m| pystr(&m["content"])).unwrap_or_default()
}

/// `{done} of {total} steps done; you are on {n}` of plan nodes, "" without any.
pub fn plan_line(nodes: Option<&Value>) -> String {
    let Some(nodes) = nodes.and_then(Value::as_array) else { return String::new() };
    use crate::agent::plans::tree::{count_steps, is_leaf, outline_numbers};
    let counts = count_steps(nodes);
    let (done, total) = (&counts["completed"], &counts["total"]);
    if *total == 0 {
        return String::new();
    }
    let rows = outline_numbers(nodes);
    let leaves: Vec<_> = rows.iter().filter(|(_, n)| is_leaf(n)).collect();
    let on = leaves.iter().find(|(_, n)| n["status"] == "in_progress").or_else(|| leaves.iter().find(|(_, n)| n["status"] != "completed" && n["status"] != "cancelled"));
    match on {
        Some((label, _)) => format!("{done} of {total} steps done; you are on {label}"),
        None => format!("{done} of {total} steps done"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: i64 = 1_000_000;

    #[test]
    fn checkpoints_fire_once_each_at_the_highest_crossed() {
        assert_eq!(checkpoints(M, &SHARES), vec![300_000, 500_000, 700_000]);
        assert_eq!(checkpoints(0, &SHARES), vec![300_000, 500_000, 700_000]);
        assert_eq!(checkpoints(200_000, &SHARES), vec![60_000, 100_000, 140_000]);
        assert_eq!(crossed(299_999, M, 0, &SHARES), None);
        assert_eq!(crossed(300_000, M, 0, &SHARES), Some((0, 300_000)));
        assert_eq!(crossed(650_000, M, 300_000, &SHARES), Some((1, 500_000)));
        assert_eq!(crossed(720_000, M, 0, &SHARES), Some((2, 700_000)));
        assert_eq!(crossed(512_000, M, 300_000, &SHARES), Some((1, 500_000)));
        assert_eq!(crossed(520_000, M, 500_000, &SHARES), None);
    }

    #[test]
    fn shares_parse_or_fall_back() {
        assert_eq!(parse_shares("40,60"), vec![0.4, 0.6]);
        assert_eq!(parse_shares("70, 30,50"), vec![0.3, 0.5, 0.7]);
        assert_eq!(parse_shares("abc"), SHARES.to_vec());
        assert_eq!(parse_shares(""), SHARES.to_vec());
        assert_eq!(parse_shares("99"), SHARES.to_vec());
        let mut off = Map::new();
        off.insert("context_checkpoints".into(), json!(false));
        assert_eq!(settings_shares(&off), None);
        assert_eq!(settings_shares(&Map::new()), Some(SHARES.to_vec()));
    }

    #[test]
    fn a_small_login_is_asked_earlier_unless_the_person_set_the_shares() {
        let none = Map::new();
        let marks = |settings: &Map<String, Value>, window: i64, small: bool| checkpoints(window, &shares_for(settings, window, small).unwrap());
        assert_eq!(marks(&none, M, true), small_plan::CHECKPOINTS);
        assert_eq!(marks(&none, 0, true), small_plan::CHECKPOINTS);
        assert_eq!(marks(&none, M, false), [300_000, 500_000, 700_000]);
        assert_eq!(marks(&none, 200_000, true), [60_000, 100_000, 140_000], "a small window keeps its shares");
        let own = Map::from_iter([("context_checkpoint_shares".to_string(), json!("40,60"))]);
        assert_eq!(marks(&own, M, true), [400_000, 600_000]);
        let off = Map::from_iter([("context_checkpoints".to_string(), json!(false))]);
        assert_eq!(shares_for(&off, M, true), None);
        assert!(with_reason("note".into(), true).ends_with(small_plan::CHECKPOINT_NOTE));
        assert_eq!((with_reason("note".into(), false), with_reason(String::new(), true)), ("note".to_string(), String::new()));
    }

    #[test]
    fn keep_answers_need_a_reason() {
        assert_eq!(answer_in("done\nCONTEXT: keep - still diffing the 4k-line file").map(|a| a.0), Some("keep".into()));
        assert_eq!(answer_in("CONTEXT: keep - ok"), None);
        assert_eq!(answer_in("> **CONTEXT: keep - the long log above is needed**").map(|a| a.0), Some("keep".into()));
        assert_eq!(answer_in("nothing here"), None);
    }

    #[test]
    fn the_note_carries_the_facts_and_the_advice() {
        let facts = Facts { cost_per_step: Some(0.15), turns: 41, plan: "12 of 18 steps done; you are on 2.3".into() };
        let n = note(1, 3, 500_000, 512_000, M, Some(700_000), &facts);
        assert!(n.starts_with("[Ducky context checkpoint] Your session holds 512K of 1M tokens (checkpoint 500K)."));
        assert!(n.contains("about $0.15 per step") && n.contains("Turns: 41. Plan: 12 of 18 steps done; you are on 2.3."));
        assert!(n.contains("RECOMMENDED: compact or start fresh") && !n.contains("STRONGLY"));
        assert!(n.contains("Next checkpoint: 700K. At 950K the session compacts without asking."));
        let first = note(0, 3, 300_000, 300_000, M, Some(500_000), &Facts::default());
        assert!(first.contains("CONSIDER:") && !first.contains("per step") && first.contains("Turns: 0.") && !first.contains("Plan:"));
        let last = note(2, 3, 700_000, 700_000, M, None, &Facts::default());
        assert!(last.contains("STRONGLY RECOMMENDED") && last.contains("At 950K the session compacts without asking."));
    }

    #[test]
    fn a_turn_start_tells_repeats_and_compacts() {
        let f = Facts::default();
        let mut st = Map::new();
        let p = decide(&mut st, 310_000, M, &SHARES, "", &f, 1.0);
        assert!(p.note.contains("checkpoint 300K") && !p.compact);
        assert_eq!(int(&st["told"]), 300_000);
        // Unanswered and nothing new crossed: asked once more, then left until the next one.
        let p = decide(&mut st, 320_000, M, &SHARES, "", &f, 2.0);
        assert!(p.note.starts_with("You did not answer the last context checkpoint."));
        let p = decide(&mut st, 330_000, M, &SHARES, "", &f, 3.0);
        assert_eq!(p, Prep::default());
        // A keep answer counts; the next checkpoint fires.
        let p = decide(&mut st, 512_000, M, &SHARES, "", &f, 4.0);
        assert!(p.note.contains("checkpoint 500K"));
        let p = decide(&mut st, 515_000, M, &SHARES, "CONTEXT: keep - comparing the two long logs", &f, 5.0);
        assert_eq!(p, Prep::default());
        assert_eq!(st["answer"], "keep");
        // 700K unanswered: Ducky compacts.
        let p = decide(&mut st, 710_000, M, &SHARES, "", &f, 6.0);
        assert!(p.note.contains("STRONGLY"));
        let p = decide(&mut st, 712_000, M, &SHARES, "", &f, 7.0);
        assert!(p.compact && p.note.is_empty());
        // After the compact the session is small: state clears and 300K fires again later.
        let p = decide(&mut st, 40_000, M, &SHARES, "", &f, 8.0);
        assert_eq!(p, Prep::default());
        assert!(st.is_empty());
        assert!(decide(&mut st, 300_000, M, &SHARES, "", &f, 9.0).note.contains("checkpoint 300K"));
    }

    #[test]
    fn a_session_compacted_mid_turn_starts_its_checkpoints_over() {
        let f = Facts::default();
        let told = |at: i64| Map::from_iter([("told".to_string(), json!(at))]);
        // Told 500K, compacted, grown to 446K: 500K is not asked about again.
        let mut st = told(500_000);
        assert_eq!(decide(&mut st, 446_000, M, &SHARES, "", &f, 1.0), Prep::default());
        assert!(decide(&mut st, 505_000, M, &SHARES, "", &f, 2.0).note.contains("checkpoint 500K"));
        // Down to 80K: every checkpoint fires again.
        let marks = checkpoints(M, &SHARES);
        let mut st = told(700_000);
        assert!(settle(&mut st, 80_000, &marks) && st.is_empty());
        assert!(!settle(&mut st, 80_000, &marks));
        // A small window whose compacted session still sits on a checkpoint is not asked again.
        let mut st = told(140_000);
        assert_eq!(decide(&mut st, 65_000, 200_000, &SHARES, "", &f, 3.0), Prep::default());
        assert_eq!(crossed(65_000, 200_000, int(&st["told"]), &SHARES), None);
    }

    #[tokio::test]
    async fn a_turn_that_compacts_first_is_not_told_the_old_size() {
        let dir = std::env::temp_dir().join(format!("ducky-checkpoint-{}", crate::api::uuid4()));
        let repos = crate::store::http::Repos::new(dir.clone());
        let store = repos.store().await.unwrap();
        let (settings, facts) = (Map::new(), Facts::default());
        let conv = |used: i64, updated: f64| json!({"id": "c1", "messages": [], "coding_agent_stats": {"context_tokens": used, "context_limit": M, "updated": updated}});
        let now = crate::store::now();
        // The agent asked to compact at 863K, told only about 300K.
        save(store, "c1", Map::from_iter([("told".to_string(), json!(300_000)), ("answered".to_string(), json!(300_000))])).await;
        kv::set_doc(store, TABLE, "compact_session:c1".to_string(), json!({"at": now})).await.unwrap();
        assert_eq!(prepare_turn(store, &conv(863_000, now), &settings, &facts, false).await, Prep::default());
        // The runner took the ask, and that turn was stopped before it reported a size.
        kv::delete_doc(store, TABLE, "compact_session:c1".to_string()).await.unwrap();
        assert_eq!(prepare_turn(store, &conv(863_000, now), &settings, &facts, false).await, Prep::default());
        // A size reported since counts again.
        assert!(prepare_turn(store, &conv(310_000, now + 60.0), &settings, &facts, false).await.note.contains("checkpoint 300K"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_checkpoint_crossed_mid_turn_rides_on_one_tool_result() {
        let dir = std::env::temp_dir().join(format!("ducky-checkpoint-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("live-{}", crate::api::uuid4());
        let identity = json!({"conv_id": conv});
        let plain = json!({"content": [{"type": "text", "text": "ok"}]});
        let result = || crate::mcp::gates::with_steer(&api, &identity, plain.clone());
        note_live(&conv, 200_000);
        assert_eq!(result().await, plain, "below the first checkpoint");
        note_live(&conv, 710_000);
        let told = result().await;
        assert!(told["content"][1]["text"].as_str().unwrap().starts_with("[Ducky context checkpoint] Your session holds 710K"));
        note_live(&conv, 720_000);
        assert_eq!(result().await, plain, "told once");
        // Claude Code compacted it on its own, inside the turn: 300K is told again.
        note_live(&conv, 80_000);
        assert_eq!(result().await, plain);
        note_live(&conv, 301_000);
        assert!(result().await["content"][1]["text"].as_str().unwrap().contains("checkpoint 300K"));
        // It asked to compact: nothing more until the next turn.
        let store = api.repos.store().await.unwrap();
        kv::set_doc(store, TABLE, format!("compact_session:{conv}"), json!({"at": 1.0})).await.unwrap();
        note_live(&conv, 505_000);
        assert_eq!(result().await, plain);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_plan_line_counts_leaves() {
        let nodes = json!([{"id": "a", "status": "completed"}, {"id": "b", "children": [{"id": "c", "status": "completed"}, {"id": "d", "status": "in_progress"}]}]);
        assert_eq!(plan_line(Some(&nodes)), "2 of 3 steps done; you are on 2.2");
        // Neither the titles nor the cancelled step count.
        let nodes = json!([
            {"id": "t1", "status": "completed", "children": [{"id": "a", "status": "completed"}, {"id": "b", "status": "cancelled"}]},
            {"id": "t2", "status": "in_progress", "children": [{"id": "c", "status": "completed"}, {"id": "d", "status": "in_progress"}, {"id": "e", "status": "pending"}]},
        ]);
        assert_eq!(plan_line(Some(&nodes)), "2 of 4 steps done; you are on 2.2");
        assert_eq!(plan_line(None), "");
    }
}
