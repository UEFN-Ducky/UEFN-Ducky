//! Coding-agent CLIs (`backend/agent/coding_agents/`): which agents there are and their
//! settings ([`agents`]), starting and stopping a chat's CLI ([`exec`]), the git locks a
//! kill leaves ([`git_locks`]), the MCP config a CLI launches with ([`mcp`]) and what
//! every CLI turn shares: its result, the tool trim, the tool-server wait ([`shared`]),
//! the status a quiet turn shows ([`stall`]), a CLI run in a panel terminal ([`pty`]) and
//! the fresh session a too-big thread starts on ([`session_refresh`]), and the undo of plan
//! ticks a turn that changed nothing claimed ([`tick_claim`]), and what an outside agent
//! changed on disk ([`file_changes`]).
//!
//! ponytail: each CLI's own argv, event reader and login live in its Store plugin
//! (`register_coding_agent`), Python, as the plugin API stays the same.

pub mod agents;
pub mod git_locks;
pub mod mcp;
pub mod session_refresh;
pub mod shared;
pub mod tick_claim;

// Not reached by production code: a coding turn runs in the plugin sidecar (turn/chat.rs),
// and nothing outside this folder calls these (`shared` takes only `exec::Outcome`). They
// answer the parity tests' `/__rs/cli/*` probes, as the reference the sidecar's behaviour is
// checked against. Fix a bug in the sidecar path first; delete these once the parity suite
// no longer needs them.
pub mod exec;
pub mod file_changes;
pub mod pty;
pub mod runner;
pub mod stall;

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
    // ponytail: some sub-probes keep `|v: &Value|` closures across awaits, so their futures
    // are not Send for every lifetime; this test-only route drives them on a blocking
    // thread. Make those closures fns if a probe ever serves the app.
    let probe = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move {
        let handle = tokio::runtime::Handle::current();
        let answer = tokio::task::spawn_blocking(move || handle.block_on(probe(&api, &what, &body))).await;
        Json(answer.unwrap_or_else(|_| serde_json::json!({"ok": false, "error": "probe panicked"})))
    };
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
/// `agents`: `{registry, saved, names, patch, modes}` → every name, label and settings answer.
/// `which`: `{name, override}` → `{path}`. `git_locks`: `{repo, clean}` → `{top, locks, removed}`.
async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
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
        "agents" => {
            let registry: agents::Registry = match serde_json::from_value(body["registry"].clone()) {
                Ok(registry) => registry,
                Err(err) => return json!({"ok": false, "error": err.to_string()}),
            };
            let saved = &body["saved"];
            let names: Vec<Value> = body["names"].as_array().cloned().unwrap_or_default();
            let normalized: Vec<String> = names.iter().map(|name| registry.normalize(name.as_str())).collect();
            let labels: Vec<String> = names.iter().map(|name| registry.label(name.as_str().unwrap_or_default())).collect();
            let plugin_ids: Vec<String> = names.iter().map(|name| registry.plugin_id(name.as_str().unwrap_or_default())).collect();
            let cfgs: Vec<Value> = names.iter().map(|name| agents::coding_agent_cfg(&registry, saved, name.as_str().unwrap_or_default())).collect();
            let modes: Vec<Value> = body["modes"].as_array().into_iter().flatten().map(|mode| match agents::normalize_mode(mode) {
                Ok(mode) => json!({"mode": mode}),
                Err(error) => json!({"error": error}),
            }).collect();
            json!({
                "ok": true,
                "contributed": registry.contributed(),
                "normalized": normalized,
                "labels": labels,
                "plugin_ids": plugin_ids,
                "cfgs": cfgs,
                "dict": agents::coding_agents_dict(&registry, saved),
                "patched": agents::patch_coding_agents(&registry, saved, &body["patch"]),
                "instant": agents::instant_detect_payload(&registry, saved),
                "modes": modes,
            })
        }
        "which" => {
            let (name, path) = (body["name"].as_str().unwrap_or_default().to_string(), body["override"].as_str().unwrap_or_default().to_string());
            let found = tokio::task::spawn_blocking(move || agents::which_cli(&name, &path)).await.unwrap_or_default();
            json!({"ok": true, "path": found})
        }
        "git_locks" => {
            let repo = std::path::PathBuf::from(body["repo"].as_str().unwrap_or_default());
            let clean = body["clean"].as_bool().unwrap_or(false);
            let work = move || {
                let top = git_locks::repo_top(&repo).map(|top| top.to_string_lossy().into_owned());
                let locks: Vec<String> = git_locks::lock_files(&repo).iter().map(|lock| lock.to_string_lossy().into_owned()).collect();
                let removed = if clean { git_locks::clean(&[repo], Duration::ZERO) } else { Vec::new() };
                json!({"ok": true, "top": top, "locks": locks, "removed": removed})
            };
            tokio::task::spawn_blocking(work).await.unwrap_or_else(|err| json!({"ok": false, "error": err.to_string()}))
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
        "shared" => shared::probe(body).await,
        "stall" => stall::probe(body),
        "pty" => pty::probe(body),
        "session" => session_refresh::probe(api, body).await,
        "tick_claim" => tick_claim::probe(api, body).await,
        "file_changes" => file_changes::probe(api, body).await,
        "runner_usage" => runner::usage::probe(body),
        "runner_turn" => runner::probe(api, body).await,
        "runner_checkpoint" => runner::checkpoint::probe(body),
        "runner_prep" => {
            let body = body.clone();
            tokio::task::spawn_blocking(move || runner::prep::probe(&body)).await.unwrap_or_else(|err| json!({"ok": false, "error": err.to_string()}))
        }
        _ => json!({"ok": false, "error": format!("no probe {what}")}),
    }
}
