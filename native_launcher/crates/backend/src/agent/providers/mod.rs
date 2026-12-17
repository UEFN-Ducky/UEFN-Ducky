//! Model providers (`backend/agent/providers/`, `accounts.py`, `secrets.py`): the accounts
//! and keys a turn runs as, the events a model streams, and the wrapper every turn runs
//! through (retries, account handoff on quota, the usage outcome).
//!
//! The providers' own HTTP clients are Store gateway plugins (`llm.providers`); they keep
//! running in the plugin sidecar, Python, as the plugin API stays the same.
//! ponytail: `model_fetch` asks each gateway plugin for its model list; it moves with the
//! plugin host.

pub mod accounts;
pub mod cache;
pub mod events;
pub mod models;
pub mod panel;
pub mod secrets;
pub mod thinking;
pub mod usage_log;
pub mod voice;
pub mod wait;
pub mod wrapper;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::turn::pricing::{Gateways, Models};
use crate::api::{Api, Method, Reach};

/// The panel calls answered here, by their name in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident => $reach:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin(panel::$name(api, args)), reach: Reach::$reach }),)*])
        };
    }
    // A key or base URL a phone or the website set would send this PC's traffic to it.
    table! {
        add_gateway_account => ThisPc,
        rename_gateway_account => Anyone,
        reorder_gateway_accounts => Anyone,
        set_gateway_account => ThisPc,
        set_chat_account => Anyone,
        get_chat_account => Anyone,
        set_gateway_account_key => ThisPc,
        set_gateway_auto_switch => Anyone,
    }
}

/// The parity tests' probes: one turn through the wrapper on recorded tries, model picks,
/// wait lines and prompt-cache markers.
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let probe = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &what, &body).await) };
    Router::new().route("/__rs/providers/{what}", post(probe)).with_state(api)
}

/// `replay`: `{provider, key, conv_id, tries: [[event | {"raise": text}]], delays}` →
/// `{events, outcome, raised}`. The key picks the starting account, as `make_provider`
/// does; it never comes back out.
/// `models`: `{catalog, favorite_models, default_model, keep_agent}` → what a new chat's
/// model resolves to: `{strict, create, choice, choice_error}`.
async fn probe(api: &Api, what: &str, body: &Value) -> Value {
    if what == "wait" {
        let text = wait::format_wait_status(body["label"].as_str().unwrap_or_default(), body["percent"].as_f64(), body["detail"].as_str().unwrap_or_default());
        return json!({"ok": true, "text": text, "clamped": wait::clamp_percent(body["percent"].as_f64())});
    }
    if what == "ollama" {
        let (text, percent) = wait::ollama_wait_status(body["local"].as_str().unwrap_or_default(), body["step"].as_i64()).await;
        return json!({"ok": true, "text": text, "percent": percent});
    }
    if what == "cache" {
        return cache_probe(body);
    }
    if what == "usage_log" {
        return usage_log_probe(body).await;
    }
    if what == "models" {
        return match serde_json::from_value::<models::Catalog>(body["catalog"].clone()) {
            Ok(catalog) => {
                let default_model = body["default_model"].as_str().unwrap_or_default();
                let strict = models::resolve_model_strict(&catalog, &body["favorite_models"], default_model);
                let create = models::allow_create_without_model(strict.clone());
                let (choice, why) = models::chat_model_choice(&catalog, default_model, body["keep_agent"].as_bool().unwrap_or(false));
                let choice = choice.map(|found| models::to_json(&Ok(found)));
                json!({"ok": true, "strict": models::to_json(&strict), "create": models::to_json(&create), "choice": choice, "choice_error": why})
            }
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        };
    }
    if what != "replay" {
        return json!({"ok": false, "error": format!("no probe {what}")});
    }
    match replay(api, body).await {
        Ok(answer) => answer,
        Err(error) => json!({"ok": false, "error": error}),
    }
}

/// `cache`: `{cache, fallback_system, tools, messages, sections, prefs, provider, fallback,
/// usage}` → each `cache_utils` answer on them.
fn cache_probe(body: &Value) -> Value {
    let payload = (!body["cache"].is_null()).then(|| serde_json::from_value::<cache::Payload>(body["cache"].clone()).unwrap_or_default());
    let fallback = body["fallback_system"].as_str().unwrap_or_default();
    let list = |name: &str| body[name].as_array().cloned().unwrap_or_default();
    let prefs_all = body["prefs"].as_object().cloned().unwrap_or_default();
    let prefs = move |plugin: &str| prefs_all.get(plugin).and_then(Value::as_object).cloned().unwrap_or_default();
    let sections = list("sections");
    let fallback_on = body["fallback"].as_bool().unwrap_or(true);
    json!({
        "ok": true,
        "system": cache::anthropic_system_blocks(payload.as_ref(), fallback),
        "tools": cache::anthropic_tools_with_cache(&list("tools"), payload.as_ref()),
        "messages": cache::anthropic_messages_with_cache(&list("messages"), payload.as_ref()),
        "openai_system": cache::openai_system_messages(payload.as_ref(), fallback),
        "markers": cache::markers_enabled(&sections, &prefs, body["provider"].as_str().unwrap_or_default(), fallback_on),
        "extended_ttl": cache::extended_ttl_enabled(&sections, &prefs, body["ttl_fallback"].as_bool().unwrap_or(false)),
        "anthropic_usage": cache::parse_anthropic_usage(&body["usage"]),
        "gemini_usage": cache::parse_gemini_usage(&body["usage"]),
        "openai_usage": cache::parse_openai_usage(&body["usage"]),
    })
}

/// `usage_log`: `{now, calls, gateway: [{provider, model, usage, estimate_chars, given,
/// context, cost_usd}], rows, chats, contributions, reports: [{provider, days}], duckies:
/// [{name, profile_id, days}]}` → each call's ledger row and each report on `rows`.
async fn usage_log_probe(body: &Value) -> Value {
    let now = body["now"].as_f64().unwrap_or_else(crate::store::now);
    let list = |name: &str| body[name].as_array().cloned().unwrap_or_default();
    let who = |v: &Value| usage_log::Attribution {
        agent: v["agent"].as_str().unwrap_or_default().into(),
        conv_id: v["conv_id"].as_str().unwrap_or_default().into(),
        ducky_label: v["ducky_label"].as_str().unwrap_or_default().into(),
    };
    let entries: Vec<Value> = list("calls").iter().map(|call| usage_log::entry(call, now).unwrap_or(Value::Null)).collect();
    let mut gateway = Vec::new();
    for g in list("gateway") {
        let text = |name: &str| g[name].as_str().unwrap_or_default().to_string();
        let make = || usage_log::gateway_call(&text("provider"), &text("model"), &g["usage"], g["estimate_chars"].as_i64().unwrap_or(0), &who(&g["given"]), g["cost_usd"].as_f64());
        let call = if g["context"].is_object() { usage_log::with_context(who(&g["context"]), async { make() }).await } else { make() };
        gateway.push(usage_log::entry(&call, now).unwrap_or(Value::Null));
    }
    let (rows, chats, contributions) = (list("rows"), list("chats"), list("contributions"));
    let (models, gateways) = (Models::default(), Gateways::default());
    let days = |v: &Value| v["days"].as_i64().unwrap_or(0);
    let reports: Vec<Value> = list("reports")
        .iter()
        .map(|r| usage_log::usage_report(&rows, r["provider"].as_str().unwrap_or_default(), days(r), now, &chats, &contributions, &models, &gateways))
        .collect();
    let duckies: Vec<Value> = list("duckies")
        .iter()
        .map(|r| usage_log::ducky_usage_report(&rows, r["name"].as_str().unwrap_or_default(), r["profile_id"].as_str().unwrap_or_default(), days(r), now, &chats, &models, &gateways))
        .collect();
    json!({"ok": true, "entries": entries, "gateway": gateway, "reports": reports, "duckies": duckies})
}

async fn replay(api: &Api, body: &Value) -> Result<Value, String> {
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let (provider, key) = (text("provider").trim().to_lowercase(), text("key"));
    let tries = body["tries"].as_array().ok_or("tries: a list of tries")?.iter().map(wrapper::steps_from_json).collect::<Result<VecDeque<_>, _>>()?;
    let store = api.repos.store().await.map_err(crate::api::settings::failed)?;
    let accounts = accounts::Accounts::new(api.repos.data_dir());
    let account = accounts.account_for_key(store, &provider, &key).await.map_err(crate::api::settings::failed)?;
    let mut turn = wrapper::Turn::new(wrapper::Replay { tries }, key);
    turn.account = account;
    turn.handoff = Some(wrapper::Handoff { accounts: &accounts, store, provider, conv_id: text("conv_id") });
    if let Some(delays) = body["delays"].as_array() {
        turn.delays = delays.iter().filter_map(Value::as_f64).collect();
    }
    let (tx, mut rx) = mpsc::channel(1024);
    let (outcome, raised) = turn.run(&tx).await;
    drop(tx);
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(serde_json::to_value(event).map_err(|err| err.to_string())?);
    }
    Ok(json!({"ok": true, "events": events, "outcome": outcome.to_json(), "raised": raised.err()}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_method_here_is_in_the_contract() {
        for name in super::methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }
}
