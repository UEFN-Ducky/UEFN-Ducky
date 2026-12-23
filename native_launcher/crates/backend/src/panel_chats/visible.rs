//! `set_visible_chats(ids, viewer_id)` (`panel_api.py`): the chats each window shows now.
//! Ducky's own turns push through `agent_host::batching`, which sends live text only to
//! these chats and one status line a second to the rest.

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

/// [`shown`] once a window has said what it shows; None before: every chat counts as
/// shown, so a window that hasn't reported yet still gets live text.
fn shown_or_all() -> Option<Vec<String>> {
    let reported = !BY_VIEWER.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    reported.then(|| shown().into_iter().collect())
}

pub(super) async fn set_visible_chats(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let ids = args.get("ids").and_then(Value::as_array).into_iter().flatten().filter(|id| truthy(id)).map(pystr).collect();
    let viewer = args.get("viewer_id").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "main".into());
    BY_VIEWER.lock().unwrap_or_else(|e| e.into_inner()).insert(viewer, ids);
    crate::agent_host::batching::set_visible(&api, shown_or_all());
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_chat_counts_as_shown_until_a_window_reports() {
        BY_VIEWER.lock().unwrap().clear();
        assert_eq!(shown_or_all(), None);
        BY_VIEWER.lock().unwrap().insert("main".into(), BTreeSet::from(["a".to_string()]));
        BY_VIEWER.lock().unwrap().insert("focus".into(), BTreeSet::new());
        assert_eq!(shown_or_all(), Some(vec!["a".to_string()]));
        BY_VIEWER.lock().unwrap().clear();
    }
}
