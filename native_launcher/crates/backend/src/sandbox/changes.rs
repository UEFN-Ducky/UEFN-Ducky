//! What changed before a service failed (S7.26), and the recovery comparison (S8.52):
//! one last-healthy [`Snapshot`] per owned service, a side-by-side change list against it
//! ([`Recovery::compare`]), one scoped preview at a time back to the baseline's cap or image
//! ([`Recovery::propose`] / [`Recovery::apply`] / [`Recovery::undo`]) and a before/after
//! [`verdict`]. Nothing here writes: `apply` and `undo` hand the spec back for the caller
//! (S8.26 `sandbox_limits`, the image runner) after its own budget, dependency and
//! authorization recheck. Snapshots hold no credentials, commands, file content or env
//! values: configuration is kept as hashes only.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};

use super::events::{check, safe, Event, Kind, Reader};

/// Last-healthy snapshots kept; the least recently saved one goes first.
pub const MAX_BASELINES: usize = 512;

/// What a preview can return to.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Spec {
    pub image: String,
    pub memory_mb: u64,
    pub cpus: f64,
}

/// One service's state: saved when healthy, or read now to compare.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    /// Checked revision (git commit, compose preview revision).
    pub revision: String,
    pub spec: Spec,
    /// Config key -> hash of its value ([`fingerprints`]); never the value.
    pub config: BTreeMap<String, String>,
    pub ports: Vec<u16>,
    /// `ok` or the reason code seen.
    pub health: String,
    pub cpu_pct: f64,
    pub memory_used_mb: u64,
    pub at: String,
    /// The event that observed it.
    pub seq: u64,
}

/// Config pairs to `key -> hash`; the values never leave this function.
pub fn fingerprints(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (safe(k), hash(v))).collect()
}

fn hash(value: impl Hash) -> String {
    // ponytail: in-memory only, so std's hasher is enough; persist baselines -> sha2.
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Image refs pass when they look like one (no scheme, no `user:pass@`, short).
fn image_ref(s: &str) -> String {
    let creds = s.split_once('/').is_some_and(|(host, _)| host.contains('@'));
    let ok = s.len() <= 200 && !s.contains("://") && !creds && s.chars().all(|c| c.is_ascii_alphanumeric() || "./:@_+-".contains(c));
    if ok { s.to_string() } else { "redacted".to_string() }
}

fn clean(mut s: Snapshot) -> Snapshot {
    s.revision = safe(&s.revision);
    s.spec.image = image_ref(&s.spec.image);
    s.health = safe(&s.health);
    s
}

/// What the spec, revision, config and ports looked like when a preview was made.
fn state_key(s: &Snapshot) -> String {
    hash(serde_json::to_string(&(&s.revision, &s.spec, &s.config, &s.ports)).unwrap_or_default())
}

#[derive(Clone, Debug, Serialize)]
struct Preview {
    id: u64,
    field: &'static str,
    from: Spec,
    to: Spec,
    #[serde(skip)]
    state: String,
}

type Key = (String, String, String);

#[derive(Default)]
struct Inner {
    baselines: HashMap<Key, (Snapshot, u64)>,
    previews: HashMap<Key, Preview>,
    undo: HashMap<Key, Spec>,
    tick: u64,
}

#[derive(Default)]
pub struct Recovery {
    inner: Mutex<Inner>,
}

/// The app's one recovery store.
pub fn recovery() -> &'static Recovery {
    static R: OnceLock<Recovery> = OnceLock::new();
    R.get_or_init(Recovery::default)
}

fn key(owner: &str, project: &str, service: &str) -> Key {
    (owner.to_string(), project.to_string(), service.to_string())
}

impl Recovery {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps `snapshot` as the service's last healthy run (replacing the older one).
    pub fn save_healthy(&self, owner: &str, project: &str, service: &str, snapshot: Snapshot) {
        let mut inner = self.lock();
        inner.tick += 1;
        let (tick, k) = (inner.tick, key(owner, project, service));
        if !inner.baselines.contains_key(&k) && inner.baselines.len() >= MAX_BASELINES {
            if let Some(old) = inner.baselines.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                inner.baselines.remove(&old);
            }
        }
        inner.baselines.insert(k, (clean(snapshot), tick));
    }

    /// `owner`'s container `from` is called `to` now: its last healthy run, a preview and an undo
    /// go by the new name.
    pub fn renamed(&self, owner: &str, from: &str, to: &str) {
        fn moved<T>(all: &mut HashMap<Key, T>, owner: &str, from: &str, to: &str) {
            let old: Vec<Key> = all.keys().filter(|(o, _, service)| o == owner && service == from).cloned().collect();
            for k in old {
                if let Some(kept) = all.remove(&k) {
                    all.insert(key(owner, &k.1, to), kept);
                }
            }
        }
        let mut inner = self.lock();
        moved(&mut inner.baselines, owner, from, to);
        moved(&mut inner.previews, owner, from, to);
        moved(&mut inner.undo, owner, from, to);
    }

    fn baseline(&self, owner: &str, project: &str, service: &str) -> Option<Snapshot> {
        self.lock().baselines.get(&key(owner, project, service)).map(|(s, _)| s.clone())
    }

    /// The side-by-side change list: `current` against the last healthy run. `diagnosis` is
    /// [`super::events::Store::diagnose`]'s answer; a row is `confirmed` only when its field
    /// is the cause that answer names, otherwise a `correlation`. The same JSON for the tab
    /// and the MCP inspection.
    pub fn compare(&self, reader: Reader, owner: &str, project: &str, service: &str, current: &Snapshot, diagnosis: &Value) -> Result<Value, String> {
        check(reader, owner)?;
        let Some(base) = self.baseline(owner, project, service) else {
            return Ok(json!({"service": service, "verdict": "insufficient_evidence", "why": "No healthy run of this service was saved yet."}));
        };
        let now = clean(current.clone());
        let reason = diagnosis["reason"].as_str().unwrap_or("");
        let cause = match reason {
            "out_of_memory" => "memory_mb",
            "image_access" => "image",
            "port_in_use" => "ports",
            _ => "",
        };
        let mut rows = vec![];
        let mut row = |field: String, before: Value, after: Value, metric: bool| {
            if before == after {
                return;
            }
            let confirmed = field == cause;
            let link = match (confirmed, metric) {
                (true, _) => json!({"event_seq": diagnosis["seq"]}),
                (_, true) => json!({"metric": field, "tool": "sandbox_stats", "args": {"project": project}}),
                _ => json!({"event_seq": now.seq}),
            };
            let evidence = if confirmed { "confirmed" } else { "correlation" };
            rows.push(json!({"field": field, "before": before, "after": after, "evidence": evidence, "link": link}));
        };
        row("revision".into(), base.revision.clone().into(), now.revision.clone().into(), false);
        row("image".into(), base.spec.image.clone().into(), now.spec.image.clone().into(), false);
        row("memory_mb".into(), base.spec.memory_mb.into(), now.spec.memory_mb.into(), false);
        row("cpus".into(), base.spec.cpus.into(), now.spec.cpus.into(), false);
        row("ports".into(), json!(base.ports), json!(now.ports), false);
        for k in base.config.keys().chain(now.config.keys().filter(|k| !base.config.contains_key(*k))) {
            row(format!("config:{k}"), json!(base.config.get(k)), json!(now.config.get(k)), false);
        }
        row("health".into(), base.health.clone().into(), now.health.clone().into(), false);
        row("cpu_pct".into(), base.cpu_pct.into(), now.cpu_pct.into(), true);
        row("memory_used_mb".into(), base.memory_used_mb.into(), now.memory_used_mb.into(), true);
        Ok(json!({
            "service": service,
            "verdict": if rows.is_empty() { "no_change" } else { "changed" },
            "reason": reason,
            "baseline": {"at": base.at, "seq": base.seq},
            "current": {"at": now.at, "seq": now.seq},
            "changes": rows,
        }))
    }

    /// One scoped preview: `field` (`cap` or `image`) back to the last healthy value. A new
    /// preview replaces the service's older one.
    pub fn propose(&self, reader: Reader, owner: &str, project: &str, service: &str, current: &Snapshot, field: &str) -> Result<Value, String> {
        check(reader, owner)?;
        let base = self.baseline(owner, project, service).ok_or("insufficient_evidence: no healthy run to return to.")?;
        let mut to = current.spec.clone();
        let field = match field {
            "cap" => {
                to.memory_mb = base.spec.memory_mb;
                to.cpus = base.spec.cpus;
                "cap"
            }
            "image" => {
                to.image = base.spec.image.clone();
                "image"
            }
            other => return Err(format!("bad_argument: no preview for {other}; use cap or image.")),
        };
        if to == current.spec {
            return Err(format!("Nothing to return to: the {field} already matches the last healthy run."));
        }
        let mut inner = self.lock();
        inner.tick += 1;
        let preview = Preview { id: inner.tick, field, from: current.spec.clone(), to, state: state_key(current) };
        let out = json!({"service": service, "preview": preview, "writes": false});
        inner.previews.insert(key(owner, project, service), preview);
        Ok(out)
    }

    /// Applies preview `id` when the service is still as it was when previewed and
    /// `recheck` (budget, dependencies, authorization) passes; returns the spec to write and
    /// keeps the prior one for [`Recovery::undo`]. A stale preview is dropped.
    pub fn apply(&self, reader: Reader, owner: &str, project: &str, service: &str, id: u64, current: &Snapshot, recheck: impl FnOnce(&Spec) -> Result<(), String>) -> Result<Spec, String> {
        check(reader, owner)?;
        let k = key(owner, project, service);
        let mut inner = self.lock();
        let preview = inner.previews.get(&k).filter(|p| p.id == id).cloned().ok_or("stale_preview: no such preview; make a new one.")?;
        if preview.state != state_key(current) {
            inner.previews.remove(&k);
            return Err("stale_preview: the service changed since the preview; make a new one.".into());
        }
        recheck(&preview.to)?;
        inner.previews.remove(&k);
        inner.undo.insert(k, preview.from);
        Ok(preview.to)
    }

    /// The spec from before the last apply, after `recheck`; kept when the recheck fails.
    pub fn undo(&self, reader: Reader, owner: &str, project: &str, service: &str, recheck: impl FnOnce(&Spec) -> Result<(), String>) -> Result<Spec, String> {
        check(reader, owner)?;
        let k = key(owner, project, service);
        let mut inner = self.lock();
        let prior = inner.undo.get(&k).cloned().ok_or("Nothing to undo for this service.")?;
        recheck(&prior)?;
        inner.undo.remove(&k);
        Ok(prior)
    }
}

/// One run of the readiness probe and matched workload.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Probe {
    /// The workload's id; before and after must match.
    pub workload: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub memory_mb: u64,
}

/// `recovered`, `still_failing` or `inconclusive`, with both runs' numbers.
pub fn verdict(before: &Probe, after: &Probe) -> Value {
    let verdict = if before.workload != after.workload {
        "inconclusive"
    } else if !after.ok {
        "still_failing"
    } else if !before.ok {
        "recovered"
    } else {
        "inconclusive"
    };
    json!({"verdict": verdict, "before": before, "after": after})
}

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
        Event { seq, draft, ..Event::default() }
    }

    #[test]
    fn a_renamed_container_keeps_its_last_healthy_run() {
        let r = Recovery::default();
        r.save_healthy("chat-1", "", "ducky-chat-1-mail", snap("mail:1", 256, 1.0));
        r.save_healthy("chat-2", "", "ducky-chat-1-mail", snap("other:1", 64, 1.0));
        r.renamed("chat-1", "ducky-chat-1-mail", "ducky-chat-1-post");
        assert!(r.baseline("chat-1", "", "ducky-chat-1-mail").is_none());
        assert_eq!(r.baseline("chat-1", "", "ducky-chat-1-post").unwrap().spec.image, "mail:1");
        assert_eq!(r.baseline("chat-2", "", "ducky-chat-1-mail").unwrap().spec.image, "other:1", "another chat's stays");
    }

    fn snap(image: &str, memory_mb: u64, cpu_pct: f64) -> Snapshot {
        Snapshot {
            revision: "abc123".into(),
            spec: Spec { image: image.into(), memory_mb, cpus: 1.0 },
            config: fingerprints(&[("LOG_LEVEL", "info")]),
            ports: vec![8080],
            health: "ok".into(),
            cpu_pct,
            memory_used_mb: 200,
            at: "2026-12-13T00:00:00Z".into(),
            seq: 3,
        }
    }

    fn field<'a>(c: &'a Value, name: &str) -> &'a Value {
        c["changes"].as_array().unwrap().iter().find(|r| r["field"] == name).unwrap_or(&Value::Null)
    }

    #[test]
    fn a_confirmed_cap_hit_is_compared_previewed_applied_and_undone() {
        let r = Recovery::default();
        r.save_healthy("a", "p", "api", snap("api@sha256:1", 512, 10.0));
        let now = Snapshot { health: "out_of_memory".into(), seq: 9, ..snap("api@sha256:1", 256, 10.0) };
        let c = r.compare(Reader::Ui, "a", "p", "api", &now, &json!({"reason": "out_of_memory", "seq": 9})).unwrap();
        let cap = field(&c, "memory_mb");
        assert_eq!((cap["before"].as_u64(), cap["after"].as_u64()), (Some(512), Some(256)));
        assert_eq!(cap["evidence"], "confirmed");
        assert_eq!(cap["link"]["event_seq"], 9);

        let p = r.propose(Reader::Ui, "a", "p", "api", &now, "cap").unwrap();
        assert_eq!(p["writes"], false);
        assert_eq!(p["preview"]["to"]["memory_mb"], 512);
        let id = p["preview"]["id"].as_u64().unwrap();
        // A failing recheck (over budget) keeps the preview for a later try.
        assert!(r.apply(Reader::Ui, "a", "p", "api", id, &now, |_| Err("over_budget".into())).is_err());
        let to = r.apply(Reader::Ui, "a", "p", "api", id, &now, |_| Ok(())).unwrap();
        assert_eq!(to.memory_mb, 512);
        // Used once.
        assert!(r.apply(Reader::Ui, "a", "p", "api", id, &now, |_| Ok(())).is_err());
        assert_eq!(r.undo(Reader::Ui, "a", "p", "api", |_| Ok(())).unwrap().memory_mb, 256);
    }

    #[test]
    fn a_broken_image_is_the_confirmed_change() {
        let r = Recovery::default();
        r.save_healthy("a", "p", "api", snap("api@sha256:1", 512, 10.0));
        let now = snap("api@sha256:2", 512, 10.0);
        let c = r.compare(Reader::Ui, "a", "p", "api", &now, &json!({"reason": "image_access", "seq": 4})).unwrap();
        assert_eq!(field(&c, "image")["evidence"], "confirmed");
        let p = r.propose(Reader::Ui, "a", "p", "api", &now, "image").unwrap();
        assert_eq!(p["preview"]["to"]["image"], "api@sha256:1");
        assert!(r.propose(Reader::Ui, "a", "p", "api", &now, "cap").is_err(), "cap already matches");
    }

    #[test]
    fn an_unrelated_cpu_spike_is_only_a_correlation() {
        let r = Recovery::default();
        r.save_healthy("a", "p", "api", snap("img", 512, 10.0));
        let c = r.compare(Reader::Ui, "a", "p", "api", &snap("img", 512, 95.0), &json!({"reason": "failed_health", "seq": 4})).unwrap();
        let cpu = field(&c, "cpu_pct");
        assert_eq!(cpu["evidence"], "correlation");
        assert_eq!(cpu["link"]["metric"], "cpu_pct");
        assert_eq!(c["changes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn no_baseline_is_insufficient_evidence() {
        let r = Recovery::default();
        let c = r.compare(Reader::Ui, "a", "p", "api", &snap("img", 1, 1.0), &json!({})).unwrap();
        assert_eq!(c["verdict"], "insufficient_evidence");
        assert!(r.propose(Reader::Ui, "a", "p", "api", &snap("img", 1, 1.0), "cap").unwrap_err().starts_with("insufficient_evidence"));
    }

    #[test]
    fn a_concurrent_edit_makes_the_preview_stale() {
        let r = Recovery::default();
        r.save_healthy("a", "p", "api", snap("img", 512, 10.0));
        let now = snap("img", 256, 10.0);
        let id = r.propose(Reader::Ui, "a", "p", "api", &now, "cap").unwrap()["preview"]["id"].as_u64().unwrap();
        let edited = snap("img", 300, 10.0);
        assert!(r.apply(Reader::Ui, "a", "p", "api", id, &edited, |_| Ok(())).unwrap_err().starts_with("stale_preview"));
        assert!(r.apply(Reader::Ui, "a", "p", "api", id, &now, |_| Ok(())).is_err(), "a stale preview is dropped");
        // A newer preview replaces the older one.
        let first = r.propose(Reader::Ui, "a", "p", "api", &now, "cap").unwrap()["preview"]["id"].as_u64().unwrap();
        let second = r.propose(Reader::Ui, "a", "p", "api", &now, "cap").unwrap()["preview"]["id"].as_u64().unwrap();
        assert!(r.apply(Reader::Ui, "a", "p", "api", first, &now, |_| Ok(())).is_err());
        assert!(r.apply(Reader::Ui, "a", "p", "api", second, &now, |_| Ok(())).is_ok());
    }

    #[test]
    fn a_failed_undo_keeps_the_prior_spec() {
        let r = Recovery::default();
        r.save_healthy("a", "p", "api", snap("img", 512, 10.0));
        let now = snap("img", 256, 10.0);
        let id = r.propose(Reader::Ui, "a", "p", "api", &now, "cap").unwrap()["preview"]["id"].as_u64().unwrap();
        r.apply(Reader::Ui, "a", "p", "api", id, &now, |_| Ok(())).unwrap();
        assert_eq!(r.undo(Reader::Ui, "a", "p", "api", |_| Err("dependency db is stopped".into())).unwrap_err(), "dependency db is stopped");
        assert_eq!(r.undo(Reader::Ui, "a", "p", "api", |_| Ok(())).unwrap().memory_mb, 256);
        assert!(r.undo(Reader::Ui, "a", "p", "api", |_| Ok(())).is_err());
    }

    #[test]
    fn ui_and_mcp_get_the_same_redacted_result() {
        let r = Recovery::default();
        let mut base = snap("https://CANARY:pw@reg/x", 512, 10.0);
        base.config = fingerprints(&[("DB_PASSWORD", "CANARY-secret")]);
        base.revision = "C:/Users/CANARY/repo".into();
        r.save_healthy("a", "p", "api", base);
        let mut now = snap("CANARY:pw@reg/x", 256, 10.0);
        now.config = fingerprints(&[("DB_PASSWORD", "CANARY-other")]);
        let d = json!({"reason": "out_of_memory", "seq": 9});
        let ui = r.compare(Reader::Ui, "a", "p", "api", &now, &d).unwrap();
        let mcp = r.compare(Reader::Agent("a"), "a", "p", "api", &now, &d).unwrap();
        assert_eq!(ui, mcp);
        assert!(!ui.to_string().contains("CANARY"), "{ui}");
        assert_eq!(field(&ui, "config:DB_PASSWORD")["evidence"], "correlation");
        assert!(r.compare(Reader::Agent("b"), "a", "p", "api", &now, &d).is_err());
        assert!(r.undo(Reader::Agent("b"), "a", "p", "api", |_| Ok(())).is_err());
    }

    #[test]
    fn the_verdict_compares_matched_runs() {
        let run = |workload: &str, ok| Probe { workload: workload.into(), ok, latency_ms: 40, memory_mb: 300 };
        assert_eq!(verdict(&run("GET /health", false), &run("GET /health", true))["verdict"], "recovered");
        assert_eq!(verdict(&run("GET /health", false), &run("GET /health", false))["verdict"], "still_failing");
        assert_eq!(verdict(&run("GET /health", false), &run("GET /", true))["verdict"], "inconclusive");
        assert_eq!(verdict(&run("GET /health", true), &run("GET /health", true))["verdict"], "inconclusive");
        assert_eq!(verdict(&run("w", false), &run("w", true))["after"]["latency_ms"], 40);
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
