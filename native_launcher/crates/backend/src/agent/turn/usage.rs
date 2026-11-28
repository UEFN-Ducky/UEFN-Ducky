//! A chat's token log (`conv.token_usage`): one row per model call, the totals, and the
//! `usage` push the panel shows after every step.

use serde_json::{json, Value};

use crate::store::pyjson::{pystr, truthy};

const MAX_CALLS: usize = 500;

/// `int(x or 0)` as Python reads a stored count.
fn count(value: &Value) -> i64 {
    if !truthy(value) {
        return 0;
    }
    match value {
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).unwrap_or(0),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn float(value: &Value) -> f64 {
    if !truthy(value) {
        return 0.0;
    }
    match value {
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn text(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn cost(value: &Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64()),
        Value::Bool(b) => json!(f64::from(u8::from(*b))),
        _ => Value::Null,
    }
}

pub fn empty() -> Value {
    json!({"total_input": 0, "total_output": 0, "total_cache_read": 0, "total_cache_write": 0, "calls": []})
}

/// `normalize_token_usage`: the stored log with every field typed and clamped.
pub fn normalize(raw: &Value) -> Value {
    if !raw.is_object() {
        return empty();
    }
    let calls: Vec<Value> = raw["calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e.is_object())
        .map(|e| {
            json!({
                "ts": float(&e["ts"]),
                "step": count(&e["step"]),
                "input_tokens": count(&e["input_tokens"]).max(0),
                "output_tokens": count(&e["output_tokens"]).max(0),
                "cache_read_tokens": count(&e["cache_read_tokens"]).max(0),
                "cache_write_tokens": count(&e["cache_write_tokens"]).max(0),
                "provider": text(&e["provider"]),
                "model": text(&e["model"]),
                "cost_usd": cost(&e["cost_usd"]),
            })
        })
        .collect();
    let keep = calls.len().saturating_sub(MAX_CALLS);
    json!({
        "total_input": count(&raw["total_input"]).max(0),
        "total_output": count(&raw["total_output"]).max(0),
        "total_cache_read": count(&raw["total_cache_read"]).max(0),
        "total_cache_write": count(&raw["total_cache_write"]).max(0),
        "calls": calls[keep..],
    })
}

/// One model call's numbers.
#[derive(Clone, Debug, Default)]
pub struct Call {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub step: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub provider: String,
    pub model: String,
    pub cost_usd: Option<f64>,
}

/// `record_api_call`: the log with this call appended (unchanged, only normalized, when
/// the call counted nothing). `ts` = seconds since the epoch.
pub fn record_api_call(stored: &Value, call: &Call, ts: f64) -> Value {
    let (inp, out) = (call.input_tokens.max(0), call.output_tokens.max(0));
    let (read, write) = (call.cache_read_tokens.max(0), call.cache_write_tokens.max(0));
    let mut usage = normalize(stored);
    if inp == 0 && out == 0 && read == 0 && write == 0 {
        return usage;
    }
    let calls = usage["calls"].as_array_mut().expect("normalize makes calls a list");
    calls.push(json!({
        "ts": ts, "step": call.step.max(0), "input_tokens": inp, "output_tokens": out,
        "cache_read_tokens": read, "cache_write_tokens": write,
        "provider": call.provider, "model": call.model, "cost_usd": call.cost_usd,
    }));
    if calls.len() > MAX_CALLS {
        calls.drain(..calls.len() - MAX_CALLS);
    }
    for (key, add) in [("total_input", inp), ("total_output", out), ("total_cache_read", read), ("total_cache_write", write)] {
        usage[key] = json!(usage[key].as_i64().unwrap_or(0) + add);
    }
    usage
}

/// `usage_from_messages`: the old per-message usage blobs, summed.
pub fn usage_from_messages(messages: &[Value]) -> (i64, i64) {
    messages.iter().filter(|m| m["usage"].is_object()).fold((0, 0), |(i, o), m| (i + count(&m["usage"]["input_tokens"]), o + count(&m["usage"]["output_tokens"])))
}

/// Python's `min(100.0, round(part / whole * 100.0, 1))`; 0.0 when `whole` is not positive.
fn rate(part: i64, whole: i64) -> f64 {
    if whole <= 0 {
        return 0.0;
    }
    // Rust's `{:.1}` rounds the exact binary value half-to-even, as Python's round does.
    let rounded: f64 = format!("{:.1}", part as f64 / whole as f64 * 100.0).parse().unwrap_or(0.0);
    rounded.min(100.0)
}

/// `token_usage_report`: totals and per-call history for the panel.
pub fn report(stored: &Value, messages: &[Value]) -> Value {
    let logged = normalize(stored);
    let (mut total_input, mut total_output) = (logged["total_input"].as_i64().unwrap_or(0), logged["total_output"].as_i64().unwrap_or(0));
    if total_input == 0 && total_output == 0 {
        let (i, o) = usage_from_messages(messages);
        if i != 0 || o != 0 {
            (total_input, total_output) = (i, o);
        }
    }
    let calls = logged["calls"].as_array().cloned().unwrap_or_default();
    let last_rate = calls.last().map_or(0.0, |last| rate(count(&last["cache_read_tokens"]), count(&last["input_tokens"])));
    let read = logged["total_cache_read"].as_i64().unwrap_or(0);
    json!({
        "total_input": total_input,
        "total_output": total_output,
        "total_tokens": total_input + total_output,
        "total_cache_read": read,
        "total_cache_write": logged["total_cache_write"],
        "cache_hit_rate": last_rate,
        "cache_hit_rate_cumulative": rate(read, total_input),
        "call_count": calls.len(),
        "calls": calls,
    })
}

/// `_push_token_usage`: the `usage` event after a model call. `usage` = that call's
/// provider usage (`cache_read_tokens`, `cache_write_tokens`).
pub fn usage_event(conv_id: &str, report: &Value, call_input: i64, call_output: i64, step: i64, usage: &Value) -> Value {
    json!({
        "type": "usage",
        "conv_id": conv_id,
        "input_tokens": report["total_input"],
        "output_tokens": report["total_output"],
        "total_tokens": report["total_tokens"],
        "total_cache_read": report["total_cache_read"],
        "total_cache_write": report["total_cache_write"],
        "cache_hit_rate": report["cache_hit_rate"],
        "call_count": report["call_count"],
        "call_input": call_input,
        "call_output": call_output,
        "call_cache_read": count(&usage["cache_read_tokens"]),
        "call_cache_write": count(&usage["cache_write_tokens"]),
        "step": step,
        "calls": report["calls"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_and_report() {
        let call = Call { input_tokens: 400, output_tokens: 20, cache_read_tokens: 300, ..Call::default() };
        let usage = record_api_call(&Value::Null, &call, 1.5);
        let r = report(&usage, &[]);
        assert_eq!(r["total_tokens"], 420);
        assert_eq!(r["cache_hit_rate"], 75.0);
        assert_eq!(rate(1, 8), 12.5);
        assert_eq!(report(&Value::Null, &[json!({"usage": {"input_tokens": 3, "output_tokens": 4}})])["total_tokens"], 7);
    }
}
