//! Remote access on/off and its browser sessions (`panel_remote.py`): `remote_status`,
//! `remote_set_enabled`, `remote_sign_out_all`. The sessions live in the page's server
//! (`server::remote::Auth`), read and ended through its this-PC-only `/__remote/*` paths.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::{Fields, Out};
use crate::api::project_files::panel_port;
use crate::api::settings::{load, set_fields};
use crate::api::Api;
use crate::panel_rest::remote::remote_devices_list;
use crate::panel_rest::remote_trust::key_protection;
use crate::store::pyjson::truthy;

fn server(path: &str) -> String {
    format!("http://127.0.0.1:{}{path}", panel_port(&crate::app_data_dir()))
}

/// The server's `{sessions, session_list}`; none when it can't be asked.
async fn sessions() -> Value {
    let ask = async { crate::send_secret(reqwest::Client::new().get(server("/__remote/state"))).timeout(Duration::from_secs(3)).send().await?.bytes().await };
    let body = ask.await.ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    body.unwrap_or_else(|| json!({"sessions": 0, "session_list": []}))
}

/// `kick_all_remote`: every session and viewer ended, and open overlays told.
async fn kick_all(api: &Api) {
    let post = crate::send_secret(reqwest::Client::new().post(server("/__remote/sign_out_all"))).timeout(Duration::from_secs(3)).send();
    let _ = post.await;
    api.push.publish([json!({"type": "remote_gone"})]);
}

pub(super) async fn remote_status(api: Arc<Api>, _args: Fields) -> Out {
    let enabled = load(&api).await.is_ok_and(|s| truthy(s.get("remote_access")));
    let state = sessions().await;
    let devices = remote_devices_list(api.clone(), Fields::new()).await?;
    Ok(json!({
        "ok": true,
        "enabled": enabled,
        // Remote Ducky connects peer to peer: nothing to start, so on is ready.
        "running": enabled,
        "error": "",
        "site_update_pending": false,
        "sessions": state["sessions"].as_u64().unwrap_or(0),
        "session_list": state.get("session_list").cloned().unwrap_or(json!([])),
        "devices": devices["devices"],
        "key_protection": key_protection(),
    }))
}

pub(super) async fn remote_set_enabled(api: Arc<Api>, args: Fields) -> Out {
    let on = args.get("enabled").is_some_and(truthy);
    set_fields(&api, vec![("remote_access", json!(on))]).await?;
    if !on {
        kick_all(&api).await;
    }
    crate::panel_rest::presence::publish_device_presence(&api, Some(on)).await;
    remote_status(api, Fields::new()).await
}

pub(super) async fn remote_sign_out_all(api: Arc<Api>, _args: Fields) -> Out {
    kick_all(&api).await;
    remote_status(api, Fields::new()).await
}

/// `rtc_signal(session_id, payload)`: the window's SDP/ICE to a Remote View viewer, over
/// its `/__window_stream`, which the page's server holds. True when it was sent.
pub(super) async fn rtc_signal(_api: Arc<Api>, args: Fields) -> Out {
    let body = json!({"session_id": super::text(&args, "session_id"), "payload": args.get("payload").cloned().unwrap_or(Value::Null)});
    let post = crate::send_secret(reqwest::Client::new().post(server("/__remote/rtc_signal"))).body(body.to_string()).timeout(Duration::from_secs(3)).send();
    let said = async { post.await?.bytes().await };
    let sent = said.await.ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).is_some_and(|v| v["ok"] == true);
    Ok(json!(sent))
}
