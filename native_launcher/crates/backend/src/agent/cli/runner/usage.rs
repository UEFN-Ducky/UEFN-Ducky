//! `record_coding_agent_usage` (`coding_agents/runner.py`): what a CLI run used, into the
//! Settings ledger, the chat's `token_usage` and its `coding_agent_stats`.

use serde_json::{json, Map, Value};

use crate::agent::providers::usage_log;
use crate::agent::turn::usage::{self, Call};
use crate::api::Api;
use crate::store::pyjson::{float, int, pystr, truthy};

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// Python's `round(x, 6)`.
fn round6(x: f64) -> f64 {
    format!("{x:.6}").parse().unwrap_or(x)
}

/// The run's usage into `conv` (a chat document). `result` is the launch result
/// (`usage`, `upstream_session_id`), Null for none. Answers the ledger call (always one, so
/// a cancelled or empty run still shows) and, when the run reported tokens, the `usage`
/// event for the panel.
///
/// A CLI that reports a thread's running totals (`cumulative_thread`) is booked by what
/// this run added, from `usage_cursor`; Claude Code's `total_cost_usd` is the session's
/// running total, booked by what this turn added from `cost_cursor`.
pub fn record(conv: &mut Value, agent_id: &str, selected_model: &str, result: &Value, now: f64) -> (Value, Option<Value>) {
    let mut used = result["usage"].as_object().cloned().unwrap_or_default();
    let previous = conv["coding_agent_stats"].as_object().cloned().unwrap_or_default();
    let mut cursor = previous.get("usage_cursor").cloned().unwrap_or(Value::Null);
    let get = |used: &Map<String, Value>, key: &str| used.get(key).cloned().unwrap_or(Value::Null);
    let thread = s(&get(&used, "cumulative_thread"));
    if !thread.is_empty() {
        let totals = json!({
            "thread_id": thread,
            "input": int(&get(&used, "input_tokens")),
            "cached": int(&get(&used, "cache_read_tokens")),
            "output": int(&get(&used, "output_tokens")),
        });
        let keys = ["input", "cached", "output"];
        if !cursor.is_object() || cursor["thread_id"] != json!(thread) || keys.iter().any(|k| int(&totals[*k]) < int(&cursor[*k])) {
            cursor = json!({});
        }
        for (token, key) in [("input_tokens", "input"), ("cache_read_tokens", "cached"), ("output_tokens", "output")] {
            used.insert(token.into(), json!(int(&totals[key]) - int(&cursor[key])));
        }
        cursor = totals;
        // A zero delta is saved too; the booked token records stay as they were.
        let mut stats = previous.clone();
        stats.insert("usage_cursor".into(), cursor.clone());
        conv["coding_agent_stats"] = Value::Object(stats);
    }

    let model = { let m = s(&get(&used, "model")); if m.is_empty() { selected_model.to_string() } else { m } }.trim().to_string();
    let mut cost_usd = used.get("cost_usd").filter(|v| v.is_number()).and_then(Value::as_f64);
    let mut cost_cursor = previous.get("cost_cursor").cloned().unwrap_or(Value::Null);
    let session = s(&result["upstream_session_id"]).trim().to_string();
    if let (true, Some(total), false) = (agent_id == "claude_code", cost_usd, session.is_empty()) {
        let before = if truthy(&cost_cursor["total"]) { float(&cost_cursor["total"]).unwrap_or(0.0) } else { 0.0 };
        let turn = if cost_cursor.is_object() && cost_cursor["session"] == json!(session) && total >= before { total - before } else { total };
        cost_cursor = json!({"session": session, "total": total});
        cost_usd = Some(round6(turn));
    }
    let n = |key: &str| int(&get(&used, key));
    let (inp, out, read, write) = (n("input_tokens"), n("output_tokens"), n("cache_read_tokens"), n("cache_write_tokens"));
    let has_usage = inp != 0 || out != 0 || read != 0 || write != 0;
    let first = |names: &[&str]| names.iter().map(|name| s(&conv[*name])).find(|v| !v.is_empty()).unwrap_or_default();
    let agent = { let a = s(&conv["coding_agent"]); if a.is_empty() { agent_id.to_string() } else { a } };
    let ledger = json!({
        "provider": agent_id,
        "model": model,
        "input_tokens": if has_usage || !thread.is_empty() { inp } else { 1 },
        "output_tokens": out,
        "cache_read_tokens": read,
        "cache_write_tokens": write,
        "cost_usd": cost_usd,
        "conv_id": s(&conv["id"]),
        "agent": agent,
        "ducky_label": first(&["ducky_name", "title"]),
        "ts": now,
    });
    if !has_usage {
        return (ledger, None);
    }
    let call = Call { input_tokens: inp, output_tokens: out, cache_read_tokens: read, cache_write_tokens: write, provider: agent_id.into(), model: model.clone(), cost_usd, ..Call::default() };
    conv["token_usage"] = usage::record_api_call(&conv["token_usage"], &call, now);

    let mut stats = json!({
        "coding_agent": agent_id,
        "model": model,
        "context_tokens": n("context_tokens"),
        "num_turns": n("num_turns"),
        "cost_usd": cost_usd,
        "updated": now,
    });
    let limit = n("context_limit");
    if limit > 0 {
        stats["context_limit"] = json!(limit);
    }
    if let Some(expires) = used.get("cache_expires_at").filter(|v| v.is_number()).and_then(Value::as_f64).filter(|e| *e > 0.0) {
        stats["cache_expires_at"] = json!(expires);
    }
    if cursor.is_object() {
        stats["usage_cursor"] = cursor;
    }
    if cost_cursor.is_object() {
        stats["cost_cursor"] = cost_cursor;
    }
    conv["coding_agent_stats"] = stats;

    let messages = conv["messages"].as_array().cloned().unwrap_or_default();
    let report = usage::report(&conv["token_usage"], &messages);
    let event = json!({
        "type": "usage",
        "conv_id": conv["id"],
        "input_tokens": report["total_input"],
        "output_tokens": report["total_output"],
        "total_tokens": report["total_tokens"],
        "total_cache_read": report["total_cache_read"],
        "total_cache_write": report["total_cache_write"],
        "cache_hit_rate": report["cache_hit_rate"],
        "call_count": report["call_count"],
        "calls": report["calls"],
    });
    (ledger, Some(event))
}

/// [`record`] with its ledger row written (fail-soft); answers the event to push.
pub async fn record_coding_agent_usage(api: &Api, conv: &mut Value, agent_id: &str, selected_model: &str, result: &Value) -> Option<Value> {
    let (ledger, event) = record(conv, agent_id, selected_model, result, crate::store::now());
    let _ = usage_log::log_call(api, &ledger).await;
    event
}

/// The parity probe: `{now, runs: [{conv, agent, model, result}]}` → each run's ledger row
/// (as `log_call` writes it), event and chat after it; the runs go one after another on
/// the same chat when `conv` is null.
pub fn probe(body: &Value) -> Value {
    let now = body["now"].as_f64().unwrap_or(0.0);
    let mut conv = Value::Null;
    let mut out = Vec::new();
    for run in body["runs"].as_array().into_iter().flatten() {
        if !run["conv"].is_null() {
            conv = run["conv"].clone();
        }
        let (ledger, event) = record(&mut conv, run["agent"].as_str().unwrap_or_default(), run["model"].as_str().unwrap_or_default(), &run["result"], now);
        out.push(json!({"ledger": usage_log::entry(&ledger, now), "event": event, "conv": conv}));
    }
    json!({"ok": true, "runs": out})
}
