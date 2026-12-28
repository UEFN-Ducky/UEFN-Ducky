//! Remote access methods (`frontend/ui_web/panel_remote.py`): the devices this PC approved
//! and the answer to one waiting. Only this PC's own window reaches them (`REMOTE_DENY`).
//!
//! ponytail: `remote_status`, `remote_set_enabled` and `remote_sign_out_all` read and end
//! the remote browser sessions, which the panel's HTTP server keeps; they move with it.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::remote_trust;
use crate::api::settings::failed;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// Approved devices, devices waiting for approval, and how this PC's key is kept.
pub async fn remote_devices_list(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(failed)?;
    let devices: Vec<Value> = remote_trust::approved(store)
        .await
        .into_iter()
        .map(|(id, row)| json!({"id": id, "label": row.get("label").cloned().unwrap_or("".into()), "added": row.get("added").cloned().unwrap_or(0.into())}))
        .collect();
    Ok(json!({"ok": true, "devices": devices, "pending": remote_trust::pending_requests(), "protection": remote_trust::key_protection()}))
}

pub async fn remote_device_remove(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(failed)?;
    Ok(match remote_trust::revoke(store, &arg(&args, "viewer_id")).await {
        Ok(gone) => json!({"ok": gone}),
        Err(why) => json!({"ok": false, "error": why}),
    })
}

/// Allow or deny one waiting device (the pair modal's buttons). Why it failed is an answer,
/// not an error of the call: the window shows only an answer's words.
pub async fn remote_pair_decide(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(failed)?;
    let allow = args.get("allow").is_some_and(truthy);
    Ok(match remote_trust::decide(store, &arg(&args, "viewer_id"), allow).await {
        Ok(true) => json!({"ok": true}),
        Ok(false) => json!({"ok": false, "error": "That request expired. Ask the device to connect again."}),
        Err(why) => json!({"ok": false, "error": why}),
    })
}

/// Parity probe (`POST /__rs/remote_trust/{what}`): the mailbox's pairing calls, which
/// R2.8b routes, and `reset` between tests.
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let Ok(store) = api.repos.store().await else { return json!({"ok": false, "error": "no store"}) };
    match what {
        "pair_request" => {
            let (answer, news) = remote_trust::pair_request(store, body).await;
            if let Some((id, row)) = news {
                remote_trust::announce(api, &id, &row);
            }
            answer
        }
        "pair_status" => remote_trust::pair_status(store, body).await,
        "pc_pub" => json!(remote_trust::pc_pub_b64(store).await.unwrap_or_default()),
        // HTTP refuses these (only the window reaches them): the test calls them here.
        "remote_devices_list" | "remote_device_remove" | "remote_pair_decide" => {
            let args = body.as_object().cloned().unwrap_or_default();
            let run = match what {
                "remote_devices_list" => remote_devices_list(Arc::clone(api), args).await,
                "remote_device_remove" => remote_device_remove(Arc::clone(api), args).await,
                _ => remote_pair_decide(Arc::clone(api), args).await,
            };
            match run {
                Ok(result) => json!({"ok": true, "result": result}),
                Err(error) => json!({"ok": false, "error": error}),
            }
        }
        "reset" => {
            remote_trust::reset();
            json!({"ok": true})
        }
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}
