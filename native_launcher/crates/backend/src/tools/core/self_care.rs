//! `ducky_health` and `ducky_self_care` (`self_care_tools.py`): the window's own
//! `ducky_health_snapshot` / `ducky_self_care_run`, called in this process.
//! With no app here (a bare tool server), `tools::run` passes them through to Python.

use serde_json::{json, Map, Value};

use super::{arg_bool, arg_str, text, tool_json};
use crate::api::health;
use crate::bridge::island_host;

pub fn runs_here(name: &str) -> bool {
    !matches!(name, "ducky_health" | "ducky_self_care") || island_host::app().is_some()
}

fn shown(out: Result<Value, String>, pretty: bool) -> Value {
    text(tool_json(&out.unwrap_or_else(|error| json!({"ok": false, "error": error})), pretty))
}

/// The report as agents read it: `memory` says whose the processes are, so the rows of single
/// processes stay out (a leftover tool server is a finding).
fn without_processes(mut report: Value) -> Value {
    if let Some(out) = report.as_object_mut() {
        out.retain(|part, _| !matches!(part.as_str(), "helpers" | "other_ducky_processes"));
    }
    report
}

pub async fn ducky_health(args: Value, _identity: Value) -> Value {
    let Some(api) = island_host::app() else { return shown(Err("Ducky's window is not in this process.".into()), false) };
    let fields = Map::from_iter([("detail".to_string(), json!(arg_bool(&args, "detail")))]);
    shown(health::ducky_health_snapshot(api.clone(), fields).await.map(without_processes), arg_bool(&args, "pretty"))
}

pub async fn ducky_self_care(args: Value, _identity: Value) -> Value {
    let Some(api) = island_host::app() else { return shown(Err("Ducky's window is not in this process.".into()), false) };
    if arg_str(&args, "action").trim() == "stop_chat" {
        return shown(Err("Stopping a chat is the person's button in Settings > General > Memory. An agent stops a member with ducky_agent_stop.".into()), false);
    }
    let fields = Map::from_iter([("action".to_string(), json!(arg_str(&args, "action"))), ("target".to_string(), json!(arg_str(&args, "target")))]);
    shown(health::ducky_self_care_run(api.clone(), fields).await, arg_bool(&args, "pretty"))
}
