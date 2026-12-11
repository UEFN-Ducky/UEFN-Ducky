//! Context checkpoints: at 30%, 50% and 70% of a chat's context window Ducky tells the agent
//! how big its session is and asks it to decide: compact, start fresh, or keep with a reason.
//! The advice gets stronger each time; an unanswered 70% checkpoint compacts by itself, and
//! at 95% Claude Code compacts on its own (`autoCompactWindow`).
//!
//! State per chat in `workspace_state`, key `context_checkpoint:<conv>`:
//! `{told, answered, answer, reason, repeats, at}` (tokens of the last checkpoint told and
//! the last one answered).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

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

/// The chat's session size and window from its `coding_agent_stats`.
pub fn sizes(conv: &Value) -> (i64, i64) {
    let stats = &conv["coding_agent_stats"];
    (int(&stats["context_tokens"]), int(&stats["context_limit"]))
}

/// A turn of `conv` is about to start: its checkpoint note, or a compact Ducky decided.
pub async fn prepare_turn(store: &Store, conv: &Value, settings: &Map<String, Value>, facts: &Facts) -> Prep {
    let Some(shares) = settings_shares(settings) else { return Prep::default() };
    let conv_id = pystr(&conv["id"]);
    let (used, window) = sizes(conv);
    if conv_id.is_empty() || used <= 0 {
        return Prep::default();
    }
    let mut state = load(store, &conv_id).await;
    let before = state.clone();
    let prep = decide(&mut state, used, window, &shares, &last_reply(conv), facts, crate::store::now());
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
    let prep = prepare_turn(store, &conv, &settings, &facts).await;
    if !prep.status.is_empty() {
        api.publish(vec![json!({"type": "status", "text": prep.status, "conv_id": conv_id})]);
    }
    let text = if prep.note.is_empty() { text } else { format!("{}\n\n{text}", prep.note) };
    (text, prep.compact)
}

/// Mid-turn: the running turn of `conv_id` reports `tokens` of a `window`. The note when a
/// checkpoint is newly crossed (it rides on the agent's next tool result), else "".
pub async fn take_mid_turn(api: &crate::api::Api, conv_id: &str, tokens: i64, window: i64) -> String {
    let Ok(store) = api.repos.store().await else { return String::new() };
    let settings = crate::api::settings::load(api).await.map(|l| l.fields).unwrap_or_default();
    let Some(shares) = settings_shares(&settings) else { return String::new() };
    let mut state = load(store, conv_id).await;
    let told = int(state.get("told").unwrap_or(&Value::Null));
    let (chats, who) = match (api.repos.chats().await, api.repos.who().await) {
        (Ok(c), Ok(w)) => (c, w),
        _ => return String::new(),
    };
    let head = chats.conv_get(who.clone(), conv_id.to_string(), None, false).await.ok().flatten().unwrap_or(Value::Null);
    // The window the last turn reported; the default (1M) before any.
    let window = if window > 0 { window } else { sizes(&head).1 };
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
    note(level, marks.len(), at, tokens, window, marks.get(level + 1).copied(), &facts)
}

/// The agent's last reply in the chat.
fn last_reply(conv: &Value) -> String {
    conv["messages"].as_array().into_iter().flatten().rev().find(|m| m["role"] == "assistant").map(|m| pystr(&m["content"])).unwrap_or_default()
}

/// `{done} of {total} steps done; you are on {n}` of plan nodes, "" without any.
pub fn plan_line(nodes: Option<&Value>) -> String {
    let Some(nodes) = nodes.and_then(Value::as_array) else { return String::new() };
    let rows = crate::agent::plans::tree::outline_numbers(nodes);
    let leaves: Vec<_> = rows.iter().filter(|(_, n)| n["children"].as_array().is_none_or(Vec::is_empty)).collect();
    if leaves.is_empty() {
        return String::new();
    }
    let done = leaves.iter().filter(|(_, n)| n["status"] == "completed" || n["status"] == "cancelled").count();
    let on = leaves.iter().find(|(_, n)| n["status"] == "in_progress").or_else(|| leaves.iter().find(|(_, n)| n["status"] != "completed" && n["status"] != "cancelled"));
    match on {
        Some((label, _)) => format!("{done} of {} steps done; you are on {label}", leaves.len()),
        None => format!("{done} of {} steps done", leaves.len()),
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
    fn the_plan_line_counts_leaves() {
        let nodes = json!([{"id": "a", "status": "completed"}, {"id": "b", "children": [{"id": "c", "status": "completed"}, {"id": "d", "status": "in_progress"}]}]);
        assert_eq!(plan_line(Some(&nodes)), "2 of 3 steps done; you are on 2.2");
        assert_eq!(plan_line(None), "");
    }
}
