//! Terminals (`frontend/ui_web/terminal/`): the panel's `terminal_*` calls, the command
//! card's rule, the commit guard and the agent runs' memory budget.
//!
//! [`methods`] is this area's part of the route table; [`routes`] adds the test-only probe
//! (`/__rs/terminals/<what>`) the parity tests check the guards with.

pub mod approval;
pub mod commit_guard;
pub mod focus_guard;
pub mod install_guard;
pub mod known;
pub mod manager;
pub mod output;
pub mod package_guard;
pub mod path_env;
pub mod plain_keys;
pub mod resource_guard;
pub mod run_durations;
pub mod session;
pub mod shells;
pub mod simple; // a command that needs no shell
pub mod tools;
pub mod wait; // a wait that needs no shell

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::extract::Path as UrlPath;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use manager::MANAGER;

type Fields = Map<String, Value>;

/// `str(args[name] or default)`.
fn text(args: &Fields, name: &str) -> String {
    match args.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn flag(args: &Fields, name: &str, default: bool) -> bool {
    args.get(name).map_or(default, crate::store::pyjson::truthy)
}

fn number(args: &Fields, name: &str, default: f64) -> f64 {
    args.get(name).and_then(Value::as_f64).unwrap_or(default)
}

pub async fn terminal_list(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(json!({"sessions": MANAGER.list()}))
}

pub async fn terminal_spawn(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let shell = Some(text(&args, "shell")).filter(|shell| !shell.is_empty()).unwrap_or_else(|| "bash".into());
    Ok(MANAGER
        .spawn(
            &api,
            &shell,
            &text(&args, "cwd"),
            &text(&args, "title"),
            flag(&args, "push_open", false),
            &text(&args, "conv_id"),
            flag(&args, "reuse_idle", false),
            flag(&args, "activate", true),
            flag(&args, "from_agent", false),
            &[],
        )
        .await)
}

pub async fn terminal_kill(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let id = text(&args, "session_id");
    known::closed(&api, id.trim()).await;
    Ok(MANAGER.kill(&api, id.trim(), true))
}

pub async fn terminal_hold(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    MANAGER.hold(text(&args, "session_id").trim());
    Ok(json!({"ok": true}))
}

pub async fn terminal_let_go(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    MANAGER.let_go(text(&args, "session_id").trim());
    Ok(json!({"ok": true}))
}

pub async fn terminal_busy(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(MANAGER.busy_one(text(&args, "session_id").trim()).await)
}

pub async fn terminal_busy_many(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let ids: Vec<String> = args.get("session_ids").and_then(Value::as_array).into_iter().flatten().map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_string)).collect();
    Ok(MANAGER.busy_many(&ids).await)
}

/// `set_visible_terminals`: the terminals a window shows now (`ids`, window `viewer_id`).
pub async fn set_visible_terminals(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let ids: Vec<String> = args.get("ids").and_then(Value::as_array).into_iter().flatten().filter(|id| crate::store::pyjson::truthy(id)).map(crate::store::pyjson::pystr).collect();
    MANAGER.set_visible_terminals(&ids, &text(&args, "viewer_id")).await;
    Ok(json!(true))
}

/// The tab's size for its shell's pty (its bridge's `resize` frame does the same).
pub async fn terminal_resize(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let size = |name: &str, default: f64| number(&args, name, default).clamp(1.0, 1000.0) as u16;
    Ok(match MANAGER.get(text(&args, "session_id").trim()) {
        Some(session) => match session.resize(size("cols", 120.0), size("rows", 30.0)) {
            Ok(()) => json!({"ok": true}),
            Err(error) => json!({"ok": false, "error": error}),
        },
        None => json!({"ok": false, "error": "session not found"}),
    })
}

pub async fn terminal_request_command(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (session_id, command) = (text(&args, "session_id").trim().to_string(), text(&args, "command"));
    let (source, conv_id) = (text(&args, "source"), text(&args, "conv_id"));
    if flag(&args, "agent_run", false) {
        let out = MANAGER
            .run_agent_command(
                &api,
                &session_id,
                &command,
                &source,
                &conv_id,
                flag(&args, "background", false),
                flag(&args, "wait", true),
                number(&args, "approval_timeout_s", 120.0),
                number(&args, "command_timeout_s", 300.0),
                flag(&args, "auto_approve", false),
                number(&args, "expect_minutes", 0.0),
            )
            .await;
        return Ok(out);
    }
    Ok(match MANAGER.request(&api, &session_id, &command, &source, &conv_id, false, true, false, 300.0) {
        Ok(pending) => json!({"ok": true, "request_id": pending.request_id, "status": "pending_approval"}),
        Err(refused) => refused,
    })
}

pub async fn terminal_pending_commands(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(Value::Array(MANAGER.pending_cards()))
}

pub async fn terminal_approve_command(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let scope = Some(text(&args, "scope")).filter(|scope| !scope.is_empty()).unwrap_or_else(|| "once".into());
    Ok(MANAGER.approve(&api, text(&args, "request_id").trim(), &scope, text(&args, "answered_in").trim()).await)
}

pub async fn terminal_reject_command(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let reason = Some(text(&args, "reason")).filter(|reason| !reason.is_empty()).unwrap_or_else(|| "rejected by user".into());
    Ok(MANAGER.reject(&api, text(&args, "request_id").trim(), &reason))
}

pub async fn terminal_read_output(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let max_chars = args.get("max_chars").and_then(Value::as_i64).unwrap_or(8000);
    Ok(MANAGER.read_output(text(&args, "session_id").trim(), max_chars))
}

/// This area's methods, by their names in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        terminal_list,
        terminal_spawn,
        terminal_kill,
        terminal_hold,
        terminal_let_go,
        terminal_busy,
        terminal_busy_many,
        terminal_resize,
        terminal_request_command,
        terminal_pending_commands,
        terminal_approve_command,
        terminal_reject_command,
        terminal_read_output,
        set_visible_terminals,
    }
}

/// The guards on what a test makes up: the card's rule, the commit guard's view of a
/// command in a repo the test made, shell labels, the memory split and the agent's output.
pub async fn probe(what: &str, body: &Value) -> Value {
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let ints = |name: &str| body[name].as_array().into_iter().flatten().filter_map(Value::as_i64).collect::<Vec<_>>();
    match what {
        "rule_label" => json!(approval::rule_label(&field("command"))),
        "risk" => json!(approval::risk(&field("command"))),
        "to_commit" => {
            let (top, files) = commit_guard::to_commit(&field("command"), Path::new(&field("cwd"))).await;
            json!([top, files])
        }
        "warn" => json!(commit_guard::warn(&field("command"), Path::new(&field("cwd")), &field("conv_id")).await),
        "messages" => json!(commit_guard::messages(&field("command"))),
        "packages" => json!(commit_guard::packages(&body["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>())),
        "shell_label" => json!(shells::shell_label(&field("shell"))),
        "budget" => {
            let n = ints("numbers");
            let at = |i: usize| n.get(i).copied().unwrap_or_default();
            json!(resource_guard::budget_mb(at(0), at(1), at(2), at(3), at(4)))
        }
        "fill" => json!(resource_guard::fill_mb(body["budget"].as_i64().unwrap_or_default(), &ints("used"))),
        "heavy" => json!(resource_guard::is_heavy(&field("command"))),
        "plain" => json!(output::plain_terminal_text(&field("text"))),
        "agent_output" => json!(output::agent_command_output(&field("text"), &field("tag"))),
        "hides_output" => json!(tools::hides_output(&field("command"))),
        "early_return_hint" => tools::early_return_hint(body["result"].clone()),
        "closes_for_team" => {
            let flag = |name: &str| body[name].as_bool().unwrap_or_default();
            json!(manager::closes_for_team(flag("asked"), flag("force"), body["background"].as_bool(), flag("children"), flag("busy"), body["quiet"].as_f64().unwrap_or_default()))
        }
        "background_alive" => {
            let procs: crate::proc::Table = body["procs"].as_array().into_iter().flatten().filter_map(|row| {
                let (pid, ppid) = (row[0].as_i64()?, row[1].as_i64()?);
                Some((pid, crate::proc::Proc { pid, ppid, ..Default::default() }))
            }).collect();
            let before: std::collections::HashSet<i64> = ints("before").into_iter().collect();
            let flag = |name: &str| body[name].as_bool().unwrap_or_default();
            // No `since_typed`: a run typed long ago (Python's rule has no start grace).
            let since_typed = body["since_typed"].as_f64().unwrap_or(f64::INFINITY);
            json!(session::background_alive_in(flag("ran_background"), flag("ps_runs_open"), &before, &procs, body["shell"].as_i64().unwrap_or_default(), since_typed))
        }
        "path_env" => {
            let base = body["base"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
            let ffmpeg = body["ffmpeg"].as_array().filter(|pair| pair.len() == 2).map(|pair| (pair[0].as_str().unwrap_or_default().to_string(), pair[1].as_str().unwrap_or_default().to_string()));
            let sep = field("sep").chars().next().unwrap_or(';');
            let env: Map<String, Value> = path_env::fresh_env(base, &field("merged"), ffmpeg, || field("browser"), sep).into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            let chunks: Vec<String> = body["chunks"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            json!({
                "env": env,
                "windows": path_env::merge_windows(&field("machine"), &field("user")),
                "posix": path_env::merge_posix(&chunks.iter().map(String::as_str).collect::<Vec<_>>(), sep),
                "login": path_env::login_value(&field("stdout")),
            })
        }
        "run_durations" => {
            let mut data = body["data"].as_object().cloned().unwrap_or_default();
            for run in body["runs"].as_array().into_iter().flatten() {
                let key = run_durations::key(run[0].as_str().unwrap_or_default(), run[1].as_str().unwrap_or_default());
                data = run_durations::recorded(data, &key, run[2].as_f64().unwrap_or_default());
            }
            let (expected, estimated) = run_durations::expected_in(&data, &run_durations::key(&field("tool"), &field("command")), body["expect_minutes"].as_f64().unwrap_or_default());
            json!({"data": data, "expected_ms": expected, "estimated": estimated})
        }
        "auto_approved" => {
            use crate::workflows::grants::{hold, Grant, IDENTITY_KEY};
            let grant = body["grant"].as_object().map(|g| {
                let of = |key: &str| g.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                hold(Grant { typed_command: of("typed_command"), run_chat: of("run_chat"), ..Default::default() })
            });
            let who = grant.as_ref().map_or_else(|| json!({ IDENTITY_KEY: field("made_up") }), |held| held.identity());
            json!(tools::auto_approved(&who, &field("chat"), &field("command")).await)
        }
        _ => json!({"error": format!("no probe {what}")}),
    }
}

/// The test-only probe route; `lib.rs` merges it under `DUCKY_TESTS_ISOLATED_APPDATA`.
pub fn routes(_api: Arc<Api>) -> Router {
    let handler = |UrlPath(what): UrlPath<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body).await) };
    Router::new().route("/__rs/terminals/{what}", post(handler))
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
