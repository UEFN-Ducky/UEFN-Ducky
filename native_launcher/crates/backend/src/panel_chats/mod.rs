//! The chat side of the panel that had no Rust port yet (`frontend/ui_web/panel_chats/`,
//! `context_limit.py`, `file_range.py`, `live_agent_runs.py`): see each module.
//!
//! None of these answers a panel method of its own yet, so `methods()` is empty; the
//! parity tests reach them through `/__rs/panel_chats/{function}`.

pub mod context_limit;
pub mod file_range;
pub mod live_runs;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method};
use crate::store::pyjson::{int, pystr, truthy};

/// The panel calls this area answers.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Under the parity tests only: one function on the given body.
pub async fn probe(api: &Api, function: &str, body: &Value) -> Value {
    let s = |name: &str| body.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let n = |name: &str| int(&body[name]);
    let store = || async { api.repos.store().await.map_err(|e| e.0) };
    let result = match function {
        "plan_file_range" => {
            let (status, headers, start, length) = file_range::plan(n("size").max(0) as u64, body["range"].as_str());
            let headers: Map<String, Value> = headers.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
            json!([status, headers, start, length])
        }
        "parse_tokens" => json!(context_limit::parse_tokens(&s("value"))),
        "step_limit" => json!(context_limit::step_limit(&body["step"])),
        "resolve_limit" => {
            let window = n("model_window");
            json!(context_limit::resolve_limit(&body["conv"], &body["step"], n("settings_limit"), |_, _, _| window))
        }
        "handoff_prompt" => json!(context_limit::handoff_prompt(n("limit"))),
        "over_limit" | "requested_handoff" | "clear_request" | "measure_base_next" => {
            let store = match store().await {
                Ok(store) => store,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            let conv_id = s("conv_id");
            match function {
                "over_limit" => json!(context_limit::over_limit(store, &conv_id, n("used"), n("limit")).await),
                "requested_handoff" => json!(context_limit::requested_handoff(store, &conv_id).await),
                "clear_request" => json!(context_limit::clear_request(store, &conv_id).await),
                _ => json!(context_limit::measure_base_next(store, &conv_id).await),
            }
        }
        "live_writer" => json!(live_runs::replay(&body["steps"])),
        _ => return json!({"ok": false, "error": format!("unknown function: {function}")}),
    };
    json!({"ok": true, "result": result})
}

/// The parity tests' path into [`probe`].
pub fn routes(api: Arc<Api>) -> Router {
    let call = |State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &function, &body).await) };
    Router::new().route("/__rs/panel_chats/{function}", post(call)).with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_answers_no_panel_method_yet() {
        assert!(methods().is_empty());
    }
}
