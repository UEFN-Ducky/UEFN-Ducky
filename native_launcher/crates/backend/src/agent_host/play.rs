//! The play-test workflow nodes (`backend/automations/play.py`): check UEFN, start/stop the
//! game, wait for a player, expect a log line. `workflows/runner/steps.rs` `uefn_step` asks
//! for them as the panel method `workflow_uefn_step` and gets a whole step back.
//!
//! Every node checks before it acts: Start game does nothing while a session already plays,
//! Stop game nothing while none does, so a workflow can run again without launching twice.
//! The live calls are `tools/tester/session.rs`'s; the runner's `until_stopped` wraps the call.
//!
//! The window nodes (`uefn.open_project`, `uefn.launch`, …) are [`super::uefn_window`]'s.
//! ponytail: `uefn.check`'s project match is against the node's own `project` (Python falls
//! back to Settings' island when it is empty).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::bridge::listener::{listener, REQUEST_TIMEOUT_S};
use crate::mcp::nested::EPIC_MCP_DEFAULT_URL;
use crate::store::pyjson::{int, pystr, truthy};
use crate::tools::tester::live::tester_uefn_status;
use crate::tools::tester::session;

pub const PLAY_TYPES: [&str; 5] = ["uefn.check", "uefn.game.start", "uefn.game.stop", "uefn.player.wait", "uefn.log.expect"];
const PLAYER_WAIT_CAP_S: f64 = 120.0;
const LOG_WAIT_CAP_S: f64 = 120.0;

type Fields = Map<String, Value>;

/// `float(value or default)`; a number written as text counts.
pub(super) fn number(value: Option<&Value>, default: f64) -> f64 {
    match value.filter(|v| truthy(v)) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => default,
    }
}

fn s(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn on(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(truthy)
}

fn session_fields(probe: &Value) -> Fields {
    let count = probe.get("player_count").filter(|v| truthy(v)).map(int).unwrap_or(0);
    json!({"playing": on(probe, "playing"), "has_player": on(probe, "has_player"), "player_count": count}).as_object().cloned().unwrap_or_default()
}

fn failed(error: String, result: Option<Fields>) -> Value {
    match result {
        Some(result) => json!({"ok": false, "error": error, "result": result}),
        None => json!({"ok": false, "error": error}),
    }
}

/// `check_uefn`: cheap probes only. Never launches, never waits.
async fn check_uefn(who: &Value, cfg: &Fields) -> Value {
    let status = tester_uefn_status().await;
    let mut out = json!({
        "running": crate::bridge::island_host::uefn_running().await,
        "listener_online": on(&status, "listener_online"), "epic_mcp_online": on(&status, "epic_mcp_online"),
        "project_match": false, "project_name": "", "playing": false, "has_player": false, "player_count": 0,
    });
    if out["listener_online"] == true {
        let selected = s(cfg.get("project"));
        let live = crate::bridge::status::fetch(selected.trim(), EPIC_MCP_DEFAULT_URL).await;
        if live["online"] == true {
            let name = s(live.get("uefn_project_name"));
            out["project_match"] = json!(on(&live, "project_match") && (!name.is_empty() || selected.trim().is_empty()));
            out["project_name"] = json!(name);
        }
    }
    if out["listener_online"] == true || out["epic_mcp_online"] == true {
        for (key, value) in session_fields(&session::session_probe(who).await) {
            out[key] = value;
        }
    }
    out["ready"] = json!(out["running"] == true && out["listener_online"] == true && out["project_match"] == true);
    json!({"ok": true, "result": out})
}

async fn start_game(who: &Value, cfg: &Fields) -> Value {
    if !on(&tester_uefn_status().await, "uefn_online") {
        return failed("UEFN is not running or its listener is offline — put Open UEFN project (or Wait for UEFN) before Start game.".into(), None);
    }
    let probe = session::session_probe(who).await;
    let mut result = if on(&probe, "playing") && cfg.get("skip_if_playing") != Some(&Value::Bool(false)) {
        let mut result = session_fields(&probe);
        result.insert("already_playing".into(), json!(true));
        result.insert("started".into(), json!(false));
        result
    } else {
        let started = session::start_game(who).await;
        if !on(&started, "ok") {
            let why = Some(s(started.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "unknown error".into());
            return failed(format!("Could not start the game: {why}"), None);
        }
        json!({"playing": true, "already_playing": false, "started": true, "source": started.get("source").cloned().unwrap_or(json!(""))})
            .as_object().cloned().unwrap_or_default()
    };
    let wait_s = number(cfg.get("wait_player"), 0.0);
    if wait_s > 0.0 {
        let waited = session::wait_for_player(who, wait_s.min(PLAYER_WAIT_CAP_S), 1.0).await;
        result.extend(session_fields(&waited));
        if !on(&waited, "ok") {
            let why = Some(s(waited.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "no player joined".into());
            return failed(why, Some(result));
        }
    }
    json!({"ok": true, "result": result})
}

async fn stop_game(who: &Value) -> Value {
    let idle = json!({"ok": true, "result": {"playing": false, "already_stopped": true, "stopped": false}});
    if !on(&tester_uefn_status().await, "uefn_online") || !on(&session::session_probe(who).await, "playing") {
        return idle;
    }
    match listener().send_as(who, "stop_pie", &json!({}), REQUEST_TIMEOUT_S).await {
        Ok(out) => {
            let mut result = json!({"playing": false, "already_stopped": false, "stopped": true}).as_object().cloned().unwrap_or_default();
            result.extend(out.as_object().cloned().unwrap_or_default());
            json!({"ok": true, "result": result})
        }
        Err(e) => failed(format!("Could not stop the game: {}", e.message()), None),
    }
}

async fn wait_player(who: &Value, cfg: &Fields) -> Value {
    let timeout = number(cfg.get("timeout"), 60.0).clamp(1.0, PLAYER_WAIT_CAP_S);
    let waited = session::wait_for_player(who, timeout, 1.0).await;
    let result = session_fields(&waited);
    if !on(&waited, "ok") {
        let why = Some(s(waited.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "no player joined".into());
        return failed(why, Some(result));
    }
    json!({"ok": true, "result": result})
}

async fn expect_log(who: &Value, cfg: &Fields, payload: &Fields) -> Value {
    let timeout = number(cfg.get("timeout"), 30.0).clamp(1.0, LOG_WAIT_CAP_S);
    let since = if cfg.get("from_start") == Some(&Value::Bool(true)) { 0 } else { payload.get("log_offset").filter(|v| truthy(v)).map(int).unwrap_or(0) };
    let regex = s(cfg.get("regex"));
    let found = session::expect_log(who, &regex, timeout, since).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    let result = json!({
        "log_matches": found.get("log_matches").cloned().filter(Value::is_array).unwrap_or(json!([])),
        "log_count": found.get("count").filter(|v| truthy(v)).map(int).unwrap_or(0),
        "log_offset": found.get("log_offset").filter(|v| truthy(v)).map(int).unwrap_or(0),
    });
    if !on(&found, "ok") {
        let why = Some(s(found.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "log pattern not seen".into());
        return failed(format!("{why}: {regex}"), result.as_object().cloned());
    }
    json!({"ok": true, "result": result})
}

/// Whether `workflow_uefn_step` answers this node type (for the tests).
#[cfg(test)]
pub fn answers(ntype: &str) -> bool {
    PLAY_TYPES.contains(&ntype) || super::uefn_window::TYPES.contains(&ntype)
}

/// `workflow_uefn_step({type, config, payload})`: one play node's whole step, or one
/// window node's result.
pub async fn workflow_uefn_step(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let ntype = s(args.get("type"));
    let cfg = args.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    let payload = args.get("payload").and_then(Value::as_object).cloned().unwrap_or_default();
    let who = args.get("identity").cloned().unwrap_or(Value::Null);
    Ok(match ntype.as_str() {
        "uefn.check" => check_uefn(&who, &cfg).await,
        "uefn.game.start" => start_game(&who, &cfg).await,
        "uefn.game.stop" => stop_game(&who).await,
        "uefn.player.wait" => wait_player(&who, &cfg).await,
        "uefn.log.expect" => expect_log(&who, &cfg, &payload).await,
        window if super::uefn_window::TYPES.contains(&window) => super::uefn_window::step(&super::uefn_window::Live(api), window, &cfg).await,
        other => return Err(format!("{}: workflow_uefn_step {other}", crate::workflows::services::NOT_HERE)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_like_python_float() {
        assert_eq!(number(Some(&json!("5")), 0.0), 5.0);
        assert_eq!(number(Some(&json!(0)), 30.0), 30.0);
        assert_eq!(number(None, 60.0), 60.0);
        assert_eq!(session_fields(&json!({"playing": 1, "player_count": "2"}))["player_count"], 2);
    }

    #[test]
    fn every_uefn_node_type_is_answered_and_nothing_else() {
        for ntype in PLAY_TYPES.iter().chain(super::super::uefn_window::TYPES.iter()) {
            assert!(answers(ntype), "{ntype}");
        }
        assert!(!answers("uefn.import"));
    }

    #[tokio::test]
    async fn an_unknown_type_is_still_not_here() {
        let dir = std::env::temp_dir().join(format!("uefn-step-unknown-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let args = json!({"type": "uefn.unknown"}).as_object().cloned().unwrap();
        let said = workflow_uefn_step(api, args).await.unwrap_err();
        assert!(said.starts_with(crate::workflows::services::NOT_HERE), "{said}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
