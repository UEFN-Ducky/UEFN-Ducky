//! The agent runner (`backend/agent/`): providers and accounts, the turn loop, the
//! coding-agent CLIs, plans and teams.
//!
//! `lib.rs` declares `pub mod agent;`, adds [`methods`] to `api::methods()` and merges
//! [`routes`] into the router.

pub mod cli;
pub mod plans;
pub mod providers;
pub mod teams;
pub mod turn;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;

use crate::api::{Api, Method};

/// Every panel method the agent answers.
pub fn methods() -> HashMap<&'static str, Method> {
    let mut all = providers::methods();
    all.extend(cli::methods());
    all.extend(plans::methods());
    all.extend(teams::methods());
    all.extend(turn::methods());
    all
}

/// The agent's own routes (the parity probes, under the tests).
pub fn routes(api: Arc<Api>) -> Router {
    providers::routes(Arc::clone(&api))
        .merge(cli::routes(Arc::clone(&api)))
        .merge(plans::routes(Arc::clone(&api)))
        .merge(teams::routes(Arc::clone(&api)))
        .merge(turn::routes(api))
}
