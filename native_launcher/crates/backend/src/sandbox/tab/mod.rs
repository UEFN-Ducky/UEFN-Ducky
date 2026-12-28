//! The Sandbox tab's calls, one file per area; `panel::builtin` asks here first.

use std::sync::Arc;

use serde_json::{Map, Value};

use super::panel::unsupported;
use crate::api::Api;

pub mod containers;
pub mod builds;
pub mod supply;
pub mod compose;
pub mod kube;
pub mod data;
pub mod settings;
pub mod more_a;
pub mod more_b;

pub type Fields = Map<String, Value>;

/// Every area's list, in the order [`answer`] asks them.
const AREAS: [&[&str]; 9] = [containers::SERVED, builds::SERVED, supply::SERVED, compose::SERVED, kube::SERVED, data::SERVED, settings::SERVED, more_a::SERVED, more_b::SERVED];

/// Every method an area answers.
pub fn served() -> impl Iterator<Item = &'static str> {
    AREAS.into_iter().flatten().copied()
}

/// Does an area answer this method?
pub fn serves(name: &str) -> bool {
    served().any(|served| served == name)
}

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if containers::SERVED.contains(&name) {
        return containers::answer(api, name, args).await;
    }
    if builds::SERVED.contains(&name) {
        return builds::answer(api, name, args).await;
    }
    if supply::SERVED.contains(&name) {
        return supply::answer(api, name, args).await;
    }
    if compose::SERVED.contains(&name) {
        return compose::answer(api, name, args).await;
    }
    if kube::SERVED.contains(&name) {
        return kube::answer(api, name, args).await;
    }
    if data::SERVED.contains(&name) {
        return data::answer(api, name, args).await;
    }
    if settings::SERVED.contains(&name) {
        return settings::answer(api, name, args).await;
    }
    if more_a::SERVED.contains(&name) {
        return more_a::answer(api, name, args).await;
    }
    if more_b::SERVED.contains(&name) {
        return more_b::answer(api, name, args).await;
    }
    unsupported(name)
}
