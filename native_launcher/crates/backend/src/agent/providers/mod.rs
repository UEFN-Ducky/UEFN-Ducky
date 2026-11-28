//! Model providers (`backend/agent/providers/`, `accounts.py`, `secrets.py`): the accounts
//! and keys a turn runs as, the events a model streams, and the wrapper every turn runs
//! through (retries, account handoff on quota, the usage outcome).
//!
//! The providers' own HTTP clients are Store gateway plugins (`llm.providers`); they keep
//! running in the plugin sidecar, Python, as the plugin API stays the same.
//! ponytail: `cache_utils` (prompt-cache markers) and `model_fetch` read plugin prefs and
//! call plugin hooks; they move with the plugin host.

pub mod accounts;
pub mod events;
pub mod models;
pub mod panel;
pub mod secrets;
pub mod thinking;
pub mod wrapper;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::api::{Api, Method, Reach};

/// The panel calls answered here, by their name in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin(panel::$name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        add_gateway_account,
        rename_gateway_account,
        reorder_gateway_accounts,
        set_gateway_account,
        set_chat_account,
        get_chat_account,
        set_gateway_account_key,
        set_gateway_auto_switch,
    }
}

/// The parity tests' probe: one turn through the wrapper on recorded tries.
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
