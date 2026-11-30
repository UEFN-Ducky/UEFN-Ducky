//! The app's own services from `ducky_app/frontend/*.py` that had no Rust port (gap audit
//! G6): each file names the Python module it replaces. The desktop shell's modules (window,
//! tray, capture, installer, the Python process itself) stay Python.

pub mod feedback;
pub mod uefn_beta;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method, Reach};
use crate::store::pyjson::pystr;

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([("submit_feedback", Method { run: |api, args| Box::pin(feedback::submit_feedback(api, args)), reach: Reach::Anyone })])
}

/// Parity probe (`POST /__rs/app_services/{what}`): the rules on their own.
pub async fn probe(_api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let field = |key: &str| body.get(key).map(pystr).unwrap_or_default();
    match what {
        "uefn_beta" => {
            let root = field("root");
            tokio::task::spawn_blocking(move || uefn_beta::read(&root)).await.unwrap_or(Value::Null)
        }
        "feedback_payload" => feedback::payload(&field("message"), &field("email"), &field("error_log"), &field("app_log"), &field("app_version"), &field("platform")),
        "redact" => feedback::redact(&field("text")).into(),
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

/// `POST /__rs/app_services/{what}`.
pub fn routes(api: Arc<Api>) -> Router {
    let run = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &what, &body).await) };
    Router::new().route("/__rs/app_services/{what}", post(run)).with_state(api)
}
