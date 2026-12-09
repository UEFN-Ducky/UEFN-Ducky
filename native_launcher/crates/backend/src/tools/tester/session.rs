//! Live UEFN play helpers (`backend/tools/tester/session_play.py`): Epic's session tools
//! first, the listener second.

use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::live::{call_epic_tool, tester_uefn_status};
use crate::bridge::listener::{listener, REQUEST_TIMEOUT_S};
use crate::store::pyjson::{int, pystr, truthy};

/// The start tools live in the toolset that has this one, found live.
const STATUS: &str = "GetSessionStatus";
const WAIT_CAP_S: f64 = 120.0;

async fn send(who: &Value, command: &str, params: Value) -> Result<Value, String> {
    listener().send_as(who, command, &params, REQUEST_TIMEOUT_S).await.map_err(|e| e.message().to_string())
}

/// `{**a, **b}`: `b`'s keys over `a`'s, new ones at the end.
fn merged(mut a: Map<String, Value>, b: &Value) -> Map<String, Value> {
    for (key, value) in b.as_object().into_iter().flatten() {
        a.insert(key.clone(), value.clone());
    }
    a
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `start_game`: Epic StartGame (then StartSession); the listener's play_in_editor degrades.
pub async fn start_game(who: &Value) -> Value {
    if tester_uefn_status().await["epic_mcp_online"] == true {
        for tool in ["StartGame", "StartSession"] {
            if let Ok(raw) = call_epic_tool(tool, json!({}), &[STATUS]).await {
                return json!({"ok": true, "playing": true, "source": "epic", "tool": tool, "raw": raw});
            }
        }
    }
    match send(who, "play_in_editor", json!({})).await {
        Ok(out) => Value::Object(merged(object(json!({"ok": true, "playing": true, "source": "listener", "degraded": true})), &out)),
        Err(exc) => json!({"ok": false, "error": exc, "playing": false}),
    }
}

/// `_as_dict`: an object, or one parsed from text; else empty.
pub fn as_dict(raw: &Value) -> Map<String, Value> {
    match raw {
        Value::Object(map) => map.clone(),
        Value::String(text) => object(serde_json::from_str(text).unwrap_or(Value::Null)),
        _ => Map::new(),
    }
}

/// `_from_epic_status`: playing / has_player / player_count from Epic's GetSessionStatus.
pub fn from_epic_status(parsed: &Map<String, Value>) -> Value {
    let on = |k: &str| parsed.get(k).is_some_and(truthy);
    let playing = on("playing") || on("isPlaying") || on("in_session") || on("sessionActive");
    let count = match parsed.get("player_count").filter(|v| !v.is_null()) {
        Some(count) => count.clone(),
        None => parsed.get("playerCount").filter(|v| truthy(v)).or_else(|| parsed.get("numPlayers")).cloned().unwrap_or(Value::Null),
    };
    let n = if truthy(&count) { int(&count) } else { 0 };
    json!({"playing": playing, "has_player": on("has_player") || on("hasPlayer") || n > 0, "player_count": n})
}

/// `session_probe`: playing and has_player, Epic's status when it is up, then the listener's.
pub async fn session_probe(who: &Value) -> Value {
    let mut out = object(json!({"ok": true, "playing": false, "has_player": false, "player_count": 0}));
    if tester_uefn_status().await["epic_mcp_online"] == true {
        match call_epic_tool(STATUS, json!({}), &[]).await {
            Ok(raw) => {
                out = merged(out, &from_epic_status(&as_dict(&json!(raw))));
                out.insert("source".into(), json!("epic"));
            }
            Err(exc) => {
                out.insert("epic_error".into(), json!(exc));
            }
        }
    }
    match send(who, "session_status", json!({})).await {
        Ok(Value::Object(local)) => {
            if !out.get("playing").is_some_and(truthy) {
                out.insert("playing".into(), json!(local.get("playing").is_some_and(truthy)));
            }
            if let Some(has) = local.get("has_player").filter(|v| !v.is_null()) {
                out.insert("has_player".into(), json!(truthy(has)));
            }
            if let Some(count) = local.get("player_count").filter(|v| !v.is_null()) {
                out.insert("player_count".into(), json!(int(count)));
            }
            out.entry("source").or_insert_with(|| json!("listener"));
        }
        Ok(_) => {}
        Err(exc) => {
            if !out.get("source").is_some_and(truthy) {
                return json!({"ok": false, "error": exc, "playing": false, "has_player": false, "player_count": 0});
            }
        }
    }
    let count = out.get("player_count").map(int).unwrap_or(0);
    let has = out.get("has_player").is_some_and(truthy) || count > 0;
    out.insert("has_player".into(), json!(has));
    Value::Object(out)
}

#[allow(clippy::manual_clamp)] // clamp passes NaN through, and from_secs_f64(NaN) panics; max/min give 1 s
fn deadline(timeout_s: f64) -> Instant {
    Instant::now() + Duration::from_secs_f64(timeout_s.clamp(1.0, WAIT_CAP_S))
}

/// `wait_for_player`: polls the session until a player is in, or the wait (1–120 s) ends.
pub async fn wait_for_player(who: &Value, timeout_s: f64, poll_s: f64) -> Value {
    let until = deadline(timeout_s);
    let pause = Duration::from_secs_f64(poll_s.max(0.2));
    let mut last = Map::new();
    while Instant::now() < until {
        let probe = session_probe(who).await;
        last = object(probe);
        if last.get("ok") != Some(&Value::Bool(false)) && last.get("has_player").is_some_and(truthy) {
            return Value::Object(merged(last, &json!({"ok": true})));
        }
        tokio::time::sleep(pause).await;
    }
    Value::Object(merged(last, &json!({"ok": false, "error": "timed out waiting for player", "has_player": false})))
}

/// `teleport_player`: the live player to a labelled teleporter or actor, else to x, y, z.
pub async fn teleport_player(who: &Value, teleporter: &str, actor_label: &str, xyz: [Value; 3]) -> Result<Value, String> {
    let label = if teleporter.is_empty() { actor_label } else { teleporter }.trim().to_string();
    let snapshot = json!({"label_filter": label, "limit": 8, "scope": "all"});
    let before = send(who, "actor_state_snapshot", snapshot.clone()).await.unwrap_or_else(|_| json!({}));
    let [x, y, z] = xyz;
    let moved = send(who, "move_player_pawn", json!({"label": label, "x": x, "y": y, "z": z})).await?;
    if !moved.is_object() || moved["ok"] == false {
        let error = if moved.is_object() { moved.get("error").cloned().unwrap_or(Value::Null) } else { json!("move_player_pawn failed") };
        return Ok(json!({"ok": false, "error": error}));
    }
    let diff = match send(who, "actor_state_snapshot", snapshot).await {
        Ok(after) => send(who, "actor_state_diff", json!({"before": before, "after": after, "epsilon": 1.0})).await.unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    };
    Ok(Value::Object(merged(merged(object(json!({"ok": true})), &moved), &json!({"diff": diff}))))
}

/// `expect_log`: waits (1–120 s) for editor-log lines matching `regex`.
pub async fn expect_log(who: &Value, regex: &str, timeout_s: f64, since_offset: i64) -> Result<Value, String> {
    let pattern = match regex.trim() {
        "" => r"\[DUCKY-TEST\]".to_string(),
        p => p.to_string(),
    };
    let until = deadline(timeout_s);
    let mut offset = since_offset;
    let mut matches: Vec<String> = Vec::new();
    let mut last_is_dict = true;
    while Instant::now() < until {
        let last = send(who, "get_editor_log", json!({"last_n": 200, "since_offset": offset, "regex": pattern})).await?;
        last_is_dict = last.is_object();
        if last_is_dict {
            if truthy(&last["offset"]) {
                offset = int(&last["offset"]);
            }
            matches = last["lines"].as_array().into_iter().flatten().map(pystr).collect();
            if !matches.is_empty() {
                let count = matches.len();
                return Ok(json!({"ok": true, "log_matches": matches, "count": count, "log_offset": offset}));
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let log_offset = if last_is_dict { offset } else { since_offset };
    Ok(json!({"ok": false, "error": "log pattern not seen", "log_matches": matches, "count": 0, "log_offset": log_offset}))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn epic_status_reads_every_spelling() {
        let parsed = super::as_dict(&json!("{\"isPlaying\": 1, \"playerCount\": 0, \"numPlayers\": \"2\"}"));
        assert_eq!(super::from_epic_status(&parsed), json!({"playing": true, "has_player": true, "player_count": 2}));
        assert_eq!(super::from_epic_status(&super::as_dict(&json!("[]"))), json!({"playing": false, "has_player": false, "player_count": 0}));
    }
}
