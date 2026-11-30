//! The website's `remote_snapshot` call (`frontend/remote_snapshot.py`): every chat, group
//! and recent changeset in one read, for the browser's cache. Nothing is kept on the site.
//! A link call only, so it is not a panel method (`api_contract.json` has no such name).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::workflows::services::method;

/// `str(row.get(key) or "")`.
fn id(row: &Value, key: &str) -> String {
    row.get(key).filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

fn rows(value: Value) -> Vec<Value> {
    match value {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    }
}

pub async fn snapshot(api: &Arc<Api>) -> Result<Value, String> {
    let conversations = rows(method(api, "list_all_conversations", json!({})).await?);
    let (mut messages, mut groups) = (Map::new(), Map::new());
    for row in conversations.iter().filter(|row| row.is_object()) {
        let cid = id(row, "id");
        if cid.is_empty() {
            continue;
        }
        messages.insert(cid.clone(), method(api, "load_messages", json!({"conv_id": cid, "full_results": true})).await?);
        if row.get("is_group").is_some_and(truthy) {
            groups.insert(cid.clone(), method(api, "group_members", json!({"group_id": cid})).await?);
        }
    }
    let ledger = rows(method(api, "list_changesets", json!({"limit": 50})).await?);
    let mut changesets = Map::new();
    for row in ledger.iter().filter(|row| row.is_object()) {
        let rid = id(row, "run_id");
        if !rid.is_empty() {
            changesets.insert(rid.clone(), method(api, "get_changeset", json!({"run_id": rid})).await?);
        }
    }
    Ok(json!({"conversations": conversations, "messages": messages, "groups": groups, "ledger": ledger, "changesets": changesets}))
}
