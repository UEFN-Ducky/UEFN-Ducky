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
//! ponytail: `start_fresh` (handoff turn, session reset, next turn) is the keeper's
//! orchestration on `agent/turn`; it is not here. `used` is the sidebar's count
//! (`api/chats.rs::context_tokens`), passed in by the caller.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::agent::turn::agents::HANDOFF_PROMPT;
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
    fn the_handoff_budget_is_printed_with_commas() {
        assert!(handoff_prompt(600_000).ends_with("Keep the handoff under 18,000 tokens (about 13,500 words)."));
        assert!(handoff_prompt(0).ends_with("under 1,000 tokens (about 750 words)."));
        assert_eq!(commas(1_234_567), "1,234,567");
    }
}
