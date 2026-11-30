//! Panel methods and background work the gap audit found with no Rust port (R7-G2):
//! the Changes drawer ([`changesets`]) and the UEFN watch ([`uefn_watch`]).

pub mod changesets;
pub mod uefn_watch;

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
    }
}

/// Parity test route: `POST /__rs/uefn_watch/{what}` ([`uefn_watch::probe`]).
pub fn routes(_api: Arc<Api>) -> Router {
    let watch = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(uefn_watch::probe(&what, &body)) };
    Router::new().route("/__rs/uefn_watch/{what}", post(watch))
}
