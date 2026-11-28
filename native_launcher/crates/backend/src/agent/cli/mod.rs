//! Coding-agent CLIs (`backend/agent/coding_agents/`): starting and stopping a chat's CLI
//! ([`exec`]) and the MCP config it launches with ([`mcp`]).
//!
//! ponytail: each CLI's own argv, event reader and login live in its Store plugin
//! (`register_coding_agent`), Python, as the plugin API stays the same; the turn loop
//! (`runner.py`) and file-change tracking (`file_changes.py`) read the turn's events and
//! the workspace journal, so they move with the turn.

pub mod exec;
pub mod mcp;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::api::{Api, Method};

/// No panel call is answered here: Stop and the turn reach [`exec`] from the turn loop.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// The parity tests' probes.
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let probe = |State(_api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body).await) };
    Router::new().route("/__rs/cli/{what}", post(probe)).with_state(api)
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// `run`: `{argv, cwd, env, conv_id, timeout_s, stdin, keep_stdin_open, cancel_after_s,
/// ask, grace_s}` → `{lines, outcome, elapsed_s}`; `ask` is what the polite stop answers.
/// `start`: the same run left going → `{pid}` (the crash test kills the backend under it).
/// `stamp`: `{uefn, identity, conv_id}` → `{uefn}`.
/// `config`: `{servers, conv_id, identity, extra, host_env}` → `{payload}`.
async fn probe(what: &str, body: &Value) -> Value {
    match what {
        "run" | "start" => {
            let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
            let spec = exec::Spec {
                argv: body["argv"].as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect(),
                cwd: text("cwd"),
                env: object(&body["env"]).iter().map(|(key, value)| (key.clone(), crate::store::pyjson::pystr(value))).collect(),
                conv_id: text("conv_id"),
                timeout_s: body["timeout_s"].as_f64().unwrap_or(0.0),
                stdin: body["stdin"].as_str().map(str::to_string),
                keep_stdin_open: body["keep_stdin_open"].as_bool().unwrap_or(false),
                new_group: false,
                spare: body["spare"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect(),
                grace_s: body["grace_s"].as_f64().unwrap_or(exec::STOP_GRACE_S),
            };
            if let Some(ask) = body["ask"].as_bool() {
                exec::set_stop_requester(&spec.conv_id, Some(Arc::new(move || ask)));
            }
            let (stop, cancel) = watch::channel(false);
            if let Some(after) = body["cancel_after_s"].as_f64() {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs_f64(after.max(0.0))).await;
                    let _ = stop.send(true);
                    stop.closed().await;
                });
            }
            let conv_id = spec.conv_id.clone();
            if what == "start" {
                tokio::spawn(exec::run(spec, |_| {}, cancel));
                for _ in 0..200 {
                    if let Some(pid) = exec::pid(&conv_id) {
                        return json!({"ok": true, "pid": pid});
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                return json!({"ok": false, "error": "the CLI did not start"});
            }
            let began = Instant::now();
            let mut lines = Vec::new();
            let ran = exec::run(spec, |line| lines.push(line.to_string()), cancel).await;
            exec::set_stop_requester(&conv_id, None);
            match ran {
                Ok(outcome) => json!({"ok": true, "lines": lines, "outcome": outcome, "elapsed_s": began.elapsed().as_secs_f64()}),
                Err(error) => json!({"ok": false, "error": error}),
            }
        }
        "stamp" => {
            let mut uefn = object(&body["uefn"]);
            let identity = body["identity"].as_object();
            mcp::stamp_identity(&mut uefn, identity, body["conv_id"].as_str().unwrap_or_default());
            json!({"ok": true, "uefn": uefn})
        }
        "config" => {
            let identity = body["identity"].as_object();
            let payload = mcp::config(object(&body["servers"]), body["conv_id"].as_str().unwrap_or_default(), identity, object(&body["extra"]), &object(&body["host_env"]));
            json!({"ok": true, "payload": payload})
        }
        _ => json!({"ok": false, "error": format!("no probe {what}")}),
    }
}
