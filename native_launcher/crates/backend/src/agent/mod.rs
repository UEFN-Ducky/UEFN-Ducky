//! The agent runner (`backend/agent/`): providers and accounts, the turn loop, and (as
//! their lanes land) the coding-agent CLIs, plans and teams.
//!
//! `lib.rs` declares `pub mod agent;`, adds [`methods`] to `api::methods()` and merges
//! [`routes`] into the router.
//! ponytail: `cli`, `plans` and `teams` join the two chains below when their folders are
//! on main; declaring them earlier would break the build.

pub mod providers;
pub mod turn;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;

use crate::api::{Api, Method};

/// Every panel method the agent answers.
pub fn methods() -> HashMap<&'static str, Method> {
    let mut all = providers::methods();
    all.extend(turn::methods());
    all
}

/// The agent's own routes (the parity probes, under the tests).
pub fn routes(api: Arc<Api>) -> Router {
    providers::routes(Arc::clone(&api)).merge(turn::routes(api))
}
