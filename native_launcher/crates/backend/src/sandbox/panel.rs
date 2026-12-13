//! The sandbox dashboard's local panel methods (`SANDBOX_PANEL_METHODS` in
//! `types/sandboxFixtures.ts`): one narrow adapter the tab registers through, so a backend
//! service that is not ready yet never blocks the whole tab.
//!
//! Every method belongs to one service family ([`Service`]); each family has one reserved
//! handler slot that its owner fills with [`connect`]. A family nobody connected answers a
//! typed `unsupported` refusal and runs nothing. Every method is this PC's alone: a remote
//! caller (Remote View, a phone, an agent route) is refused before any handler runs, reads
//! and writes alike.
//!
//! Declared from `panel_rest/workspace.rs` (`workspace::sandbox_panel`), whose
//! `remote_deny_methods` lists these names. The methods join `api::methods()` once
//! `api_contract.json` names them (the contract tests refuse a method nobody declared).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::sandbox::changes::{self, Probe, Recovery, Snapshot, Spec};
use crate::sandbox::events::Reader;

type Fields = Map<String, Value>;

/// What a service handler gives back: the reply as the dashboard reads it (`SandboxReply`).
pub type Reply = Pin<Box<dyn Future<Output = Value> + Send>>;
/// One family's handler: the backend, the method name (a family answers several) and its arguments.
pub type ServiceHandler = fn(Arc<Api>, &'static str, Fields) -> Reply;

/// The service families, one handler slot each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Service {
    Overview,
    Rows,
    Settings,
    Checks,
    Logs,
    Terminals,
    Metrics,
    Actions,
    Preview,
    Transfer,
    Backups,
    Inspect,
    Jobs,
    Revisions,
    Recovery,
    /// The last-healthy comparison and its checked fix (S8.52), see [`connect_changes`].
    Changes,
}

pub const SERVICES: [Service; 16] = [
    Service::Overview,
    Service::Rows,
    Service::Settings,
    Service::Checks,
    Service::Logs,
    Service::Terminals,
    Service::Metrics,
    Service::Actions,
    Service::Preview,
    Service::Transfer,
    Service::Backups,
    Service::Inspect,
    Service::Jobs,
    Service::Revisions,
    Service::Recovery,
    Service::Changes,
];

impl Service {
    fn slot(self) -> usize {
        self as usize
    }
}

/// A read shows state; a write changes it (and carries the caller's `generation`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// Who is asking: Ducky's window or a browser on this PC, or anything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug)]
pub struct PanelMethod {
    pub name: &'static str,
    pub service: Service,
    pub access: Access,
    /// Its parameters in `api_contract.json`'s form (`"cursor=''"` has a default).
    pub params: &'static [&'static str],
}

macro_rules! catalog {
    ($($name:literal => $service:ident, $access:ident, [$($param:literal),*];)*) => {
        [$(PanelMethod { name: $name, service: Service::$service, access: Access::$access, params: &[$($param),*] },)*]
    };
}

/// Every dashboard method, as `SANDBOX_PANEL_METHODS` names them.
pub static CATALOG: [PanelMethod; 23] = catalog! {
    "sandbox_overview" => Overview, Read, [];
    "sandbox_rows" => Rows, Read, ["cursor=''", "limit=100", "kind=''"];
    "sandbox_settings_get" => Settings, Read, [];
    "sandbox_settings_set" => Settings, Write, ["settings", "generation"];
    "sandbox_checks" => Checks, Read, [];
    "sandbox_logs" => Logs, Read, ["row_id", "cursor=''", "limit=500"];
    "sandbox_terminals" => Terminals, Read, ["row_id=''"];
    "sandbox_metrics" => Metrics, Read, ["row_ids", "since=0"];
    "sandbox_action" => Actions, Write, ["row_id", "action", "generation"];
    "sandbox_preview" => Preview, Read, ["row_id"];
    "sandbox_transfer" => Transfer, Write, ["row_id", "direction", "host_path", "guest_path"];
    "sandbox_backup" => Backups, Write, ["row_id", "label=''"];
    "sandbox_backups" => Backups, Read, ["row_id", "cursor=''"];
    "sandbox_restore" => Backups, Write, ["backup_id", "generation"];
    "sandbox_inspect" => Inspect, Read, ["row_id"];
    "sandbox_jobs" => Jobs, Read, ["cursor=''", "limit=100"];
    "sandbox_revisions" => Revisions, Read, ["cursor=''", "limit=100"];
    "sandbox_recovery" => Recovery, Read, [];
    "sandbox_recover" => Recovery, Write, ["action", "generation"];
    "sandbox_change_compare" => Changes, Read, ["project", "service"];
    "sandbox_change_propose" => Changes, Read, ["project", "service", "field"];
    "sandbox_change_apply" => Changes, Write, ["project", "service", "preview_id"];
    "sandbox_change_undo" => Changes, Write, ["project", "service"];
};

pub fn find(name: &str) -> Option<&'static PanelMethod> {
    CATALOG.iter().find(|method| method.name == name)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    CATALOG.iter().map(|method| method.name)
}

/// The handler slots, one per family; `None` = not connected yet.
#[derive(Clone, Copy, Default)]
pub struct Services([Option<ServiceHandler>; SERVICES.len()]);

impl Services {
    pub const fn empty() -> Self {
        Services([None; SERVICES.len()])
    }

    pub fn set(&mut self, service: Service, handler: ServiceHandler) {
        self.0[service.slot()] = Some(handler);
    }

    pub fn get(&self, service: Service) -> Option<ServiceHandler> {
        self.0[service.slot()]
    }
}

static CONNECTED: RwLock<Services> = RwLock::new(Services::empty());

/// A family's owner connects its handler (a later one replaces it).
pub fn connect(service: Service, handler: ServiceHandler) {
    CONNECTED.write().unwrap_or_else(|poison| poison.into_inner()).set(service, handler);
}

pub fn connected() -> Services {
    *CONNECTED.read().unwrap_or_else(|poison| poison.into_inner())
}

/// `SandboxRefusal`: `{ok: false, code, error, fix?}`.
pub fn refusal(code: &str, error: String, fix: Option<&str>) -> Value {
    let mut out = json!({"ok": false, "code": code, "error": error});
    if let Some(fix) = fix {
        out["fix"] = fix.into();
    }
    out
}

/// One dashboard call through the connected handlers.
pub async fn call(api: Arc<Api>, name: &str, args: Fields, caller: Caller) -> Value {
    call_in(&connected(), api, name, args, caller).await
}

/// One dashboard call through `services` (tests hand their own).
pub async fn call_in(services: &Services, api: Arc<Api>, name: &str, args: Fields, caller: Caller) -> Value {
    let Some(method) = find(name) else {
        return refusal("invalid", format!("unknown sandbox panel method '{name}'"), None);
    };
    if caller == Caller::Remote {
        let what = if method.access == Access::Write { "change" } else { "read" };
        return refusal("forbidden", format!("'{name}' is this PC's only: a remote caller may not {what} this PC's sandboxes; nothing ran."), Some("Open the Sandbox tab in Ducky on this PC."));
    }
    match services.get(method.service) {
        Some(handler) => handler(api, method.name, args).await,
        None => {
            let mut out = refusal("unsupported", format!("'{name}' is not available in this Ducky yet; nothing ran."), Some("Update Ducky; this part of the Sandbox tab comes with a newer version."));
            out["unavailable"] = true.into();
            out
        }
    }
}

/// The dashboard's panel methods, this PC's alone (`OFF_PC_DENY`).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:literal,)*) => {
            HashMap::from([$(($name, Method { run: |api, args| Box::pin(async move { Ok(call(api, $name, args, Caller::Local).await) }), reach: Reach::ThisPc }),)*])
        };
    }
    table! {
        "sandbox_overview",
        "sandbox_rows",
        "sandbox_settings_get",
        "sandbox_settings_set",
        "sandbox_checks",
        "sandbox_logs",
        "sandbox_terminals",
        "sandbox_metrics",
        "sandbox_action",
        "sandbox_preview",
        "sandbox_transfer",
        "sandbox_backup",
        "sandbox_backups",
        "sandbox_restore",
        "sandbox_inspect",
        "sandbox_jobs",
        "sandbox_revisions",
        "sandbox_recovery",
        "sandbox_recover",
        "sandbox_change_compare",
        "sandbox_change_propose",
        "sandbox_change_apply",
        "sandbox_change_undo",
    }
}

// ── the last-healthy comparison (S8.52) ─────────────────────────────────────

/// What the four `sandbox_change_*` methods need from their owners. `changes.rs` itself
/// never writes: a fix goes through `write` after the recheck.
#[derive(Clone, Copy)]
pub struct ChangeHooks {
    /// `(project, service)` -> the owning chat and the service's state now, from its row.
    pub current: fn(&str, &str) -> Option<(String, Snapshot)>,
    /// `(owner, spec)`: a new cap fits that chat's budget.
    pub fits: fn(&str, &Spec) -> Result<(), String>,
    /// `(owner, project, service, field, spec)`: `cap` through the limits service, `image`
    /// through the image runner.
    pub write: fn(&str, &str, &str, &str, &Spec) -> Result<(), String>,
    /// `(owner, project, service)`: one run of the readiness probe and matched workload.
    pub probe: fn(&str, &str, &str) -> Option<Probe>,
}

static CHANGE_HOOKS: RwLock<Option<ChangeHooks>> = RwLock::new(None);

/// Connects the Changes family; until then its methods answer `unsupported`.
pub fn connect_changes(hooks: ChangeHooks) {
    *CHANGE_HOOKS.write().unwrap_or_else(|poison| poison.into_inner()) = Some(hooks);
    connect(Service::Changes, changes_handler);
}

fn changes_handler(_api: Arc<Api>, name: &'static str, args: Fields) -> Reply {
    Box::pin(async move {
        let Some(hooks) = *CHANGE_HOOKS.read().unwrap_or_else(|poison| poison.into_inner()) else {
            return refusal("unsupported", format!("'{name}' is not available in this Ducky yet; nothing ran."), None);
        };
        // The writers run podman: off the async threads.
        tokio::task::spawn_blocking(move || change_answer(&hooks, changes::recovery(), name, &args))
            .await
            .unwrap_or_else(|error| refusal("invalid", format!("'{name}' stopped: {error}"), None))
    })
}

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

/// `changes.rs`'s `code: sentence` errors as `SandboxRefusal`s.
fn change_refusal(error: String) -> Value {
    if error.starts_with("These events belong to another chat") {
        return refusal("forbidden", error, None);
    }
    let code = match error.split_once(':') {
        Some(("bad_argument", _)) => "invalid",
        Some((code, _)) if !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c == '_') => code,
        _ => "invalid",
    };
    refusal(code, error.clone(), None)
}

fn ok(mut out: Value) -> Value {
    if let Some(map) = out.as_object_mut() {
        map.insert("ok".into(), true.into());
    }
    out
}

/// Which writer a spec change needs.
fn field_of(from: &Spec, to: &Spec) -> &'static str {
    if from.image != to.image { "image" } else { "cap" }
}

/// One `sandbox_change_*` call. `chat_id` (an agent asking through the panel) reads as that
/// chat; the tab itself reads every owner's.
fn change_answer(hooks: &ChangeHooks, recovery: &Recovery, name: &str, args: &Fields) -> Value {
    let (project, service, chat) = (arg(args, "project"), arg(args, "service"), arg(args, "chat_id"));
    if project.is_empty() || service.is_empty() {
        return refusal("invalid", "project and service are required.".into(), None);
    }
    let reader = if chat.is_empty() { Reader::Ui } else { Reader::Agent(&chat) };
    let Some((owner, current)) = (hooks.current)(&project, &service) else {
        return refusal("not_found", format!("No service '{service}' in project '{project}'."), None);
    };
    let result = match name {
        "sandbox_change_compare" => {
            let diagnosis = crate::sandbox::events::store().diagnose(reader, &owner, &project, &service);
            diagnosis.and_then(|diagnosis| recovery.compare(reader, &owner, &project, &service, &current, &diagnosis))
        }
        "sandbox_change_propose" => recovery.propose(reader, &owner, &project, &service, &current, &arg(args, "field")),
        "sandbox_change_apply" => {
            let id = args.get("preview_id").and_then(Value::as_u64).unwrap_or(0);
            let revision = arg(args, "revision");
            if !revision.is_empty() && revision != current.revision {
                return refusal("stale_preview", "stale_preview: the service's revision changed since the preview; make a new one.".into(), None);
            }
            let before = (hooks.probe)(&owner, &project, &service);
            recovery.apply(reader, &owner, &project, &service, id, &current, |to| (hooks.fits)(&owner, to)).and_then(|to| {
                (hooks.write)(&owner, &project, &service, field_of(&current.spec, &to), &to)?;
                let after = (hooks.probe)(&owner, &project, &service);
                Ok(match (before, after) {
                    (Some(before), Some(after)) => json!({"spec": to, "result": changes::verdict(&before, &after)}),
                    _ => json!({"spec": to, "result": {"verdict": "inconclusive", "why": "No probe to compare."}}),
                })
            })
        }
        "sandbox_change_undo" => recovery.undo(reader, &owner, &project, &service, |prior| (hooks.fits)(&owner, prior)).and_then(|prior| {
            // ponytail: a failed write here drops the undo entry; the prior spec is in the error for a retry by hand.
            (hooks.write)(&owner, &project, &service, field_of(&current.spec, &prior), &prior).map_err(|error| format!("{error} (prior spec: {})", json!(prior)))?;
            Ok(json!({"spec": prior}))
        }),
        _ => Err(format!("bad_argument: no change method {name}")),
    };
    match result {
        Ok(out) => ok(out),
        Err(error) => change_refusal(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn api() -> Arc<Api> {
        let base = std::env::temp_dir().join(format!("ducky-box-panel-{}", crate::api::uuid4()));
        Api::new(Arc::new(crate::store::http::Repos::new(base)), HashMap::new())
    }

    static ROWS_RAN: AtomicUsize = AtomicUsize::new(0);
    static BACKUPS_RAN: AtomicUsize = AtomicUsize::new(0);

    fn rows(_api: Arc<Api>, name: &'static str, _args: Fields) -> Reply {
        ROWS_RAN.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { json!({"ok": true, "generation": 3, "method": name, "items": [], "next_cursor": null}) })
    }

    fn backups(_api: Arc<Api>, _name: &'static str, _args: Fields) -> Reply {
        BACKUPS_RAN.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { json!({"ok": true, "generation": 4}) })
    }

    #[test]
    fn the_table_names_each_method_once_and_every_family_has_a_method() {
        let names: HashSet<&str> = names().collect();
        assert_eq!(names.len(), CATALOG.len(), "a method is listed twice");
        assert_eq!(names, methods().keys().copied().collect::<HashSet<_>>(), "methods() and CATALOG differ");
        for service in SERVICES {
            assert!(CATALOG.iter().any(|m| m.service == service), "{service:?} has no method");
        }
        assert!(methods().values().all(|m| m.reach == Reach::ThisPc), "a dashboard method is reachable off this PC");
        let writes: HashSet<&str> = CATALOG.iter().filter(|m| m.access == Access::Write).map(|m| m.name).collect();
        assert_eq!(writes, HashSet::from(["sandbox_settings_set", "sandbox_action", "sandbox_transfer", "sandbox_backup", "sandbox_restore", "sandbox_recover", "sandbox_change_apply", "sandbox_change_undo"]));
        assert_eq!(find("sandbox_restore").map(|m| m.params), Some(&["backup_id", "generation"][..]));
    }

    #[tokio::test]
    async fn a_local_read_reaches_its_family_handler() {
        let mut services = Services::empty();
        services.set(Service::Rows, rows);
        let before = ROWS_RAN.load(Ordering::SeqCst);
        let out = call_in(&services, api(), "sandbox_rows", Fields::new(), Caller::Local).await;
        assert_eq!(out["ok"], true);
        assert_eq!(out["method"], "sandbox_rows");
        assert_eq!(ROWS_RAN.load(Ordering::SeqCst), before + 1);
    }

    #[tokio::test]
    async fn a_remote_write_is_refused_before_its_handler_runs() {
        let mut services = Services::empty();
        services.set(Service::Backups, backups);
        let before = BACKUPS_RAN.load(Ordering::SeqCst);
        let args = Fields::from_iter([("backup_id".to_string(), json!("b1")), ("generation".to_string(), json!(4))]);
        let out = call_in(&services, api(), "sandbox_restore", args, Caller::Remote).await;
        assert_eq!(out["ok"], false);
        assert_eq!(out["code"], "forbidden");
        assert!(out["fix"].is_string());
        // A remote read is refused too: nothing of this PC's sandboxes leaves it.
        let out = call_in(&services, api(), "sandbox_backups", Fields::new(), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden");
        assert_eq!(BACKUPS_RAN.load(Ordering::SeqCst), before, "a remote caller ran a handler");
    }

    #[tokio::test]
    async fn an_unconnected_restore_is_unavailable_and_changes_nothing() {
        let mut services = Services::empty();
        services.set(Service::Rows, rows);
        let (rows_before, backups_before) = (ROWS_RAN.load(Ordering::SeqCst), BACKUPS_RAN.load(Ordering::SeqCst));
        for name in ["sandbox_restore", "sandbox_action"] {
            let out = call_in(&services, api(), name, Fields::new(), Caller::Local).await;
            assert_eq!(out["ok"], false, "{name}: {out}");
            assert_eq!(out["code"], "unsupported");
            assert_eq!(out["unavailable"], true);
        }
        assert_eq!(ROWS_RAN.load(Ordering::SeqCst), rows_before, "another family's handler ran");
        assert_eq!(BACKUPS_RAN.load(Ordering::SeqCst), backups_before);
    }

    #[tokio::test]
    async fn an_unknown_method_is_invalid() {
        let out = call_in(&Services::empty(), api(), "sandbox_wipe_disk", Fields::new(), Caller::Local).await;
        assert_eq!(out["code"], "invalid");
    }

    #[tokio::test]
    async fn the_registered_method_runs_the_adapter_locally() {
        // Nothing connects Recovery in this crate, so the registered method answers unavailable.
        let method = methods().remove("sandbox_recover").expect("registered");
        let out = (method.run)(api(), Fields::new()).await.expect("an answer, not an error");
        assert_eq!(out["code"], "unsupported");
    }

    // ── sandbox_change_* fixtures: owner "chat-a", service names unique per test ──

    static WRITES: std::sync::Mutex<Vec<(String, String, Spec)>> = std::sync::Mutex::new(Vec::new());

    fn spec(memory_mb: u64) -> Spec {
        Spec { image: "api:1".into(), memory_mb, cpus: 1.0 }
    }

    fn snapshot(revision: &str, memory_mb: u64) -> Snapshot {
        Snapshot { revision: revision.into(), spec: spec(memory_mb), health: "ok".into(), ..Snapshot::default() }
    }

    fn hooks() -> ChangeHooks {
        ChangeHooks {
            // The service is at 256 MB on revision r1 now.
            current: |_project, _service| Some(("chat-a".into(), snapshot("r1", 256))),
            fits: |_owner, _spec| Ok(()),
            write: |_owner, _project, service, field, spec| {
                WRITES.lock().unwrap().push((service.into(), field.into(), spec.clone()));
                Ok(())
            },
            probe: |_owner, _project, _service| None,
        }
    }

    fn writes_for(service: &str) -> Vec<(String, Spec)> {
        WRITES.lock().unwrap().iter().filter(|(s, _, _)| s == service).map(|(_, f, spec)| (f.clone(), spec.clone())).collect()
    }

    fn args(pairs: &[(&str, Value)]) -> Fields {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[test]
    fn compare_without_a_baseline_is_insufficient_evidence() {
        let out = change_answer(&hooks(), &Recovery::default(), "sandbox_change_compare", &args(&[("project", json!("p")), ("service", json!("cmp-api"))]));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["verdict"], "insufficient_evidence");
    }

    #[test]
    fn a_stale_preview_is_refused_and_writes_nothing() {
        let recovery = Recovery::default();
        recovery.save_healthy("chat-a", "p", "stale-api", snapshot("r0", 512));
        let at = |extra: &[(&str, Value)]| args(&[&[("project", json!("p")), ("service", json!("stale-api"))][..], extra].concat());
        let preview = change_answer(&hooks(), &recovery, "sandbox_change_propose", &at(&[("field", json!("cap"))]));
        assert_eq!(preview["writes"], false, "{preview}");
        let id = preview["preview"]["id"].as_u64().unwrap();
        // A preview id that is not the current one.
        let out = change_answer(&hooks(), &recovery, "sandbox_change_apply", &at(&[("preview_id", json!(id + 7))]));
        assert_eq!(out["code"], "stale_preview", "{out}");
        // The revision moved on since the preview.
        let out = change_answer(&hooks(), &recovery, "sandbox_change_apply", &at(&[("preview_id", json!(id)), ("revision", json!("r2"))]));
        assert_eq!(out["code"], "stale_preview", "{out}");
        assert!(writes_for("stale-api").is_empty(), "a stale preview wrote");
    }

    #[test]
    fn another_chats_agent_is_refused() {
        let recovery = Recovery::default();
        recovery.save_healthy("chat-a", "p", "other-api", snapshot("r0", 512));
        for name in ["sandbox_change_compare", "sandbox_change_propose", "sandbox_change_apply", "sandbox_change_undo"] {
            let out = change_answer(&hooks(), &recovery, name, &args(&[("project", json!("p")), ("service", json!("other-api")), ("field", json!("cap")), ("preview_id", json!(1)), ("chat_id", json!("chat-b"))]));
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(writes_for("other-api").is_empty());
    }

    #[test]
    fn undo_writes_the_prior_spec() {
        let recovery = Recovery::default();
        recovery.save_healthy("chat-a", "p", "undo-api", snapshot("r0", 512));
        let at = |extra: &[(&str, Value)]| args(&[&[("project", json!("p")), ("service", json!("undo-api"))][..], extra].concat());
        let preview = change_answer(&hooks(), &recovery, "sandbox_change_propose", &at(&[("field", json!("cap"))]));
        let id = preview["preview"]["id"].as_u64().unwrap();
        let applied = change_answer(&hooks(), &recovery, "sandbox_change_apply", &at(&[("preview_id", json!(id)), ("revision", json!("r1"))]));
        assert_eq!(applied["ok"], true, "{applied}");
        assert_eq!(applied["result"]["verdict"], "inconclusive", "no probe to compare");
        let undone = change_answer(&hooks(), &recovery, "sandbox_change_undo", &at(&[]));
        assert_eq!(undone["ok"], true, "{undone}");
        assert_eq!(writes_for("undo-api"), vec![("cap".to_string(), spec(512)), ("cap".to_string(), spec(256))]);
    }
}
