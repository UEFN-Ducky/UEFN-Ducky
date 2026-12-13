//! `sandbox_rows(cursor, limit, kind)` (S8.7): the dashboard's resource rows, one page at a
//! time, read from the shared [`Inventory`] cache. Reading rows never probes the engine.
//!
//! A row the engine can't vouch for right now (asleep, failed probe, after a restart) reads
//! `saved` and offers only `resume`; start/stop/delete appear once a refresh succeeded.
//! The cursor is the last row id seen, so a page stays right when rows come and go.

use serde_json::{json, Value};

use super::inventory::{engine_word, Inventory, Snapshot};

pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 500;

fn actions(snap: &Snapshot, state: &str) -> Vec<&'static str> {
    if !snap.live {
        return vec!["resume"];
    }
    match state {
        "running" => vec!["stop", "restart", "logs"],
        _ => vec!["start", "delete", "logs"],
    }
}

/// One page of rows. `kind` empty or "all" means every kind.
pub fn rows(inv: &Inventory, cursor: &str, limit: usize, kind: &str) -> Value {
    let kind = kind.trim();
    let snaps: Vec<Snapshot> = if kind.is_empty() || kind == "all" {
        inv.snapshots()
    } else {
        match inv.snapshot(kind) {
            Some(s) => vec![s],
            None => return json!({"ok": false, "code": "bad_kind", "error": format!("No rows of kind '{kind}'.")}),
        }
    };
    let limit = if limit == 0 { DEFAULT_LIMIT } else { limit.min(MAX_LIMIT) };

    let mut all: Vec<(&Snapshot, &super::inventory::Row)> = snaps.iter().flat_map(|s| s.rows.iter().map(move |r| (s, r))).collect();
    all.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    let page: Vec<_> = all.iter().filter(|(_, r)| cursor.is_empty() || r.id.as_str() > cursor).take(limit + 1).collect();
    let more = page.len() > limit;
    let items: Vec<Value> = page
        .iter()
        .take(limit)
        .map(|(s, r)| {
            let state = if s.live { r.state.as_str() } else { "saved" };
            json!({
                "id": r.id, "kind": r.kind, "name": r.name, "owner_chat": r.owner_chat,
                "state": state, "engine_state": r.state, "detail": r.detail,
                "stale": s.stale, "last_seen_ms": s.last_seen_ms, "actions": actions(s, &r.state),
            })
        })
        .collect();
    let next = if more { items.last().map(|i| i["id"].clone()).unwrap_or(Value::Null) } else { Value::Null };
    let engine = snaps.first().map(|s| engine_word(&s.engine)).unwrap_or("stopped");
    let errors: Vec<Value> = snaps.iter().filter_map(|s| s.error.as_ref().map(|e| json!({"kind": s.kind, "error": e}))).collect();
    json!({
        "ok": true,
        "items": items,
        "next_cursor": next,
        "engine": engine,
        "stale": snaps.iter().any(|s| s.stale),
        "last_seen_ms": snaps.iter().filter_map(|s| s.last_seen_ms).min(),
        "errors": errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inventory::tests::setup;
    use crate::sandbox::vm::EngineState;

    #[test]
    fn pages_100_rows_by_cursor_without_probing() {
        let (inv, probe, _) = setup(EngineState::Ready, 100);
        inv.refresh("service");
        let first = rows(&inv, "", 40, "");
        assert_eq!(first["items"].as_array().unwrap().len(), 40);
        let cursor = first["next_cursor"].as_str().unwrap().to_string();
        let second = rows(&inv, &cursor, 40, "service");
        assert_eq!(second["items"][0]["id"], "svc-040");
        let last = rows(&inv, "svc-079", 40, "service");
        assert_eq!(last["items"].as_array().unwrap().len(), 20);
        assert!(last["next_cursor"].is_null());
        assert_eq!(probe.calls(), 1);
        assert_eq!(first["items"][0]["actions"][0], "stop");
        assert_eq!(rows(&inv, "", 10, "boats")["code"], "bad_kind");
    }

    #[test]
    fn a_sleeping_engine_shows_saved_rows_with_resume() {
        let (inv, probe, _) = setup(EngineState::Ready, 2);
        inv.refresh("service");
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        inv.set_engine(EngineState::Sleeping);
        let out = rows(&inv, "", 0, "");
        assert_eq!(out["engine"], "sleeping");
        assert_eq!(out["items"][0]["state"], "saved");
        assert_eq!(out["items"][0]["actions"], json!(["resume"]));
        assert_eq!(out["stale"], true);
        assert!(out["last_seen_ms"].is_u64());
    }
}
