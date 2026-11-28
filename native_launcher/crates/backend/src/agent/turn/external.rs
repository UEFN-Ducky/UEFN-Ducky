//! The context meter of a chat run by an external coding agent (Claude Code, Codex,
//! Cursor): `frontend/ui_web/context_tokens.py` `_external_agent_report` and
//! `_external_agent_breakdown`. The totals are what the agent reported; the rows are
//! Ducky's estimate of what it put in (its tools, the chat's history) and the rest.
//!
//! ponytail: no `include_content` (the context tool never asks for it), so no CLI probe,
//! deployed-skill list or row text. The permission fields (`allow_everything`,
//! `approvals`) and deployed skills wait for the coding-agent registry.

use serde_json::{json, Map, Value};

use super::context::{breakdown_item, Extra};
use super::format::Fmt;
use super::meter::{self, Conversation, History};
use super::pricing::{Gateways, Models};
use super::usage;
use crate::store::pyjson::{int, pystr, truthy};

/// What the plugin host knows of the agent.
pub struct Agent<'a> {
    pub id: &'a str,
    /// The registration's `token_provider`, else the agent id.
    pub token_provider: &'a str,
    /// `coding_agent_cfg(...)["enabled"]`.
    pub enabled: bool,
    /// The configured permission mode, when the registration's defaults have one.
    pub permission_mode: Option<String>,
}

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn field<'a>(doc: &'a Map<String, Value>, name: &str) -> &'a Value {
    doc.get(name).unwrap_or(&Value::Null)
}

/// `resolve_context_window_tokens`: the stored last-step size when it can be trusted,
/// else an estimate from the last call's token buckets.
/// ponytail: the twin of `api/chats.rs`' private `context_window`.
pub fn context_window(stored: i64, input: i64, cache_read: i64, cache_write: i64, turns: i64) -> i64 {
    let [stored, input, cache_read, cache_write, turns] = [stored, input, cache_read, cache_write, turns].map(|n| n.max(0));
    let naive = input + cache_read + cache_write;
    let (larger, smaller) = (input.max(cache_read), input.min(cache_read));
    let estimated = if naive <= 0 {
        0
    } else if turns > 1 {
        ((naive + turns - 1) / turns).max(1)
    } else if smaller > 0 && smaller * 5 >= larger * 4 {
        larger + cache_write
    } else {
        naive
    };
    if stored > 0 && naive > 0 && stored < naive {
        return stored;
    }
    if naive > 0 && (cache_read > 0 || cache_write > 0) && estimated > 0 && (stored == 0 || stored >= naive) {
        return estimated;
    }
    if stored > 0 { stored } else { estimated }
}

/// `_external_agent_breakdown`: the agent's tools, the history (no stubs: the agent keeps
/// its own), and what is left of the reported window.
fn breakdown(history: &Conversation, tools: &[Value], model: &str, provider: &str, context_tokens: i64) -> Vec<Value> {
    let (tool_tokens, _) = meter::tool_report(tools, model, provider);
    let known = tool_tokens + history.summarized + history.conversation;
    let internals = if context_tokens > 0 { (context_tokens - known).max(0) } else { 0 };
    let conversation = if history.conversation != 0 || known != 0 || internals != 0 { history.conversation } else { context_tokens };
    let rows = [
        ("mcp_tools", tool_tokens, tool_tokens > 0),
        ("summarized", history.summarized, history.summarized > 0),
        ("conversation", conversation, true),
        ("agent_internals", internals, internals > 0),
    ];
    rows.into_iter().filter(|(.., shown)| *shown).filter_map(|(id, tokens, _)| breakdown_item(id, tokens, Extra::default())).collect()
}

/// `_external_agent_report` (as `compute_context_usage` passes it on): the chat's usage
/// as `get_chat_context` shows it, `tools` being the tool floor's schemas.
#[allow(clippy::too_many_arguments)]
pub fn report(doc: &Map<String, Value>, agent: &Agent, model: &str, models: &Models, gateways: &Gateways, agent_provider: &str, fmt: Fmt, tools: &[Value]) -> Map<String, Value> {
    let stats = field(doc, "coding_agent_stats").as_object().cloned().unwrap_or_default();
    let stat = |name: &str| stats.get(name).unwrap_or(&Value::Null);
    let sid = s(field(doc, "upstream_session_id")).trim().to_string();
    let session_active = sid.starts_with(&format!("{}:", agent.id)) && sid.chars().count() > agent.id.chars().count() + 1;
    let fallback = if model.is_empty() { "default" } else { model };
    let real_model = { let m = s(stat("model")); if m.is_empty() { fallback.to_string() } else { m } }.trim().to_string();
    let (stored_context, stored_limit, turns) = (int(stat("context_tokens")), int(stat("context_limit")), int(stat("num_turns")));
    let limit = if stored_limit > 0 { stored_limit } else { models.context_limit(&real_model, agent.token_provider, agent_provider).unwrap_or(0) };

    let messages = doc.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let used = usage::report(field(doc, "token_usage"), &messages);
    let calls = used["calls"].as_array().cloned().unwrap_or_default();
    let last = calls.last().cloned().unwrap_or_default();
    let context_tokens = context_window(stored_context, int(&last["input_tokens"]), int(&last["cache_read_tokens"]), int(&last["cache_write_tokens"]), turns);

    let mut info = Map::new();
    info.insert("coding_agent".into(), json!(agent.id));
    info.insert("label".into(), json!(if agent.id == "ducky" { "Ducky" } else { agent.id }));
    info.insert("model".into(), json!(real_model));
    info.insert("enabled".into(), json!(agent.enabled));
    info.insert("session_active".into(), json!(session_active));
    info.insert("num_turns".into(), json!(turns));
    info.insert("context_tokens".into(), json!(context_tokens));
    info.insert("has_run".into(), json!(!stats.is_empty()));
    if let Some(mode) = &agent.permission_mode {
        info.insert("permission_mode".into(), json!(if mode.is_empty() { "acceptEdits" } else { mode }));
    }

    let cost = if calls.is_empty() { None } else { models.usage_cost(agent.id, &real_model, &calls, gateways) };
    let priced: Vec<Value> = calls
        .into_iter()
        .map(|mut call| {
            let cost = models.call_cost(&call, agent.id, &real_model, gateways);
            if let Some(row) = call.as_object_mut() {
                row.insert("cost_usd".into(), json!(cost));
            }
            call
        })
        .collect();

    let (summary, id) = (s(field(doc, "context_summary")), pystr(field(doc, "id")));
    let history = History { messages: &messages, summary: &summary, through: int(field(doc, "context_summary_through")), summary_tokens: int(field(doc, "context_summary_tokens")), conv_id: &id };
    let history = meter::conversation_report(&history, &real_model, agent.token_provider, fmt, None);

    let n = |key: &str| int(&used[key]);
    let f = |key: &str| used[key].as_f64().unwrap_or(0.0);
    let mut out = Map::new();
    for (key, value) in [
        ("used_tokens", json!(context_tokens)),
        ("context_limit", json!(limit)),
        ("input_tokens", json!(n("total_input"))),
        ("output_tokens", json!(n("total_output"))),
        ("total_tokens", json!(n("total_tokens"))),
        ("total_cache_read", json!(n("total_cache_read"))),
        ("total_cache_write", json!(n("total_cache_write"))),
        ("cache_hit_rate", json!(f("cache_hit_rate"))),
        ("cache_hit_rate_cumulative", json!(f("cache_hit_rate_cumulative"))),
        ("call_count", json!(n("call_count"))),
        ("calls", json!(priced)),
        ("cost_usd", json!(cost)),
        ("breakdown", json!(breakdown(&history, tools, &real_model, agent.token_provider, context_tokens))),
        ("omitted", json!([])),
        ("agent_info", Value::Object(info)),
    ] {
        out.insert(key.into(), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_trusts_a_real_last_step() {
        assert_eq!(context_window(0, 0, 0, 0, 0), 0);
        assert_eq!(context_window(50, 100, 100, 10, 0), 50);
        assert_eq!(context_window(0, 100, 90, 10, 0), 110);
        assert_eq!(context_window(500, 100, 10, 10, 3), 40);
        assert_eq!(context_window(500, 100, 0, 0, 0), 500);
    }

    #[test]
    fn the_agent_reports_its_window_and_the_rest_is_internals() {
        let models = Models::from_doc(&json!({"claude_code": [{"id": "sonnet", "context_limit": 200000, "price_in": 3.0, "price_out": 15.0}]}));
        let doc = json!({
            "id": "c1", "upstream_session_id": "claude_code:abc",
            "coding_agent_stats": {"model": "sonnet", "context_tokens": 5000, "num_turns": 2},
            "token_usage": {"total_input": 9000, "total_output": 100, "calls": [{"input_tokens": 9000, "output_tokens": 100, "ts": 1.0}]},
            "messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"}],
        });
        let doc = doc.as_object().cloned().unwrap_or_default();
        let agent = Agent { id: "claude_code", token_provider: "claude_code", enabled: true, permission_mode: Some(String::new()) };
        let out = report(&doc, &agent, "", &models, &Gateways::default(), "", Fmt::Toon, &[]);
        assert_eq!((out["used_tokens"].clone(), out["context_limit"].clone()), (json!(5000), json!(200000)));
        let info = &out["agent_info"];
        assert_eq!((info["label"].clone(), info["session_active"].clone(), info["permission_mode"].clone()), (json!("claude_code"), json!(true), json!("acceptEdits")));
        let rows = out["breakdown"].as_array().cloned().unwrap_or_default();
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap_or_default()).collect();
        assert_eq!(ids, ["conversation", "agent_internals"]);
        assert_eq!(int(&rows[0]["tokens"]) + int(&rows[1]["tokens"]), 5000);
        assert!(out["cost_usd"].as_f64().is_some_and(|c| c > 0.0));
        // Nothing known and nothing reported: one empty conversation row.
        let empty = Map::from_iter([("id".to_string(), json!("c2"))]);
        let out = report(&empty, &agent, "m", &models, &Gateways::default(), "", Fmt::Toon, &[]);
        assert_eq!(out["breakdown"], json!([{"id": "conversation", "label": "Conversation", "tokens": 0, "color": "#fb923c"}]));
        assert_eq!(out["agent_info"]["model"], "m");
    }
}
