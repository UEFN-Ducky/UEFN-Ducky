//! The meter's figures as JSON for `sandbox_stats` and `sandbox_overview` (S8.24): one
//! snapshot with containers, plus `history` for the row named in `history_for`.
//!
//! The rows (`targets`) and the containers budget come from their owners (the inventory and
//! `vm::budget`); this only measures.

use std::time::Instant;

use serde_json::{json, Value};

use super::stats::{Meter, Source, Target};
use super::vm::Budget;

pub fn figures(meter: &Meter, src: &dyn Source, targets: &[Target], budget: Option<Budget>, args: &Value) -> Value {
    let snap = meter.snapshot(src, targets, budget, true, Instant::now());
    let mut out = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    if let Some(name) = args["history_for"].as_str() {
        out["history"] = json!(meter.history(name));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::stats::tests::{p, set, Fake};
    use crate::sandbox::stats::Measure;

    #[test]
    fn history_only_for_the_named_row() {
        let (fake, meter) = (Fake::default(), Meter::default());
        set(&fake, &[p(10, 1, "node", 612, 0.0)]);
        let shop = [Target { name: "shop".into(), sandbox: "s1".into(), measure: Measure::Tree(10), limit_mb: None }];
        let out = figures(&meter, &fake, &shop, None, &json!({}));
        assert_eq!(out["rows"][0]["memory_mb"], 612);
        assert_eq!(out["pc"]["free_mb"], 9216);
        assert!(out.get("history").is_none());
        let out = figures(&meter, &fake, &shop, None, &json!({"history_for": "shop"}));
        assert_eq!(out["history"][0]["memory_mb"], 612);
    }
}
