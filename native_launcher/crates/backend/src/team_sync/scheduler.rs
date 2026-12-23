//! Team sync's background rounds, core's side (`uefn_plugins/sync_scheduler.py`, which
//! forwards to `team_engine.sync_scheduler`): `run_round`, `wake`, `space_active`,
//! `flush` and `start`, with the answers core gives while no engine is here.
//!
//! ponytail: the rounds themselves (pull, push, the poll loop and its timing) are the
//! spaces provider's engine (Ducky Account), a Store plugin backend: it runs in the
//! shared sidecar, which asks for it as it starts and on a sign-in
//! (`plugin_host/team_sync.py`; `team_engine.engine_arrived` starts it once the provider
//! registers), and `plugins::close` sends what still waits before the hosts stop
//! (the `team_sync_flush` op). Here every call answers the engine-less default, as
//! Python does without a provider; a sidecar op that runs an engine function is the
//! upgrade path once a Rust caller needs the real round.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

use crate::plugins::team;
use crate::store::pyjson::truthy;

pub const NO_PROVIDER_ERROR: &str = "Not connected: Ducky Account isn't running";
pub const NEEDS_ACCOUNT: &str = "Team sync needs Ducky Account";
/// States a round retries slowly (the engine's own value, kept in core).
pub const SLOW_STATES: [&str; 2] = ["lost", "reset"];
/// How often an idle space is polled.
pub const IDLE_EVERY_S: f64 = 15.0 * 60.0;

/// The app asked for the scheduler (`_WANTED["start"]`).
static WANTED: AtomicBool = AtomicBool::new(false);

/// `team_engine.NO_ENGINE`: what every engine call answers without Ducky Account.
pub fn no_engine() -> Value {
    json!({"ok": false, "state": "no_provider", "error": NO_PROVIDER_ERROR, "text": NEEDS_ACCOUNT})
}

/// `run_round(account, space, *, force, pull=(), push_only=False)`.
pub fn run_round(_account: &str, _space: &str, _force: bool, _pull: &[String], _push_only: bool) -> Value {
    let mut out = no_engine();
    out["changed"] = json!([]);
    out
}

/// `wake(account, space, plugin=None)`: the next round of that space now.
pub fn wake(_account: &str, _space: &str, _plugin: Option<&str>) {}

/// `space_active(account, space)`: a teammate is working in it (faster polls).
pub fn space_active(_account: &str, _space: &str) -> bool {
    false
}

/// `flush(timeout=...)`: send what waits before the app closes; how many went.
pub fn flush(_timeout_s: f64) -> i64 {
    0
}

/// `start()`: the app wants the scheduler; it runs once the engine is here.
pub fn start() -> bool {
    WANTED.store(true, Ordering::SeqCst);
    false
}

/// Whether [`start`] was asked for.
pub fn wanted() -> bool {
    WANTED.load(Ordering::SeqCst)
}

/// For the parity tests (`/__rs/team_sync/scheduler/{function}`).
pub fn probe(function: &str, body: &Value) -> Value {
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_string();
    let answer = match function {
        "run_round" => {
            let pull: Vec<String> = body["pull"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).collect();
            Ok(run_round(&text("account"), &text("space"), truthy(&body["force"]), &pull, truthy(&body["push_only"])))
        }
        "wake" => {
            wake(&text("account"), &text("space"), body["plugin"].as_str());
            Ok(Value::Null)
        }
        "space_active" => Ok(json!(space_active(&text("account"), &text("space")))),
        "flush" => Ok(json!(flush(body["timeout"].as_f64().unwrap_or(0.0)))),
        "start" => Ok(json!(start())),
        "synced_event" => Ok(team::synced_event(&body["out"])),
        "clamp_team_settings" => {
            let (delay, poll) = team::clamp_team_settings(&body["delay"], &body["poll"]);
            Ok(json!([delay, poll]))
        }
        "constants" => Ok(json!({"SLOW_STATES": SLOW_STATES, "IDLE_EVERY_S": IDLE_EVERY_S})),
        _ => Err(format!("unknown function: {function}")),
    };
    match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_an_engine_every_call_answers_its_default() {
        let out = run_round("a", "s", true, &[], false);
        assert_eq!(out["state"], "no_provider");
        assert_eq!(out["changed"], json!([]));
        assert_eq!(out["text"], NEEDS_ACCOUNT);
        assert!(!space_active("a", "s"));
        assert_eq!(flush(5.0), 0);
        assert!(!start() && wanted());
    }
}
