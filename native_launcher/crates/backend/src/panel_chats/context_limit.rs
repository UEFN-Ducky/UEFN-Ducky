//! Context limit (`frontend/ui_web/context_limit.py`): an agent past its token limit
//! starts a fresh session between turns.
//!
//! The limit comes from, first to last: a `Context: 200k` line in the plan step it works,
//! the chat's own `context_limit_tokens`, the `context_limit_tokens` setting, then 95% of
//! the model's context window (950k when the window is unknown). Before that the context
//! checkpoints (`context_checkpoint.rs`) ask the agent to compact or start fresh. Only growth past a fresh
//! session's first size (its base) counts toward it.
//!
//! The `fresh_session:` request itself is written by `ducky_fresh_session`
//! (`agent/turn/chat_tools.rs`).
//!
//! The team keeper asks [`member_over_limit`] before it wakes a member, and a member past a
//! limit someone set starts through [`start_fresh`] (handoff turn, session reset, then its
//! whole task with the handoff). With no limit set (no step line, no chat limit, no
//! setting) nobody is started fresh: the checkpoints alone ask. `used` is the sidebar's
//! count (`api/chats.rs::context_tokens`).

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use crate::agent::turn::agents::HANDOFF_PROMPT;
use crate::api::Api;
use crate::store::pyjson::{int, pystr, truthy};
use crate::store::{kv, Store};

pub const DEFAULT_SHARE: f64 = 0.95;
pub const FALLBACK_TOKENS: i64 = 950_000;
/// The handoff's budget, as a share of the limit.
pub const HANDOFF_SHARE: f64 = 0.03;
const TABLE: &str = "workspace_state";

static TOKENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*([\d.,]+)\s*([km])?\s*$").expect("tokens pattern"));
static STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[\s>*_`-]*context\s*:\s*([\d.,]+)\s*([km])?\b").expect("step pattern"));

/// `str(value or "")`.
fn text(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `parse_tokens`: `200k` → 200000, `1.5m` → 1500000, `200,000` → 200000; 0 when unreadable.
pub fn parse_tokens(value: &str) -> i64 {
    let Some(m) = TOKENS.captures(value) else { return 0 };
    let Ok(n) = m[1].replace(',', "").parse::<f64>() else { return 0 };
    let scale = match m.get(2).map(|g| g.as_str().to_lowercase()).as_deref() {
        Some("k") => 1_000.0,
        Some("m") => 1_000_000.0,
        _ => 1.0,
    };
    ((n * scale) as i64).max(0)
}

/// `step_limit`: the `Context: 200k` line of a plan step (its title or notes); 0 without one.
pub fn step_limit(step: &Value) -> i64 {
    let said = match step {
        Value::Object(o) => format!("{}\n{}", text(o.get("content")), text(o.get("body_markdown"))),
        other => text(Some(other)),
    };
    STEP.captures(&said).map_or(0, |m| parse_tokens(&format!("{}{}", &m[1], m.get(2).map_or("", |g| g.as_str()))))
}

/// `default_limit`: the setting, else 95% of the chat's model window, else 950k.
/// `model_window(agent, model, provider)` is the listed window (0 when unknown).
pub fn default_limit(conv: &Value, settings_limit: i64, model_window: impl FnOnce(&str, &str, &str) -> i64) -> i64 {
    if settings_limit > 0 {
        return settings_limit;
    }
    let model = text(conv.get("model"));
    let agent = Some(text(conv.get("coding_agent"))).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into());
    let mut window = conv.get("coding_agent_stats").filter(|s| s.is_object()).map_or(0, |s| int(&s["context_limit"]));
    if window == 0 && !model.is_empty() {
        window = model_window(&agent, &model, &text(conv.get("provider")));
    }
    if window > 0 {
        (window as f64 * DEFAULT_SHARE) as i64
    } else {
        FALLBACK_TOKENS
    }
}

/// `resolve_limit`: the plan step's line, else the chat's own limit, else the default.
pub fn resolve_limit(conv: &Value, step: &Value, settings_limit: i64, model_window: impl FnOnce(&str, &str, &str) -> i64) -> i64 {
    Some(step_limit(step))
        .filter(|n| *n != 0)
        .or_else(|| Some(int(conv.get("context_limit_tokens").unwrap_or(&Value::Null))).filter(|n| *n != 0))
        .unwrap_or_else(|| default_limit(conv, settings_limit, model_window))
}

fn base_key(conv_id: &str) -> String {
    format!("fresh_base:{conv_id}")
}

fn fresh_key(conv_id: &str) -> String {
    format!("fresh_session:{conv_id}")
}

/// `_fresh_base`: what a fresh session of this chat costs before any work (its first size
/// after the reset). The first check after a reset records `used` as that base. 0 before
/// any fresh start, and on a read that fails.
pub async fn fresh_base(store: &Store, conv_id: &str, used: i64) -> i64 {
    let Ok(Some(Value::Object(doc))) = kv::get_doc(store, TABLE, base_key(conv_id)).await else { return 0 };
    match doc.get("base") {
        None | Some(Value::Null) => match kv::set_doc(store, TABLE, base_key(conv_id), json!({"base": used, "at": crate::store::now()})).await {
            Ok(()) => used,
            Err(_) => 0,
        },
        Some(base) => int(base),
    }
}

/// `_measure_base_next`: after a reset, the next check records the fresh session's size.
pub async fn measure_base_next(store: &Store, conv_id: &str) {
    let _ = kv::set_doc(store, TABLE, base_key(conv_id), json!({"base": null, "at": crate::store::now()})).await;
}

/// `over_limit`: `(used, limit)` when the chat's context grew past its limit, else None.
pub async fn over_limit(store: &Store, conv_id: &str, used: i64, limit: i64) -> Option<(i64, i64)> {
    (limit > 0 && used - fresh_base(store, conv_id, used).await > limit).then_some((used, limit))
}

/// `requested_handoff`: the handoff a chat asked to start fresh with, or None.
pub async fn requested_handoff(store: &Store, conv_id: &str) -> Option<String> {
    match kv::get_doc(store, TABLE, fresh_key(conv_id)).await {
        Ok(Some(Value::Object(doc))) => Some(text(doc.get("handoff"))),
        _ => None,
    }
}

/// `clear_request`.
pub async fn clear_request(store: &Store, conv_id: &str) {
    let _ = kv::delete_doc(store, TABLE, fresh_key(conv_id)).await;
}

/// `f"{n:,}"`.
fn commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// The limit someone set, first to last: the plan step's `Context:` line, the chat's own
/// `context_limit_tokens`, the setting. 0 when none is set.
pub fn set_limit(conv: &Value, step: &Value, settings_limit: i64) -> i64 {
    let own = int(conv.get("context_limit_tokens").unwrap_or(&Value::Null));
    [step_limit(step), own, settings_limit].into_iter().find(|n| *n > 0).unwrap_or(0)
}

/// The `context_limit_tokens` setting: a number or `200k`.
fn setting_limit(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::String(said)) => parse_tokens(said),
        Some(other) => int(other).max(0),
        None => 0,
    }
}

/// `over_limit` for a team member the keeper is about to wake (`team_keeper._wake_member`):
/// `(used, limit)` when its chat grew past a limit someone set ([`set_limit`]); `step` is the
/// work it is woken for. None for a group, with no limit, and on a read that fails.
pub async fn member_over_limit(api: &Api, conv_id: &str, step: &Value) -> Option<(i64, i64)> {
    let (_, doc) = super::conversations::load(api, conv_id, false).await.ok()??;
    let doc = Value::Object(doc);
    if truthy(&doc["is_group"]) {
        return None;
    }
    let settings = super::conversations::settings(api).await.unwrap_or_default();
    let limit = set_limit(&doc, step, setting_limit(settings.get("context_limit_tokens")));
    if limit <= 0 {
        return None;
    }
    let used = crate::api::chats::context_tokens(&doc);
    let store = api.repos.store().await.ok()?;
    over_limit(store, conv_id, used, limit).await
}

/// `_IDLE_WAIT_S`: how long the handoff turn may take, and the wait for its run to end.
const IDLE_WAIT_S: f64 = 600.0;

/// The fresh session's first message: the handoff (cut to about four characters a token of
/// its budget) and the member's task; the task alone when the handoff is empty.
pub fn fresh_text(handoff: &str, next_text: &str, limit: i64) -> String {
    let cap = 4_000usize.max(((limit as f64 * HANDOFF_SHARE) as usize) * 4);
    let handoff: String = handoff.trim().chars().take(cap).collect();
    if handoff.is_empty() {
        return next_text.to_string();
    }
    crate::agent::turn::agents::recycle_message(&handoff, next_text)
}

/// `start_fresh` with the chat writing its own handoff first: the handoff turn, the session
/// reset (history, plan, lane, seat and approvals stay), then the next turn with the handoff
/// and `next_text`. A failed handoff or reset keeps the old session and still starts
/// `next_text`. Runs between turns. True when the chat started fresh.
/// ponytail: no "Started fresh at 600k → 4k tokens" line in the chat yet.
pub async fn start_fresh(api: &Arc<Api>, conv_id: &str, next_text: &str, limit: i64) -> bool {
    use crate::agent::turn::agents::start_chat;
    let limit = if limit > 0 { limit } else { FALLBACK_TOKENS };
    let out = crate::agent::teams::tools::run_and_wait(api, conv_id, &handoff_prompt(limit), "agent", "", IDLE_WAIT_S, false, Vec::new()).await;
    let handoff = if out["status"] == "done" { text(out.get("assistant_text")).trim().to_string() } else { String::new() };
    if handoff.is_empty() {
        start_chat(conv_id, next_text, "");
        return false;
    }
    // A handoff's reply lands before its run is marked idle, and the reset refuses a running chat.
    crate::agent::turn::state::RUNS.wait_for_idle(conv_id, Duration::from_secs_f64(IDLE_WAIT_S)).await;
    let reset = crate::agent::turn::chat_tools::call(Arc::clone(api), "ducky_reset_chat_context", &json!({"conv_id": conv_id, "segments": ["session"]}), &json!({})).await;
    if truthy(&reset["isError"]) || truthy(&reset["error"]) {
        start_chat(conv_id, next_text, "");
        return false;
    }
    if let Ok(store) = api.repos.store().await {
        measure_base_next(store, conv_id).await;
    }
    start_chat(conv_id, &fresh_text(&handoff, next_text, limit), "");
    true
}

/// `handoff_prompt`: the handoff ask, with its budget.
pub fn handoff_prompt(limit: i64) -> String {
    let budget = ((limit as f64 * HANDOFF_SHARE) as i64).max(1_000);
    format!(
        "{HANDOFF_PROMPT} Your context is full: this chat starts a fresh session next. Keep the handoff under {} tokens (about {} words).",
        commas(budget),
        commas(budget * 3 / 4)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_step_lines_read_as_python_reads_them() {
        let cases = [("200k", 200_000), ("1.5m", 1_500_000), ("200,000", 200_000), (" 77K ", 77_000), ("", 0), ("abc", 0), ("1.2.3", 0), ("5 kb", 0)];
        for (said, n) in cases {
            assert_eq!(parse_tokens(said), n, "{said}");
        }
        assert_eq!(step_limit(&json!({"content": "Port it", "body_markdown": "Why\n> **Context: 150k** tokens"})), 150_000);
        assert_eq!(step_limit(&json!("context:2m")), 2_000_000);
        assert_eq!(step_limit(&json!("Context: 200kb")), 0);
        assert_eq!(step_limit(&json!(null)), 0);
    }

    #[test]
    fn the_limit_falls_through_step_chat_setting_window() {
        let none = |_: &str, _: &str, _: &str| 0;
        let conv = json!({"context_limit_tokens": 90_000, "model": "m"});
        assert_eq!(resolve_limit(&conv, &json!("Context: 10k"), 0, none), 10_000);
        assert_eq!(resolve_limit(&conv, &Value::Null, 0, none), 90_000);
        assert_eq!(resolve_limit(&json!({}), &Value::Null, 50_000, none), 50_000);
        assert_eq!(resolve_limit(&json!({"model": "m"}), &Value::Null, 0, |a, _, _| if a == "ducky" { 200_000 } else { 0 }), 190_000);
        assert_eq!(resolve_limit(&json!({"coding_agent_stats": {"context_limit": 1_000_000}}), &Value::Null, 0, none), 950_000);
        assert_eq!(resolve_limit(&json!({}), &Value::Null, 0, none), FALLBACK_TOKENS);
    }

    #[test]
    fn only_a_limit_someone_set_counts_for_a_fresh_start() {
        let conv = json!({"context_limit_tokens": 90_000, "model": "m"});
        assert_eq!(set_limit(&conv, &json!("## Port it\nContext: 10k"), 50_000), 10_000);
        assert_eq!(set_limit(&conv, &Value::Null, 50_000), 90_000);
        assert_eq!(set_limit(&json!({}), &Value::Null, 50_000), 50_000);
        // No step line, no chat limit, no setting: nothing changes (no window default here).
        assert_eq!(set_limit(&json!({"model": "m", "coding_agent_stats": {"context_limit": 200_000}}), &Value::Null, 0), 0);
        assert_eq!(setting_limit(Some(&json!("200k"))), 200_000);
        assert_eq!(setting_limit(Some(&json!(120_000))), 120_000);
        assert_eq!(setting_limit(None), 0);
    }

    #[test]
    fn the_fresh_session_starts_with_the_handoff_and_the_whole_task() {
        let text = fresh_text("Done: A. Next: B.", "Your task: the sub plan", 600_000);
        assert!(text.contains("FRESH session") && text.contains("## Handoff from previous session\nDone: A. Next: B."));
        assert!(text.ends_with("## Continue with this task\nYour task: the sub plan"));
        // The handoff is cut to its budget (3% of the limit, about 4 characters a token, at least 4,000).
        let long = "x".repeat(10_000);
        let cut = fresh_text(&long, "task", 10_000);
        assert!(cut.contains(&"x".repeat(4_000)) && !cut.contains(&"x".repeat(4_001)));
        assert_eq!(fresh_text("  ", "task", 10_000), "task");
    }

    #[test]
    fn the_handoff_budget_is_printed_with_commas() {
        assert!(handoff_prompt(600_000).ends_with("Keep the handoff under 18,000 tokens (about 13,500 words)."));
        assert!(handoff_prompt(0).ends_with("under 1,000 tokens (about 750 words)."));
        assert_eq!(commas(1_234_567), "1,234,567");
    }
}
