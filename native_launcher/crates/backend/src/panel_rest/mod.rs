//! The panel methods R2 had left (`frontend/ui_web/panel_api*.py`, `remote_link/`, `lag/`),
//! and the Verse editor's test routes.

pub mod editor_tools;
pub mod mailbox;
pub mod move_pc;
pub mod os;
pub mod panel;
pub mod presence;
pub mod remote;
pub mod remote_trust;
pub mod ui_rpc;
pub mod workspace;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::Value;

use crate::api::{Api, Method, Reach};
use crate::verse_editor::{agent_sync, revert};

/// This area's panel methods.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($module:ident :: $name:ident => $reach:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($module::$name(api, args)), reach: Reach::$reach }),)*])
        };
    }
    table! {
        remote::remote_devices_list => Window,
        remote::remote_device_remove => Window,
        remote::remote_pair_decide => Window,
        workspace::get_workspace_dock => Anyone,
        workspace::save_workspace_dock => Anyone,
        workspace::get_header_visibility => Anyone,
        workspace::save_header_visibility => Anyone,
        workspace::get_editor_workspace => Anyone,
        workspace::save_editor_workspace => Anyone,
        workspace::report_editor_state => Anyone,
        // The plugin host's question, over loopback: a tab's cursor never leaves this PC.
        workspace::get_editor_state => ThisPc,
        workspace::remote_deny_methods => Anyone,
        panel::ui_rpc_respond => Anyone,
        panel::ui_rpc_pending_questions => Anyone,
        panel::ui_rpc_ack => Anyone,
        panel::ui_rpc_claim => Anyone,
        panel::ui_rpc_active => Anyone,
        panel::report_ui_perf => Anyone,
        os::open_external_url => Anyone,
        os::open_path_in_explorer => Anyone,
        os::copy_text => Window,
        os::consume_pending_open_files => Anyone,
        os::consume_pending_deep_links => Anyone,
        os::report_open_tabs => Anyone,
        os::get_restore_tabs => Anyone,
        os::import_sound_file => ThisPc,
        // Exports every key and chat to a path the caller picks: this PC's pages only.
        move_pc::move_to_linux => ThisPc,
    }
}

/// Parity test routes: `POST /__rs/agent_sync/{what}` (`agent_sync::probe`) and
/// `POST /__rs/remote_trust/{what}` (`remote::probe`), `POST /__rs/ui_rpc/{what}`
/// (`panel::probe`), `POST /__rs/presence/{what}`, `POST /__rs/mailbox/{what}` and
/// `POST /__rs/os/{what}`, `POST /__rs/move_pc/{what}`, `POST /__rs/verse_revert/{what}` and
/// `POST /__rs/editor_tools/{what}`.
/// ponytail: `verse_editor` has no slot in `lib.rs`'s area list, so its route rides here.
pub fn routes(api: Arc<Api>) -> Router {
    let sync = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(agent_sync::probe(&api, &what, &body).await) };
    let trust = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(remote::probe(&api, &what, &body).await) };
    let rpc = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(panel::probe(&api, &what, &body).await) };
    let beat = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(presence::probe(&api, &what, &body).await) };
    let mail = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(mailbox::probe(&api, &what, &body).await) };
    let host = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(os::probe(&api, &what, &body).await) };
    let carry = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(move_pc::probe(&api, &what, &body).await) };
    let undo = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(revert::probe(&api, &what, &body).await) };
    let editor = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(editor_tools::probe(&what, &body)) };
    Router::new()
        .route("/__rs/editor_tools/{what}", post(editor))
        .route("/__rs/verse_revert/{what}", post(undo))
        .route("/__rs/move_pc/{what}", post(carry))
        .route("/__rs/agent_sync/{what}", post(sync))
        .route("/__rs/presence/{what}", post(beat))
        .route("/__rs/mailbox/{what}", post(mail))
        .route("/__rs/os/{what}", post(host))
        .route("/__rs/remote_trust/{what}", post(trust))
        .route("/__rs/ui_rpc/{what}", post(rpc))
        .with_state(api)
}
