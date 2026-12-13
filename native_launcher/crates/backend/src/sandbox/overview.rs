//! `sandbox_overview` (S8.12): the small summary the menu and the Apps view show, read from
//! the shared [`Inventory`] cache. Never probes, so a closed menu polling it starts nothing.
//!
//! A kind never listed successfully counts `null` (unknown), never 0.

use serde_json::{json, Map, Value};

use super::inventory::{engine_word, Inventory};

pub fn overview(inv: &Inventory) -> Value {
    let snaps = inv.snapshots();
    let mut counts = Map::new();
    for s in &snaps {
        counts.insert(s.kind.clone(), if s.known { json!(s.rows.len()) } else { Value::Null });
    }
    let apps = snaps.iter().find(|s| s.kind == "service");
    let apps = match apps {
        Some(s) if s.known => {
            let running = if s.live { s.rows.iter().filter(|r| r.state == "running").count() } else { 0 };
            json!({"total": s.rows.len(), "running": running, "saved": if s.live { 0 } else { s.rows.len() }})
        }
        _ => json!({"total": null, "running": null, "saved": null}),
    };
    json!({
        "ok": true,
        "engine": engine_word(&inv.engine()),
        "counts": counts,
        "apps": apps,
        "stale": snaps.iter().any(|s| s.stale),
        "last_seen_ms": snaps.iter().filter_map(|s| s.last_seen_ms).min(),
        "live": !snaps.is_empty() && snaps.iter().all(|s| s.live),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inventory::tests::setup;
    use crate::sandbox::vm::EngineState;

    #[test]
    fn unknown_counts_are_null_and_reading_never_probes() {
        let (inv, probe, _) = setup(EngineState::Sleeping, 5);
        for _ in 0..20 {
            let out = overview(&inv);
            assert!(out["counts"]["service"].is_null());
            assert!(out["apps"]["total"].is_null());
        }
        assert_eq!(probe.calls(), 0);
    }

    #[test]
    fn apps_summary_after_a_refresh_and_after_sleep() {
        let (inv, probe, _) = setup(EngineState::Ready, 5);
        inv.refresh("service");
        let out = overview(&inv);
        assert_eq!(out["apps"], json!({"total": 5, "running": 5, "saved": 0}));
        assert_eq!(out["counts"]["service"], 5);
        inv.set_engine(EngineState::Sleeping);
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        let out = overview(&inv);
        assert_eq!(out["apps"], json!({"total": 5, "running": 0, "saved": 5}));
        assert_eq!(out["engine"], "sleeping");
        assert_eq!(out["stale"], true);
    }
}
