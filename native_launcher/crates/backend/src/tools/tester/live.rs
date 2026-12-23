//! The live Tester device graph (`backend/testing/live_graph.py`): Epic's UEFN MCP first,
//! the listener second, the project's Verse files last. Health comes from the same cheap
//! probes as the header's Connections menu, never from a slow snapshot.

use serde_json::{json, Map, Value};

use super::device_sim::{device_graph_audit, scan_verse_devices_from_files};
use crate::bridge::listener::{listener, BridgeError};
use crate::mcp::epic;
use crate::mcp::nested::{pool, EPIC_MCP_SERVER_ID};
use crate::store::pyjson::{pystr, truthy};

const LISTENER_SNAPSHOT_TIMEOUT_S: f64 = 12.0;
const EPIC_CALL_TIMEOUT_S: f64 = 8.0;
/// One Epic execute_python call (its toolset found live). It answers the script's last
/// expression; print only reaches the Output Log, so the JSON is the last line's value.
const EPIC_CENSUS_SCRIPT: &str = r#"
import json
import unreal
actor_sub = unreal.get_editor_subsystem(unreal.EditorActorSubsystem)
nodes = []
for actor in list(actor_sub.get_all_level_actors() or []):
    try:
        cls = actor.get_class().get_name() if actor.get_class() else ""
    except Exception:
        continue
    cl = (cls or "").lower()
    if "device" not in cl and "versedevice" not in cl:
        continue
    path = str(actor.get_path_name())
    try:
        label = str(actor.get_actor_label())
    except Exception:
        label = path.rsplit(".", 1)[-1]
    kind = "verse_script" if "versedevice" in cl else "creative_device"
    nodes.append({"id": path, "label": label, "class": cls, "kind": kind, "path": path, "placed": True})
    if len(nodes) >= 100:
        break
json.dumps({"nodes": nodes, "edges": [], "count": len(nodes), "source": "epic"})
"#;

/// `tester_uefn_status`: Epic's probe (which editor holds the port) and the listener's health
/// GET, nothing heavier.
pub async fn tester_uefn_status() -> Value {
    let found = epic::probe(None, epic::PROBE_CACHE_S).await;
    let epic = found["epic_mcp_online"] == true;
    let health = listener().health(0.5).await;
    let online = health.is_some_and(|h| h["status"] == "ok");
    let said = |key: &str| found[key].as_str().unwrap_or_default().to_string();
    json!({"epic_mcp_online": epic, "listener_online": online, "uefn_online": epic || online, "epic_mcp_url": said("epic_mcp_url"), "epic_mcp_reason": said("epic_mcp_reason")})
}

/// `_call_epic_tool`: one tool through Epic's `call_tool`; the pool finds the live toolset that
/// has `tool` and `with` ([`crate::mcp::epic_catalog::fill_toolset`]).
pub async fn call_epic_tool(tool: &str, arguments: Value, with: &[&str]) -> Result<String, String> {
    let args = json!({"tool_name": tool, "ducky_with": with, "arguments": arguments});
    // Where UEFN's MCP is now; never Unreal Editor or another program on its port.
    let url = epic::uefn_target(false).await.ok_or("UEFN MCP is offline")?;
    pool().call_tool(EPIC_MCP_SERVER_ID, &url, "call_tool", &args, true, Some(EPIC_CALL_TIMEOUT_S)).await
}

/// `json.loads` of a whole text, else of its outermost `{…}`. Only a parse failure tries
/// the braces (a text that parses to a non-object is no snapshot).
fn parse_loose(text: &str) -> Option<Value> {
    let text = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    let (start, end) = (text.find('{')?, text.rfind('}')?);
    if end <= start {
        return None;
    }
    serde_json::from_str(&text[start..=end]).ok()
}

/// `_coerce_snapshot`: a snapshot object from a listener or Epic answer, or None.
pub fn coerce_snapshot(raw: &Value, source: &str) -> Option<Value> {
    let parsed;
    let mut raw = match raw {
        Value::Null => return None,
        Value::String(text) => {
            parsed = parse_loose(text)?;
            &parsed
        }
        other => other,
    };
    let map = raw.as_object()?;
    match map.get("returnValue") {
        Some(Value::String(text)) => return coerce_snapshot(&json!(text), source),
        Some(inner @ Value::Object(_)) => raw = inner,
        _ => {}
    }
    if let Some(nested) = raw.get("result").filter(|n| n.get("nodes").is_some() && n.is_object()) {
        raw = nested;
    }
    let count = raw.get("nodes")?.as_array()?.len();
    let mut out: Map<String, Value> = raw.as_object()?.clone();
    out.entry("edges").or_insert_with(|| json!([]));
    out.insert("count".into(), json!(count));
    let named = out.get("source").filter(|s| truthy(s)).map(pystr).unwrap_or_else(|| source.to_string());
    out.insert("source".into(), json!(named));
    Some(Value::Object(out))
}

/// `try_epic_snapshot`: the Epic census.
pub async fn try_epic_snapshot() -> Result<Option<Value>, String> {
    let text = call_epic_tool("execute_python", json!({"script": {"content": EPIC_CENSUS_SCRIPT, "language": "Python"}}), &[]).await?;
    Ok(coerce_snapshot(&json!(text), "epic"))
}

fn listener_snap(raw: &Value) -> Option<Value> {
    if raw.is_object() { coerce_snapshot(raw, "listener") } else { None }
}

/// `try_listener_snapshot`: the listener's graph; on a timeout, the device list alone.
pub async fn try_listener_snapshot(who: &Value, kwargs: &Map<String, Value>) -> Result<Option<Value>, String> {
    let mut params = json!({"limit": 100, "include_editables": true, "include_events": true});
    for (key, value) in kwargs {
        params[key] = value.clone();
    }
    match listener().send_as(who, "device_graph_snapshot", &params, LISTENER_SNAPSHOT_TIMEOUT_S).await {
        Ok(raw) => Ok(listener_snap(&raw)),
        Err(BridgeError::Timeout(message)) => {
            if !(truthy(&params["include_editables"]) || truthy(&params["include_events"])) {
                return Err(message);
            }
            params["include_editables"] = json!(false);
            params["include_events"] = json!(false);
            let raw = listener().send_as(who, "device_graph_snapshot", &params, LISTENER_SNAPSHOT_TIMEOUT_S).await.map_err(|e| e.message().to_string())?;
            Ok(listener_snap(&raw).map(|mut snap| {
                snap["partial"] = json!(true);
                snap["note"] = json!("The full read timed out, so this is the device list without wiring. Narrow it with label_filter or class_filter for edges.");
                snap
            }))
        }
        Err(other) => Err(other.message().to_string()),
    }
}

/// `snapshot_live`: (snapshot, live source, error). Epic first, listener second.
pub async fn snapshot_live(who: &Value, kwargs: &Map<String, Value>) -> (Option<Value>, Option<&'static str>, Option<String>) {
    let status = tester_uefn_status().await;
    let mut err: Option<String> = None;
    let then = |err: &Option<String>, more: String| Some(match err { Some(e) if !e.is_empty() => format!("{e}; {more}"), _ => more });
    if status["epic_mcp_online"] == true {
        match try_epic_snapshot().await {
            Ok(Some(snap)) if truthy(&snap["nodes"]) => return (Some(snap), Some("epic"), None),
            Ok(_) => err = Some("UEFN MCP census returned no devices".into()),
            Err(exc) => err = Some(format!("UEFN MCP snapshot failed: {exc}")),
        }
    }
    if status["listener_online"] == true {
        match try_listener_snapshot(who, kwargs).await {
            Ok(Some(snap)) => return (Some(snap), Some("listener"), err),
            Ok(None) => err = then(&err, "listener snapshot empty".into()),
            Err(exc) => err = then(&err, format!("listener snapshot failed: {exc}")),
        }
    } else if status["epic_mcp_online"] != true && err.as_deref().is_none_or(str::is_empty) {
        err = Some("UEFN offline".into());
    }
    (None, None, err)
}

/// `list_tester_devices`: the Tester dock's device outliner.
pub async fn list_tester_devices(who: &Value, project_root: &str, kwargs: &Map<String, Value>) -> Value {
    let status = tester_uefn_status().await;
    let (live, live_source, err) = snapshot_live(who, kwargs).await;
    let workspace = if project_root.is_empty() { json!({"nodes": [], "edges": [], "count": 0, "source": "workspace"}) } else { scan_verse_devices_from_files(project_root) };
    let audit = live.as_ref().filter(|l| truthy(l)).map(device_graph_audit);
    json!({
        "ok": true, "uefn_online": status["uefn_online"], "epic_mcp_online": status["epic_mcp_online"], "listener_online": status["listener_online"],
        "live_source": live_source, "live": live, "workspace": workspace, "audit": audit, "error": err,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn printed_json_inside_text_is_a_snapshot() {
        let raw = json!({"returnValue": "log line {\"nodes\": [1, 2], \"source\": \"\"} tail"});
        assert_eq!(super::coerce_snapshot(&raw, "epic"), Some(json!({"nodes": [1, 2], "source": "epic", "edges": [], "count": 2})));
        assert_eq!(super::coerce_snapshot(&json!("[1]"), "x"), None);
        assert_eq!(super::coerce_snapshot(&json!({"result": {"nodes": []}}), "x").unwrap()["count"], 0);
    }
}
