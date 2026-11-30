//! Live groups (`backend/uefn_plugins/live.py` -> `team_engine.live`): teammates editing a
//! team copy together, their data changes going peer to peer at once.
//!
//! The engine (rooms, presence, the `ducky.data` outbox, last-change-wins) ships with the
//! spaces provider plugin, Ducky Account, and stays Python in the plugin host: the panel
//! methods go there through `plugins::panel_methods::forward`. Core keeps what it owns
//! without an engine: the constants, and each method's answer when nobody can run it
//! ([`fallback`], the `_Area` defaults: no provider, or the host is away). [`rtc`] is the
//! window's half of the peer links.

pub mod rtc;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};

/// A room this PC hosts is named `h:<device>`.
pub const HOST_PREFIX: &str = "h:";
/// The room a Start without a room remembers.
pub const START: &str = "start";
/// The `ducky.data` message version.
pub const DATA_V: u64 = 3;
pub const NEEDS_ACCOUNT: &str = "Team sync needs Ducky Account";
/// `spaces.NO_PROVIDER_ERROR`.
pub const NO_PROVIDER_ERROR: &str = "Not connected: Ducky Account isn't running";

/// `team_engine.NO_ENGINE`.
pub fn no_engine() -> Value {
    json!({"ok": false, "state": "no_provider", "error": NO_PROVIDER_ERROR, "text": NEEDS_ACCOUNT})
}

/// `team_engine.LIVE_OFF`: a plugin's live status with no engine.
pub fn live_off() -> Value {
    json!({"supported": false, "on": false, "room": "", "state": "off", "peers": []})
}

/// What each live panel method answers with no engine, as `PanelApiStoreMixin` wraps the
/// `live` defaults. None: not a live method.
pub fn fallback(method: &str) -> Option<Value> {
    Some(match method {
        "plugin_live_join" | "plugin_live_leave" | "live_team_join" | "live_team_invite" | "live_team_leave"
        | "plugin_live_send" | "plugin_live_hold" | "plugin_live_set_my_state" | "plugin_live_share" => no_engine(),
        "live_overview" => json!({"teams": []}),
        "plugin_live_holds" => json!({"ok": true, "holds": []}),
        "plugin_live_shared" => json!({"ok": true, "values": {}}),
        "plugin_live_member_states" => json!({"ok": true, "states": []}),
        "plugin_live_status" => live_off(),
        _ => return None,
    })
}

/// `rtc_reply` and `rtc_event` (the live panel methods themselves are `panel_methods.rs`'s).
pub fn methods() -> HashMap<&'static str, Method> {
    rtc::methods()
}

/// Parity probe (`POST /__rs/live/{what}`): `fallback` `{method}`, or one of [`rtc::probe`]'s.
pub fn probe(what: &str, body: &Value) -> Value {
    match what {
        "fallback" => fallback(body["method"].as_str().unwrap_or_default()).unwrap_or(Value::Null),
        "constants" => json!({"HOST_PREFIX": HOST_PREFIX, "START": START, "DATA_V": DATA_V}),
        _ => rtc::probe(what, body),
    }
}

/// `POST /__rs/live/{what}`.
pub fn routes(api: Arc<Api>) -> Router {
    let run = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body)) };
    Router::new().route("/__rs/live/{what}", post(run)).with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_engines_own() {
        assert_eq!(fallback("plugin_live_status"), Some(live_off()));
        assert_eq!(fallback("live_team_join").unwrap()["state"], "no_provider");
        assert_eq!(fallback("plugin_live_holds"), Some(json!({"ok": true, "holds": []})));
        assert_eq!(fallback("plugin_cache_get"), None);
    }
}
