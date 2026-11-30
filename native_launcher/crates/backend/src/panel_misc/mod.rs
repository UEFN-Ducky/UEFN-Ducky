//! Panel methods and background work the gap audit found with no Rust port (R7-G2):
//! the Changes drawer ([`changesets`]), the UEFN watch ([`uefn_watch`]), Settings → Videos
//! with the ffmpeg install ([`video`]), the swarm builder card ([`swarm`]) and a terminal's
//! paced WebSocket ([`pacer`], [`ws`]).

pub mod changesets;
pub mod pacer;
pub mod swarm;
pub mod uefn_watch;
pub mod video;
pub mod ws;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::Value;

use crate::api::{Api, Method, Reach};

/// This area's panel methods.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($module:ident :: $name:ident => $reach:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($module::$name(api, args)), reach: Reach::$reach }),)*])
        };
    }
    table! {
        changesets::list_changesets => Anyone,
        changesets::get_changeset => Anyone,
        changesets::get_changeset_entry_contents => Anyone,
        changesets::revert_changeset_entry => Anyone,
        changesets::revert_changeset => Anyone,
        changesets::archive_changesets => Anyone,
        changesets::delete_changeset_entries => Anyone,
        changesets::clear_changesets => Anyone,
        video::stage_video_attachment => Anyone,
        video::get_video_settings => Anyone,
        video::set_video_settings => Anyone,
        video::get_ffmpeg_status => Anyone,
        video::install_ffmpeg => Anyone,
        video::remove_ffmpeg => Anyone,
        swarm::swarm_preview => Anyone,
        swarm::swarm_suggest => Anyone,
    }
}

/// Parity test routes: `POST /__rs/uefn_watch/{what}` ([`uefn_watch::probe`]),
/// `POST /__rs/pacer` ([`pacer::probe`]) and `POST /__rs/terminal_ws/{what}` ([`ws::probe`]).
pub fn routes(_api: Arc<Api>) -> Router {
    let watch = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(uefn_watch::probe(&what, &body)) };
    let pacer = |Json(body): Json<Value>| async move { Json(pacer::probe(&body)) };
    let ws = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(ws::probe(&what, &body).await) };
    Router::new().route("/__rs/uefn_watch/{what}", post(watch)).route("/__rs/pacer", post(pacer)).route("/__rs/terminal_ws/{what}", post(ws))
}
