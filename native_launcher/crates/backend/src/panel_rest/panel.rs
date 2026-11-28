//! `PanelApi`'s own methods (`frontend/ui_web/panel_api.py`): the windows' side of the
//! UI request broker ([`super::ui_rpc`]) and the UI's perf samples.
//!
//! ponytail: `notify_activity` (a desktop alert), the crash-reload tabs and the listener
//! status stay with Python until the alerts, the window and the bridge's status fetch
//! move; see the R2.8 notes.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::ui_rpc;
use crate::api::Api;
use crate::store::pyjson::{float, pystr, truthy};

type Fields = Map<String, Value>;

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// A window answers a `ui_rpc_request`; the other windows close it (`ui_rpc_settled`), so
/// an answer there can't land after this one.
pub async fn ui_rpc_respond(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let rid = arg(&args, "request_id");
    let payload = args.get("payload").filter(|p| truthy(p)).cloned().unwrap_or_else(|| json!({}));
    let answered = ui_rpc::respond(&api, &rid, &payload, "").await?;
    if answered {
        api.publish(vec![json!({"type": "ui_rpc_settled", "request_id": rid})]);
    }
    Ok(answered.into())
}

/// The questions still open, after a window reloads (never a made-up answer).
pub async fn ui_rpc_pending_questions(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    ui_rpc::pending_questions(&api).await
}

/// The window the request was for took it (Show me, a tour); it answers when done.
pub async fn ui_rpc_ack(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(ui_rpc::ack(&arg(&args, "request_id")).await.into())
}

/// A request sent to every window: true for the first window to claim it.
pub async fn ui_rpc_claim(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(ui_rpc::claim(&arg(&args, "request_id")).await.into())
}

/// This window is the one the person is using, or it is closing.
pub async fn ui_rpc_active(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let active = args.get("active").is_none_or(truthy);
    ui_rpc::mark_active(&arg(&args, "client_id"), active).await;
    Ok(true.into())
}

/// Long tasks and frame stalls from the page's perf monitor, kept when notable.
/// ponytail: Python adds the PC's load at a freeze (`busy_pc.freeze_meta`) and marks the
/// `ui_drawn` boot stage; those samplers live with Python and the launcher for now.
pub async fn report_ui_perf(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let entries = match args.get("entries") {
        Some(Value::Array(entries)) => entries,
        // `for entry in entries or []`: text and objects hold no entry; a number raises.
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => return Ok(false.into()),
        Some(Value::Bool(true)) => return Ok(false.into()),
        _ => return Ok(true.into()),
    };
    for entry in entries.iter().filter_map(Value::as_object) {
        let kind = entry.get("kind").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "ui_stall".into());
        let name = entry.get("name").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| kind.clone());
        let Some(duration_ms) = float(entry.get("duration_ms").unwrap_or(&Value::Null)) else { return Ok(false.into()) };
        let meta: Map<String, Value> =
            entry.iter().filter(|(k, v)| !["kind", "name", "duration_ms"].contains(&k.as_str()) && !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
        crate::perf::trace(&kind, &name, duration_ms, meta.into());
    }
    Ok(true.into())
}

/// Parity probe (`POST /__rs/ui_rpc/{what}`): the tool side of the broker, which the
/// `/__panel_rpc` endpoint calls.
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let rid = body["request_id"].as_str().unwrap_or_default();
    let conv = body["conv_id"].as_str().unwrap_or_default();
    let timeout = Duration::from_secs_f64(body["timeout"].as_f64().unwrap_or(0.0));
    let out = match what {
        "submit" => {
            let params = body["params"].as_object().cloned().unwrap_or_default();
            ui_rpc::submit(api, body["method"].as_str().unwrap_or_default(), &params).await.map(|(rid, event)| json!({"request_id": rid, "event": event}))
        }
        "wait" => Ok(ui_rpc::wait(rid, timeout).await.unwrap_or(Value::Null)),
        "wait_ack" => Ok(ui_rpc::wait_ack(rid, timeout).await.into()),
        "window_for" => Ok(ui_rpc::window_for(body["method"].as_str().unwrap_or_default()).await.into()),
        "respond" => ui_rpc::respond(api, rid, &body["payload"], body["free_text"].as_str().unwrap_or_default()).await.map(Value::from),
        "cancel" => {
            ui_rpc::cancel(rid).await;
            Ok(Value::Null)
        }
        "drop_for_conv" => ui_rpc::drop_for_conv(api, conv).await.map(Value::from),
        "has_pending_for_conv" => ui_rpc::has_pending_for_conv(api, conv).await.map(Value::from),
        "pending_question" => ui_rpc::pending_question(api, conv).await.map(|q| q.unwrap_or(Value::Null)),
        "question_gate" => ui_rpc::question_gate(api, conv, timeout).await.map(Value::from),
        "reset" => {
            ui_rpc::reset().await;
            Ok(Value::Null)
        }
        _ => Err(format!("unknown probe {what}")),
    };
    match out {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}
