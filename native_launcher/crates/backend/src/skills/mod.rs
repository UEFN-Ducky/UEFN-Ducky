//! Skill packs (`backend/skills/`): where they live and what their files say.

pub mod discovery;
pub mod frontmatter;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;

use crate::api::{Api, Method};

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

pub fn routes(api: Arc<Api>) -> Router {
    Router::new().with_state(api)
}
