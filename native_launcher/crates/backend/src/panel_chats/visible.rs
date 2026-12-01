//! `set_visible_chats(ids, viewer_id)` (`panel_api.py`): the chats each window shows now.
//!
//! ponytail: Rust turns publish every event as it comes (`agent::turn::push`), so nothing
//! reads [`shown`] yet; wire `agent_host::batching::Batcher` to it when hidden chats should
//! get one status line a second instead of live text, as Python's live batcher does.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Map, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

static BY_VIEWER: LazyLock<Mutex<HashMap<String, BTreeSet<String>>>> = LazyLock::new(Mutex::default);

/// Every chat some window shows (`_visible_union`).
pub fn shown() -> BTreeSet<String> {
    BY_VIEWER.lock().unwrap_or_else(|e| e.into_inner()).values().flatten().cloned().collect()
}

pub(super) async fn set_visible_chats(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let ids = args.get("ids").and_then(Value::as_array).into_iter().flatten().filter(|id| truthy(id)).map(pystr).collect();
    let viewer = args.get("viewer_id").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "main".into());
    BY_VIEWER.lock().unwrap_or_else(|e| e.into_inner()).insert(viewer, ids);
    Ok(Value::Bool(true))
}
