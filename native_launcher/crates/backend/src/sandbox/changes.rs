//! What changed before a service failed (S7.26), and since it was last healthy: the
//! recovery comparison (S8.52). Pure: reads the [`super::events`] timeline it is given.

use serde_json::{json, Value};

use super::events::{Event, Kind};

/// The build, restart, cap and stats peak that came before `failure` (same service, or a
/// project-wide event with no service), and what differs from the last healthy check.
pub fn preceding(events: &[Event], failure: &Event) -> Value {
    let before: Vec<&Event> = events
        .iter()
        .filter(|e| e.seq < failure.seq && (e.draft.service == failure.draft.service || e.draft.service.is_empty()))
        .collect();
    let last = |pred: &dyn Fn(&Event) -> bool| before.iter().rev().find(|e| pred(e)).copied();
    let build = last(&|e| e.draft.kind == Kind::Build);
    let restart = last(&|e| e.draft.kind == Kind::Lifecycle && e.draft.action == "restart");
    let limit = last(&|e| e.draft.kind == Kind::Limit && e.draft.mb.is_some());
    let peak = last(&|e| e.draft.kind == Kind::Stats && e.draft.mb.is_some());
    let healthy = last(&|e| e.draft.kind == Kind::Health && e.draft.ok == Some(true));

    let mut out = json!({
        "build": build.map(|e| json!({"seq": e.seq, "at": e.at, "build": e.draft.build, "op_id": e.draft.op_id, "generation": e.draft.generation})),
        "restart": restart.map(|e| json!({"seq": e.seq, "at": e.at, "op_id": e.draft.op_id})),
        "limit": limit.map(|e| json!({"seq": e.seq, "at": e.at, "mb": e.draft.mb})),
        "peak": peak.map(|e| json!({"seq": e.seq, "at": e.at, "mb": e.draft.mb})),
    });
    if let (Some(p), Some(l)) = (peak.and_then(|e| e.draft.mb), limit.and_then(|e| e.draft.mb)) {
        out["peak"]["percent_of_limit"] = (p * 100 / l.max(1)).into();
    }
    if let Some(h) = healthy {
        let after = |e: Option<&Event>| e.is_some_and(|e| e.seq > h.seq);
        out["since_healthy"] = json!({
            "seq": h.seq,
            "at": h.at,
            "generation_from": h.draft.generation,
            "generation_to": failure.draft.generation,
            "build_changed": after(build),
            "limit_changed": after(limit),
            "restarted": after(restart),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::events::Draft;

    fn at(seq: u64, kind: Kind, f: impl FnOnce(&mut Draft)) -> Event {
        let mut draft = Draft { service: "api".into(), kind, generation: seq, ..Draft::default() };
        f(&mut draft);
        Event { seq, at: String::new(), draft }
    }

    #[test]
    fn compares_the_failure_with_the_last_healthy_state() {
        let events = vec![
            at(1, Kind::Limit, |d| d.mb = Some(512)),
            at(2, Kind::Health, |d| d.ok = Some(true)),
            at(3, Kind::Build, |d| d.op_id = Some("op-9".into())),
            at(4, Kind::Stats, |d| d.mb = Some(500)),
            at(5, Kind::Stats, |d| {
                d.mb = Some(9999);
                d.service = "other".into();
            }),
            at(6, Kind::Exit, |d| d.exit_code = Some(1)),
        ];
        let c = preceding(&events, &events[5]);
        assert_eq!(c["build"]["op_id"], "op-9");
        assert_eq!(c["limit"]["mb"], 512);
        assert_eq!(c["peak"]["mb"], 500);
        assert_eq!(c["peak"]["percent_of_limit"], 97);
        assert_eq!(c["restart"], Value::Null);
        let s = &c["since_healthy"];
        assert_eq!((s["generation_from"].as_u64(), s["generation_to"].as_u64()), (Some(2), Some(6)));
        assert_eq!((s["build_changed"].as_bool(), s["limit_changed"].as_bool()), (Some(true), Some(false)));
    }
}
