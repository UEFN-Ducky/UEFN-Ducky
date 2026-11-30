//! WebRTC for the spaces provider (`backend/uefn_plugins/rtc.py`): the app's main window
//! holds the peer connections; the provider's asks reach it as `rtc_cmd` pushes, and the
//! window's answers and news come back as `rtc_reply` / `rtc_event`.
//!
//! The provider and its `rtc.Bridge` (the waiters for each ask, the callbacks) live in the
//! plugin host, so the asks (`open`, `accept`, `finish`, `send`, `close`) and their pushes
//! stay there. This is the window's half: each answer or news item is checked as
//! `Bridge.event` checks it and goes to every host (`panel_method` `rtc_reply` /
//! `rtc_event`); only the provider's host has a waiter or a callback for it.
//!
//! ponytail: sent to every host, not just the provider's: Rust doesn't know which host runs
//! it. A few hosts at most, 64 KB per message; ask the shared host first if hosts multiply.

use std::collections::HashMap;
use std::sync::Arc;

use base64::alphabet::STANDARD;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::plugins::{pool, PANEL_LIMIT};
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

/// `live`: ordered, reliable. `live-fast`: unordered, no retransmits (pointers).
pub const CHANNELS: [&str; 2] = ["live", "live-fast"];
pub const MAX_SEND_BYTES: usize = 64 * 1024;
pub const STATES: [&str; 6] = ["new", "connecting", "connected", "disconnected", "failed", "closed"];

/// Python's `b64decode(validate=True)`: the standard alphabet, padding required, stray
/// low bits in the last character accepted.
const B64: GeneralPurpose = GeneralPurpose::new(&STANDARD, GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true));

/// `str(value or "")`.
fn text(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// `_PEER_RE` (`^[A-Za-z0-9:._-]{1,160}$`; `$` also matches before one final newline).
pub fn valid_peer(peer: &str) -> bool {
    let body = peer.strip_suffix('\n').unwrap_or(peer);
    (1..=160).contains(&body.len()) && body.bytes().all(|b| b.is_ascii_alphanumeric() || b":._-".contains(&b))
}

/// What one `rtc_event` hands the provider (`Bridge.event`): `{"message": [peer, channel,
/// base64]}` or `{"state": [peer, state]}`; None when the Bridge drops it.
pub fn event(peer: &Value, kind: &Value, payload: &Value) -> Option<Value> {
    let peer = text(peer);
    if !valid_peer(&peer) {
        return None;
    }
    let empty = Map::new();
    let body = payload.as_object().unwrap_or(&empty);
    let field = |key: &str| body.get(key).map(text).unwrap_or_default();
    match text(kind).as_str() {
        "message" => {
            let channel = field("channel");
            let data = B64.decode(field("data")).ok()?;
            (CHANNELS.contains(&channel.as_str()) && data.len() <= MAX_SEND_BYTES)
                .then(|| json!({"message": [peer, channel, B64.encode(data)]}))
        }
        "state" => {
            let state = field("state");
            STATES.contains(&state.as_str()).then(|| json!({"state": [peer, state]}))
        }
        _ => None,
    }
}

/// Every host's answer to one `panel_method` call (none when the hosts aren't running).
async fn to_hosts(method: &str, args: Value) -> Vec<Value> {
    let Some(pool) = pool() else { return Vec::new() };
    let fields = json!({"method": method, "args": args});
    pool.broadcast("panel_method", fields, PANEL_LIMIT).await.into_iter().filter_map(Result::ok).collect()
}

/// The window's answer to an ask: true when a host was waiting for it.
pub async fn rtc_reply(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let rid = args.get("request_id").map(text).unwrap_or_default();
    if rid.is_empty() {
        return Ok(false.into());
    }
    let result = args.get("result").cloned().unwrap_or(Value::Null);
    let answers = to_hosts("rtc_reply", json!({"request_id": rid, "result": result})).await;
    Ok(answers.iter().any(|a| *a == Value::Bool(true)).into())
}

/// A message or a state change from the window, for the provider.
pub async fn rtc_event(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let get = |key: &str| args.get(key).cloned().unwrap_or(Value::Null);
    let (peer, kind, payload) = (get("peer"), get("kind"), get("payload"));
    if event(&peer, &kind, &payload).is_some() {
        to_hosts("rtc_event", json!({"peer": text(&peer), "kind": text(&kind), "payload": payload})).await;
    }
    Ok(Value::Null)
}

/// Both are this PC's window's alone (`OFF_PC_DENY`): nothing outside it answers for the
/// links or feeds them messages.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        ("rtc_reply", Method { run: |api, args| Box::pin(rtc_reply(api, args)), reach: Reach::ThisPc }),
        ("rtc_event", Method { run: |api, args| Box::pin(rtc_event(api, args)), reach: Reach::ThisPc }),
    ])
}

/// Parity probe (`POST /__rs/live/rtc_event`): what [`event`] hands the provider.
pub fn probe(what: &str, body: &Value) -> Value {
    match what {
        "rtc_event" => event(&body["peer"], &body["kind"], &body["payload"]).unwrap_or(Value::Null),
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_channels_and_sizes_are_checked_as_the_bridge_does() {
        assert!(valid_peer("dev-1:a.b_c") && valid_peer("a\n") && !valid_peer("") && !valid_peer("a b"));
        assert!(!valid_peer(&"x".repeat(161)));
        let msg = |channel: &str, data: &str| event(&json!("p"), &json!("message"), &json!({"channel": channel, "data": data}));
        assert_eq!(msg("live", "aGk="), Some(json!({"message": ["p", "live", "aGk="]})));
        assert_eq!(msg("live", "aGl="), Some(json!({"message": ["p", "live", "aGk="]}))); // stray bits
        assert_eq!(msg("other", "aGk="), None);
        assert_eq!(msg("live", "aGk"), None); // no padding
        assert_eq!(msg("live", &B64.encode(vec![0u8; MAX_SEND_BYTES + 1])), None);
        assert_eq!(event(&json!("p"), &json!("state"), &json!({"state": "connected"})), Some(json!({"state": ["p", "connected"]})));
        assert_eq!(event(&json!("p"), &json!("state"), &json!({"state": "gone"})), None);
    }
}
