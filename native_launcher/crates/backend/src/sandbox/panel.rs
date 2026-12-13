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
}

pub const SERVICES: [Service; 15] = [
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
pub static CATALOG: [PanelMethod; 19] = catalog! {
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
        assert_eq!(writes, HashSet::from(["sandbox_settings_set", "sandbox_action", "sandbox_transfer", "sandbox_backup", "sandbox_restore", "sandbox_recover"]));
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
}
