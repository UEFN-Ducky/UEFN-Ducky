//! The Sandbox tab's local panel methods: every `sandbox_*`, `walls_*` and `wsl_*` name in
//! `api_contract.json` but the seven legacy ones `sandbox::methods()` keeps (`sandbox_apps`,
//! `sandbox_call`, …), plus S8.52's `sandbox_change_*`. One narrow adapter the tab registers
//! through, so a backend service that is not ready yet never blocks the whole tab.
//!
//! Every method belongs to one service family ([`Service`]) with one handler slot. Each slot
//! starts on [`builtin`], which serves the methods whose backend is on main and answers the
//! rest with the typed `unsupported` refusal (never a made-up reply); an owner can replace a
//! family with [`connect`]. Every method is this PC's alone: a remote caller (Remote View, a
//! phone, an agent route) is refused before any handler runs, reads and writes alike.
//!
//! `panel_rest::workspace::remote_deny_methods` lists these names; `sandbox::methods()` adds
//! [`methods`] to the API.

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
    /// Image preview, transfer and removal, registries, new containers.
    Images,
    Builds,
    Kube,
    Compose,
    Storage,
    Rules,
    Limits,
    /// The person's own clicks: turn on or update WSL, AppArmor, local access.
    Walls,
}

pub const SERVICES: [Service; 24] = [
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
    Service::Images,
    Service::Builds,
    Service::Kube,
    Service::Compose,
    Service::Storage,
    Service::Rules,
    Service::Limits,
    Service::Walls,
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

/// One list makes both [`CATALOG`] and [`methods`], so they can't drift apart.
macro_rules! catalog {
    ($($name:literal => $service:ident, $access:ident, [$($param:literal),*];)*) => {
        /// Every method this adapter registers, with its `api_contract.json` parameters.
        pub static CATALOG: &[PanelMethod] = &[$(PanelMethod { name: $name, service: Service::$service, access: Access::$access, params: &[$($param),*] },)*];

        /// The tab's panel methods, this PC's alone (`OFF_PC_DENY`).
        pub fn methods() -> HashMap<&'static str, Method> {
            HashMap::from([$(($name, Method { run: |api, args| Box::pin(async move { Ok(call(api, $name, args, Caller::Local).await) }), reach: Reach::ThisPc }),)*])
        }
    };
}

catalog! {
    "sandbox_overview" => Overview, Read, [];
    "sandbox_rows" => Rows, Read, ["cursor=''", "limit=100", "kind=''"];
    "sandbox_settings_get" => Settings, Read, [];
    "sandbox_settings_set" => Settings, Write, ["settings", "generation"];
    "sandbox_set_budget" => Settings, Write, ["patch"];
    "sandbox_vm_remove" => Settings, Write, [];
    "sandbox_vm_start" => Settings, Write, [];
    "sandbox_vm_stop" => Settings, Write, [];
    "sandbox_checks" => Checks, Read, [];
    "sandbox_check" => Checks, Write, ["mode"];
    "sandbox_check_result" => Checks, Read, ["id"];
    "sandbox_logs" => Logs, Read, ["row_id", "cursor=''", "limit=500", "since=''", "until=''"];
    "sandbox_timeline" => Logs, Read, ["job_id", "filter=None"];
    "sandbox_diagnostic_preview" => Logs, Read, [];
    "sandbox_terminals" => Terminals, Read, ["row_id=''"];
    "sandbox_shell" => Terminals, Write, ["row_id", "options=None"];
    "sandbox_metrics" => Metrics, Read, ["row_ids", "since=0", "range=''"];
    "sandbox_pods" => Metrics, Read, ["row_id"];
    "sandbox_action" => Actions, Write, ["row_id", "action", "generation"];
    "sandbox_stop_container" => Actions, Write, ["conv_id", "name"];
    "sandbox_preview" => Preview, Read, ["row_id"];
    "sandbox_transfer" => Transfer, Write, ["row_id", "direction", "host_path", "guest_path", "replace=False", "chat_id=''"];
    "sandbox_backup" => Backups, Write, ["row_id", "label=''"];
    "sandbox_backups" => Backups, Read, ["row_id", "cursor=''", "chat_id=''"];
    "sandbox_restore" => Backups, Write, ["backup_id", "generation"];
    "sandbox_restore_copy" => Backups, Write, ["backup_id", "target_project", "generation", "chat_id=''"];
    "sandbox_inspect" => Inspect, Read, ["row_id"];
    "sandbox_files" => Inspect, Read, ["row_id", "path"];
    "sandbox_file_open" => Inspect, Read, ["row_id", "path"];
    "sandbox_copy_out" => Inspect, Write, ["row_id", "path", "dry_run=False"];
    "sandbox_jobs" => Jobs, Read, ["cursor=''", "limit=100"];
    "sandbox_job" => Jobs, Read, ["job_id"];
    "sandbox_job_cancel" => Jobs, Write, ["job_id"];
    "sandbox_revisions" => Revisions, Read, ["cursor=''", "limit=100", "project=''", "compare=None"];
    "sandbox_recovery" => Recovery, Read, [];
    "sandbox_recover" => Recovery, Write, ["action", "generation"];
    "sandbox_change_compare" => Changes, Read, ["project", "service"];
    "sandbox_change_propose" => Changes, Read, ["project", "service", "field"];
    "sandbox_change_apply" => Changes, Write, ["project", "service", "preview_id"];
    "sandbox_change_undo" => Changes, Write, ["project", "service"];
    "sandbox_image_preview" => Images, Read, ["ref", "project"];
    "sandbox_image_transfer" => Images, Write, ["req"];
    "sandbox_image_remove" => Images, Write, ["id", "force=False"];
    "sandbox_registry_connect" => Images, Write, ["req"];
    "sandbox_registry_revoke" => Images, Write, ["project", "registry"];
    "sandbox_container_create" => Images, Write, ["spec", "generation"];
    "sandbox_build_history" => Builds, Read, ["cursor=''", "limit=100"];
    "sandbox_build_start" => Builds, Write, ["request", "chat_id=''"];
    "sandbox_build_cancel" => Builds, Write, ["job_id"];
    "sandbox_build_watch" => Builds, Read, ["job_id", "cursor=''"];
    "sandbox_kube_overview" => Kube, Read, ["project=''", "chat_id=''"];
    "sandbox_kube_action" => Kube, Write, ["action", "args", "generation", "chat_id=''"];
    "sandbox_compose_preview" => Compose, Read, ["inputs", "chat_id=''"];
    "sandbox_service_action" => Compose, Write, ["service", "action", "chat_id=''", "project=''", "request_id=''", "generation=0"];
    "sandbox_compose_apply" => Compose, Write, ["token", "chat_id=''"];
    "sandbox_network_join" => Compose, Write, ["row_ids", "generation"];
    "sandbox_network_leave" => Compose, Write, ["row_ids", "generation"];
    "sandbox_processes" => Inspect, Read, ["row_id", "cursor=''", "chat_id=''"];
    "sandbox_clear" => Storage, Write, ["row_ids", "generation"];
    "sandbox_compose_services" => Compose, Read, [];
    "sandbox_compose_files" => Compose, Read, ["chat_id=''"];
    "sandbox_service_publish" => Compose, Write, ["row_ids", "generation"];
    "sandbox_storage_usage" => Storage, Read, [];
    "sandbox_storage_preview" => Storage, Read, [];
    "sandbox_storage_apply" => Storage, Write, ["preview_id", "ids"];
    "sandbox_volumes" => Storage, Read, [];
    "sandbox_volume_remove" => Storage, Write, ["volume_id", "identity", "generation"];
    "sandbox_delete_volumes" => Storage, Write, ["row_ids", "generation"];
    "sandbox_volume_cutover" => Backups, Write, ["volume_id", "copy_id", "generation"];
    "sandbox_volume_attach" => Storage, Write, ["volume", "target", "mode='ro'", "chat_id=''", "path=''"];
    "sandbox_volume_detach" => Storage, Write, ["volume", "target", "chat_id=''"];
    "sandbox_rules" => Rules, Read, ["conv_id"];
    "sandbox_os_get" => Rules, Read, ["chat_id=''"];
    "sandbox_os_set" => Rules, Write, ["os", "chat_id=''"];
    "sandbox_set_limits" => Limits, Write, ["row_id", "limits", "force=False"];
    "sandbox_debug_shell" => Terminals, Write, ["row_id"];
    "sandbox_gpu" => Settings, Write, ["action", "chat_id=''", "project=''"];
    "sandbox_devices" => Settings, Write, ["action", "device=''", "chat_id=''"];
    "sandbox_image_search" => Images, Read, ["query"];
    "sandbox_image_scan" => Images, Write, ["image"];
    "sandbox_image_sbom" => Images, Write, ["image", "save_to=''"];
    "sandbox_image_signature" => Images, Read, ["image"];
    "sandbox_signature_rules" => Images, Write, ["action", "image=''", "identity=''", "chat_id=''"];
    "sandbox_allowed_images" => Images, Write, ["action", "pattern=''", "chat_id=''"];
    "sandbox_base_updates" => Images, Read, ["refresh=False"];
    "sandbox_build_secrets" => Builds, Write, ["action", "name=''", "value=''"];
    "sandbox_build_ssh" => Builds, Write, ["action", "path=''"];
    "sandbox_build_cache" => Builds, Write, ["action", "repo=''", "chat_id=''"];
    "sandbox_watch" => Compose, Write, ["project", "on", "chat_id=''"];
    "sandbox_helm" => Kube, Write, ["action", "args", "chat_id=''"];
    "sandbox_place" => Storage, Write, ["action", "folder=''"];
    "sandbox_vm_disk" => Storage, Write, ["action", "gb=0"];
    "sandbox_sync" => Storage, Write, ["action", "folder=''", "chat_id=''"];
    "sandbox_project_move" => Backups, Write, ["action", "project", "target=''"];
    "sandbox_schedule" => Settings, Write, ["action", "rule=None"];
    "sandbox_backup_schedule" => Backups, Write, ["action", "volume_id=''", "rule=None"];
    "sandbox_autostart" => Settings, Write, ["project", "on"];
    "sandbox_net_rules" => Rules, Write, ["action", "rules=None", "chat_id=''"];
    "sandbox_slow_vm" => Settings, Write, ["on=None"];
    "sandbox_own_distro" => Settings, Write, ["action", "distro=''"];
    "sandbox_own_machine" => Settings, Write, ["action", "chat_id=''", "own=False"];
    "sandbox_models" => Settings, Write, ["action", "args=None"];
    "sandbox_vm_migrate" => Settings, Write, [];
    "sandbox_all_logs" => Logs, Read, ["cursor=''", "limit=500", "filter=None"];
    "sandbox_log_save" => Logs, Write, ["row_id", "options=None"];
    "sandbox_file_write" => Inspect, Write, ["row_id", "path", "text", "seen=''"];
    "sandbox_file_delete" => Inspect, Write, ["row_id", "path", "confirm=''"];
    "sandbox_file_mkdir" => Inspect, Write, ["row_id", "path"];
    "sandbox_folder_copy" => Transfer, Write, ["row_id", "direction", "host_path", "guest_path", "confirm=''", "chat_id=''"];
    "sandbox_file_changes" => Inspect, Read, ["row_id"];
    "sandbox_container_state" => Actions, Write, ["row_id", "action", "signal=''"];
    "sandbox_container_rename" => Actions, Write, ["row_id", "name"];
    "sandbox_container_save_image" => Images, Write, ["row_id", "tag", "changes=None"];
    "sandbox_container_edit" => Images, Write, ["row_id", "spec", "generation"];
    "sandbox_run_line" => Images, Read, ["line"];
    "sandbox_env_file" => Images, Read, ["path", "chat_id=''"];
    "sandbox_volume_create" => Storage, Write, ["name", "project", "chat_id=''", "note=''"];
    "sandbox_volume_clone" => Storage, Write, ["volume_id", "name"];
    "sandbox_volume_empty" => Storage, Write, ["volume_id", "identity", "backup=True"];
    "sandbox_volume_files" => Storage, Read, ["volume_id", "path=''", "action=''", "text=''", "seen=''"];
    "sandbox_volume_export" => Storage, Write, ["volume_id"];
    "sandbox_volume_import" => Storage, Write, ["volume_id", "identity"];
    "sandbox_image_detail" => Images, Read, ["image"];
    "sandbox_image_tag" => Images, Write, ["action", "image", "tag=''"];
    "sandbox_build_insight" => Builds, Read, ["job_id"];
    "sandbox_build_check" => Builds, Read, ["request"];
    "sandbox_bake" => Builds, Write, ["action", "request"];
    "sandbox_stack_job" => Compose, Write, ["project", "service", "command", "chat_id=''", "start_needed=False"];
    "sandbox_stack_jobs" => Compose, Write, ["action", "project", "job=''", "chat_id=''"];
    "sandbox_stack_scale" => Compose, Write, ["project", "service", "copies", "chat_id=''"];
    "sandbox_init_project" => Compose, Write, ["action", "chat_id=''", "choices=None"];
    "sandbox_compose_kube" => Compose, Write, ["project", "chat_id=''"];
    "sandbox_cluster_options" => Kube, Write, ["action", "options=None", "chat_id=''"];
    "sandbox_cluster_forward" => Kube, Write, ["action", "target=''", "chat_id=''"];
    "sandbox_kubeconfig" => Kube, Write, ["action", "chat_id=''"];
    "sandbox_network_edit" => Compose, Write, ["action", "network", "options=None"];
    "sandbox_proxy" => Settings, Write, ["action", "values=None"];
    "sandbox_certs" => Settings, Write, ["action", "id=''"];
    "sandbox_mirrors" => Settings, Write, ["action", "values=None"];
    "sandbox_open_port" => Compose, Write, ["action", "row_id", "port=0"];
    "sandbox_usage" => Metrics, Read, ["range=''"];
    "sandbox_notices" => Logs, Write, ["action", "values=None"];
    "sandbox_diagnostics_save" => Logs, Write, ["parts"];
    "sandbox_templates" => Storage, Write, ["action", "args=None", "chat_id=''"];
    "sandbox_kit" => Settings, Write, ["action", "args=None", "chat_id=''"];
    "sandbox_snapshots" => Backups, Write, ["action", "id=''", "label=''"];
    "sandbox_keys" => Rules, Write, ["action", "args=None", "chat_id=''"];
    "sandbox_connections" => Rules, Read, ["chat_id=''", "cursor=''", "check=''"];
    "sandbox_extra_folders" => Rules, Write, ["action", "folder=''", "chat_id=''"];
    "sandbox_env" => Rules, Write, ["action", "args=None", "chat_id=''"];
    "sandbox_run_files" => Rules, Read, ["chat_id=''"];
    "sandbox_runtimes" => Settings, Write, ["action", "language=''", "version=''"];
    "sandbox_devcontainer" => Settings, Write, ["action", "args=None", "chat_id=''"];
    "sandbox_engine_door" => Settings, Write, ["action"];
    "sandbox_ssh_door" => Settings, Write, ["action", "chat_id=''"];
    "sandbox_health" => Checks, Read, [];
    "sandbox_reset" => Settings, Write, ["action"];
    "walls_enable_wsl" => Walls, Write, [];
    "walls_update_wsl" => Walls, Write, [];
    "wsl_open_settings" => Walls, Write, [];
    "walls_allow_apparmor" => Walls, Write, [];
    "walls_allow_local" => Walls, Write, ["conv_id", "on"];
}

/// The methods this file serves itself; every other served one is in the `SERVED` list of its
/// area under `sandbox/tab/` ([`serves`] joins them).
pub const SERVED: &[&str] = &["sandbox_change_compare", "sandbox_change_propose", "sandbox_change_apply", "sandbox_change_undo"];

/// Does [`builtin`] serve this method, here or in an area file?
pub fn serves(name: &str) -> bool {
    SERVED.contains(&name) || crate::sandbox::tab::serves(name)
}

/// Catalog names `sandbox::methods()` serves itself (its own handler wins over ours).
pub const SERVED_ELSEWHERE: &[&str] = &["walls_allow_local"];

/// Catalog names that answer `unsupported` in production today, with what is missing and
/// where. A name served through a hook nobody connects in `sandbox/mod.rs` is listed too.
/// Every catalog name is in exactly one of [`SERVED`], [`SERVED_ELSEWHERE`] and this list.
pub const UNSERVED: &[(&str, &str)] = &[];

pub fn find(name: &str) -> Option<&'static PanelMethod> {
    CATALOG.iter().find(|method| method.name == name)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    CATALOG.iter().map(|method| method.name)
}

/// The handler slots, one per family; `None` = not connected.
#[derive(Clone, Copy, Default)]
pub struct Services([Option<ServiceHandler>; SERVICES.len()]);

impl Services {
    pub const fn empty() -> Self {
        Services([None; SERVICES.len()])
    }

    /// Every family on [`builtin`].
    pub const fn builtin() -> Self {
        Services([Some(builtin as ServiceHandler); SERVICES.len()])
    }

    pub fn set(&mut self, service: Service, handler: ServiceHandler) {
        self.0[service.slot()] = Some(handler);
    }

    pub fn get(&self, service: Service) -> Option<ServiceHandler> {
        self.0[service.slot()]
    }
}

static CONNECTED: RwLock<Services> = RwLock::new(Services::builtin());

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

/// A method whose service is not on this build: nothing ran.
pub fn unsupported(name: &str) -> Value {
    let mut out = refusal("unsupported", format!("'{name}' is not available in this Ducky yet; nothing ran."), Some("Update Ducky; this part of the Sandbox tab comes with a newer version."));
    out["unavailable"] = true.into();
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
    if let Some(why) = later_method(name) {
        return refusal("unsupported", why.to_string(), None);
    }
    match services.get(method.service) {
        Some(handler) => handler(api, method.name, args).await,
        None => unsupported(name),
    }
}

/// The tab's methods for what this version leaves out (`vm::not_in_this_version`): each
/// answers the feature's one sentence before any handler runs. The OS choice is refused where
/// it is saved (`level::choose_os`), so going back to this PC still works.
pub(super) fn later_method(name: &str) -> Option<&'static str> {
    use crate::sandbox::vm::{not_in_this_version, Later};
    match name {
        "sandbox_compose_preview" | "sandbox_compose_apply" => not_in_this_version(Later::Stacks),
        "sandbox_kube_action" => not_in_this_version(Later::Cluster),
        _ => None,
    }
}

// ── the built-in handler: the services on main ──────────────────────────────

pub(super) fn no_engine() -> Value {
    refusal("disconnected", "No container engine is set up on this PC yet.".into(), Some("Open the Sandbox tab's Linux setup."))
}

pub(super) fn limit(args: &Fields, default: usize) -> usize {
    args.get("limit").and_then(Value::as_u64).map_or(default, |n| n as usize)
}

/// Asks the area files (`sandbox::tab`) first, then serves [`SERVED`]; the rest of the catalog
/// answers [`unsupported`]. Only reached by a local caller ([`call_in`] refuses a remote one first).
fn builtin(api: Arc<Api>, name: &'static str, args: Fields) -> Reply {
    use crate::sandbox::tab;
    Box::pin(async move {
        if tab::serves(name) {
            return tab::answer(api, name, args).await;
        }
        match name {
            n if n.starts_with("sandbox_change_") => changes_handler(api, name, args).await,
            _ => unsupported(name),
        }
    })
}

/// A change only the person's own click on this PC may make (`this_pc`, the check
/// `wsl::LocalClick` holds): an agent or remote caller is refused and `run` never starts.
pub(super) fn local_only(this_pc: bool, what: &str, run: impl FnOnce() -> Value) -> Value {
    match crate::sandbox::wsl::LocalClick::from_panel(this_pc) {
        Ok(_) => run(),
        Err(_) => refusal("forbidden", format!("Only your own click in Ducky on this PC can {what}; nothing ran."), None),
    }
}

// ── what several areas share: a row, its click, the call's fields ─────────────────

use crate::sandbox::inventory::{Inventory, Row};

/// The row the tab names, from the inventory (never from the caller's text).
pub(super) fn find_row(inv: &Inventory, row_id: &str) -> Option<Row> {
    inv.snapshots().into_iter().flat_map(|snapshot| snapshot.rows).find(|row| row.id == row_id)
}

/// The `sandbox.images` word a click counts under (S8.18b, `actions::COUNT_*`); None for
/// anything else, and for a click that never ran (`unavailable`).
pub(super) fn count_word(name: &str, answer: &Value) -> Option<&'static str> {
    if answer["unavailable"] == true {
        return None;
    }
    match (name, answer["action"].as_str()) {
        ("sandbox_image_remove", _) => Some("image_remove"),
        ("sandbox_action", Some("start")) => Some("start"),
        ("sandbox_action", Some("delete")) => Some("remove"),
        _ => None,
    }
}

/// S8.18's clicks: `(method, args) -> answer` for `sandbox_action` (`start` / `delete`),
/// `sandbox_image_remove`, `sandbox_vm_start` and `sandbox_vm_stop`. It runs off the async
/// threads (each runs podman) and only for a local caller. `sandbox::actions` holds them, but
/// `sandbox/mod.rs` doesn't declare it yet; its owner connects them here (see notes for the
/// adapter: `actions::start_container` / `remove_container` / `image_remove` / `vm_start` /
/// `vm_stop` with `LocalClick::from_panel(true)`).
pub type RowActions = fn(&'static str, Fields) -> Value;

static ROW_ACTIONS: RwLock<Option<RowActions>> = RwLock::new(None);

pub fn connect_row_actions(run: RowActions) {
    *ROW_ACTIONS.write().unwrap_or_else(|poison| poison.into_inner()) = Some(run);
}

/// One click through the connected [`RowActions`]; the answer carries `action` for [`count_word`].
pub(super) async fn row_action(name: &'static str, args: Fields) -> Value {
    let Some(run) = *ROW_ACTIONS.read().unwrap_or_else(|poison| poison.into_inner()) else {
        return unsupported(name);
    };
    let action = arg(&args, "action");
    let mut done = tokio::task::spawn_blocking(move || run(name, args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    if let Some(map) = done.as_object_mut() {
        map.insert("action".into(), action.into());
    }
    done
}

/// A text field of the call, or of the object the page nests it in (`request`, `req`, `args`).
pub(super) fn pick(args: &Fields, key: &str) -> String {
    let top = arg(args, key);
    if !top.is_empty() {
        return top;
    }
    ["request", "req", "args"].iter().filter_map(|nest| args.get(*nest).and_then(Value::as_object)).map(|inner| arg(inner, key)).find(|v| !v.is_empty()).unwrap_or_default()
}

/// The asking chat (`chat_id`, else `conv_id`), or "".
pub(super) fn asking_chat(args: &Fields) -> String {
    [pick(args, "chat_id"), pick(args, "conv_id")].into_iter().find(|c| !c.is_empty()).unwrap_or_default()
}

/// `events::Event.at` (`%Y-%m-%dT%H:%M:%SZ`) in ms since 1970.
pub(crate) fn utc_ms(at: &str) -> u64 {
    let n = |r: std::ops::Range<usize>| at.get(r).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let (y, m, d) = (n(0..4), n(5..7), n(8..10));
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + d - 1;
    let days = era * 146_097 + doe - 719_468;
    ((days * 86_400 + n(11..13) * 3600 + n(14..16) * 60 + n(17..19)) * 1000).max(0) as u64
}

/// `tools.rs` runs its backups through the same Podman.
pub(crate) use crate::sandbox::tab::data::podman_io;

/// The tab's row `generation`: the number `sandbox_rows` answered (`rows::generation`, the
/// newest change to the rows). The snapshots' revision moved on every listing, so a
/// network join or clear was refused as stale while stacks ran.
pub(super) fn rows_generation(inv: Option<&Inventory>) -> u64 {
    crate::sandbox::rows::generation(inv)
}

pub(super) fn stale_rows() -> Value {
    refusal("stale_generation", "The Sandbox tab's rows changed since you picked them; nothing ran.".into(), Some("Look at the rows again, then retry."))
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
}

fn changes_handler(_api: Arc<Api>, name: &'static str, args: Fields) -> Reply {
    Box::pin(async move {
        let Some(hooks) = *CHANGE_HOOKS.read().unwrap_or_else(|poison| poison.into_inner()) else {
            return unsupported(name);
        };
        // The writers run podman: off the async threads.
        tokio::task::spawn_blocking(move || change_answer(&hooks, changes::recovery(), name, &args))
            .await
            .unwrap_or_else(|error| refusal("invalid", format!("'{name}' stopped: {error}"), None))
    })
}

pub(super) fn arg(args: &Fields, key: &str) -> String {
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

/// `ok: true` on a success answer; an answer that already says `ok` keeps it.
pub(super) fn ok(mut out: Value) -> Value {
    if let Some(map) = out.as_object_mut() {
        map.entry("ok").or_insert(true.into());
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

/// The helpers here (`api`, `fields`, `container`, `scratch`, `body_in`) serve the area files' tests too.
#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    pub fn api() -> Arc<Api> {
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
        let access = |name| find(name).map(|m| m.access);
        for write in ["sandbox_restore", "sandbox_set_budget", "sandbox_change_apply", "walls_update_wsl", "sandbox_kube_action", "sandbox_storage_apply"] {
            assert_eq!(access(write), Some(Access::Write), "{write}");
        }
        for read in ["sandbox_rows", "sandbox_rules", "sandbox_check_result", "sandbox_change_propose", "sandbox_kube_overview"] {
            assert_eq!(access(read), Some(Access::Read), "{read}");
        }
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

    /// The seven `sandbox::methods()` keeps; everything else in the contract is this table's.
    const LEGACY: [&str; 7] = ["sandbox_apps", "sandbox_call", "sandbox_delete", "sandbox_open_folder", "sandbox_relaunch", "sandbox_status", "sandbox_stop_program"];

    #[test]
    fn compose_preview_and_apply_take_the_chat_as_a_second_argument() {
        assert_eq!(find("sandbox_compose_preview").map(|m| m.params), Some(&["inputs", "chat_id=''"][..]));
        assert_eq!(find("sandbox_compose_apply").map(|m| m.params), Some(&["token", "chat_id=''"][..]));
    }

    #[test]
    fn the_catalog_matches_api_contract() {
        let contract: Map<String, Value> = serde_json::from_str(include_str!("../../../../../ducky_app/frontend/ui_web/api_contract.json")).expect("api_contract.json");
        let ours = |name: &str| name.starts_with("sandbox_") || name.starts_with("walls_") || name.starts_with("wsl_");
        for (name, params) in contract.iter().filter(|(name, _)| ours(name) && !LEGACY.contains(&name.as_str())) {
            let method = find(name).unwrap_or_else(|| panic!("{name} is in api_contract.json but has no handler slot here"));
            let params: Vec<&str> = params.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            assert_eq!(method.params, &params[..], "{name}'s params differ from api_contract.json");
        }
        for method in CATALOG {
            // ponytail: S8.52's `sandbox_change_*` and S8.18's VM start/stop wait for their
            // contract entries (api-types' generator).
            if !method.name.starts_with("sandbox_change_") && !method.name.starts_with("sandbox_vm_st") && !method.name.starts_with("sandbox_volume") && !["sandbox_delete_volumes", "sandbox_compose_apply", "sandbox_compose_services", "sandbox_service_publish", "sandbox_network_join", "sandbox_network_leave", "sandbox_processes", "sandbox_clear", "sandbox_os_get", "sandbox_os_set"].contains(&method.name) {
                assert!(contract.contains_key(method.name), "{} is served but not in api_contract.json", method.name);
            }
        }
    }

    #[tokio::test]
    async fn every_catalog_method_has_a_handler() {
        let services = connected();
        for method in CATALOG {
            assert!(services.get(method.service).is_some(), "{} has no handler", method.name);
        }
        for name in SERVED.iter().copied().chain(crate::sandbox::tab::served()) {
            assert!(find(name).is_some(), "{name} is served but not in the catalog");
        }
        // The rest answer the typed refusal and run nothing (the served ones are not run
        // here: they would start a PC check or a WSL prompt).
        for method in CATALOG.iter().filter(|m| !serves(m.name)) {
            let out = builtin(api(), method.name, Fields::new()).await;
            assert_eq!(out["code"], "unsupported", "{}: {out}", method.name);
            assert_eq!(out["unavailable"], true);
        }
    }

    #[tokio::test]
    async fn every_method_refuses_a_remote_caller() {
        // The real handlers are connected: a remote caller still runs none of them.
        for method in CATALOG {
            let out = call(api(), method.name, Fields::new(), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{}: {out}", method.name);
        }
    }

    #[tokio::test]
    async fn a_local_click_reaches_the_served_handler() {
        // An unknown check id is a harmless served read: the PC check's own answer comes back.
        let args = Fields::from_iter([("id".to_string(), json!("no-such-check"))]);
        let out = call(api(), "sandbox_check_result", args, Caller::Local).await;
        assert_ne!(out["code"], "unsupported", "{out}");
        assert_ne!(out["code"], "forbidden", "{out}");
    }

    #[test]
    fn an_answer_that_says_ok_false_keeps_it() {
        assert_eq!(ok(json!({"ok": false, "error": "x"}))["ok"], false);
        assert_eq!(ok(json!({"id": "c1"}))["ok"], true);
    }

    #[tokio::test]
    async fn an_unknown_method_is_invalid() {
        let out = call_in(&Services::empty(), api(), "sandbox_wipe_disk", Fields::new(), Caller::Local).await;
        assert_eq!(out["code"], "invalid");
    }

    pub fn fields(pairs: &[(&str, Value)]) -> Fields {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_start_or_remove_a_row() {
        let clicks = [
            ("sandbox_action", fields(&[("row_id", json!("svc-1")), ("action", json!("start")), ("generation", json!(1))])),
            ("sandbox_action", fields(&[("row_id", json!("svc-1")), ("action", json!("delete")), ("generation", json!(1))])),
            ("sandbox_image_remove", fields(&[("id", json!("img-1")), ("force", json!(true))])),
            ("sandbox_vm_start", Fields::new()),
            ("sandbox_vm_stop", Fields::new()),
        ];
        for (name, args) in clicks {
            let out = call(api(), name, args, Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        // Locally, with nobody connected, a click runs nothing and is not counted.
        let out = row_action("sandbox_action", fields(&[("row_id", json!("svc-1")), ("action", json!("start"))])).await;
        assert_eq!(out["code"], "unsupported", "{out}");
        assert_eq!(count_word("sandbox_action", &out), None);
    }

    #[tokio::test]
    async fn the_shell_method_is_this_pc_only() {
        assert!(serves("sandbox_shell"));
        assert!(methods()["sandbox_shell"].reach == Reach::ThisPc);
        let out = call(api(), "sandbox_shell", fields(&[("row_id", json!("svc-1"))]), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden", "{out}");
    }

    #[tokio::test]
    async fn a_remote_caller_reads_no_pods() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Metrics, spy);
        let out = call_in(&services, api(), "sandbox_pods", fields(&[("row_id", json!("ducky-a-1"))]), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden", "{out}");
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(find("sandbox_pods").map(|m| m.access), Some(Access::Read));
    }

    #[test]
    fn every_catalog_name_is_served_or_listed() {
        use crate::sandbox::tab;
        let areas = [
            (tab::containers::SERVED, include_str!("tab/containers.rs")),
            (tab::builds::SERVED, include_str!("tab/builds.rs")),
            (tab::supply::SERVED, include_str!("tab/supply.rs")),
            (tab::compose::SERVED, include_str!("tab/compose.rs")),
            (tab::kube::SERVED, include_str!("tab/kube.rs")),
            (tab::data::SERVED, include_str!("tab/data.rs")),
            (tab::settings::SERVED, include_str!("tab/settings.rs")),
            (tab::more_a::SERVED, include_str!("tab/more_a.rs")),
            (tab::more_b::SERVED, include_str!("tab/more_b.rs")),
        ];
        let mut served: Vec<&str> = SERVED.to_vec();
        for (names, source) in areas {
            let arms = body_in(source, "answer");
            for name in names {
                assert!(arms.contains(&format!("\"{name}\"")), "{name} is served but no handler arm (other than `_`) names it");
            }
            served.extend(names);
        }
        assert_eq!(served.len(), served.iter().collect::<HashSet<_>>().len(), "a name served by two areas: {served:?}");
        assert!(served.iter().all(|name| serves(name)), "an area `serves` leaves out");
        let unserved: Vec<&str> = UNSERVED.iter().map(|(name, _)| *name).collect();
        for name in names() {
            let served = served.contains(&name) || SERVED_ELSEWHERE.contains(&name);
            let listed = unserved.contains(&name);
            assert!(served != listed, "{name}: in exactly one of the served lists and UNSERVED (served {served}, listed {listed})");
        }
        for (name, why) in UNSERVED {
            assert!(find(name).is_some(), "{name} is listed but not in the catalog");
            assert!(!why.trim().is_empty(), "{name} needs its reason");
        }
        assert_eq!(unserved.len(), unserved.iter().collect::<HashSet<_>>().len(), "a name listed twice");
    }

    #[tokio::test]
    async fn nothing_is_left_unserved() {
        assert!(UNSERVED.is_empty(), "{UNSERVED:?}");
        for name in names() {
            assert!(serves(name) || SERVED_ELSEWHERE.contains(&name), "{name} has no handler");
        }
        // A name no area knows still gets the typed refusal.
        let out = builtin(api(), "sandbox_not_a_method", Fields::new()).await;
        assert_eq!((&out["code"], &out["unavailable"]), (&json!("unsupported"), &json!(true)), "{out}");
    }

    pub fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-panel-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub fn container(id: &str, chat: &str, state: &str) -> Row {
        Row { id: id.into(), kind: "service".into(), name: format!("ducky-{id}"), owner_chat: chat.into(), state: state.into(), detail: "{}".into() }
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_cancel_a_job() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Jobs, spy);
        services.set(Service::Logs, spy);
        for name in ["sandbox_job_cancel", "sandbox_jobs", "sandbox_job", "sandbox_timeline"] {
            let out = call_in(&services, api(), name, fields(&[("job_id", json!("1"))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_cancel_a_build() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Builds, spy);
        for name in ["sandbox_build_cancel", "sandbox_build_history", "sandbox_build_watch"] {
            let out = call_in(&services, api(), name, fields(&[("job_id", json!("image-build-chat-a-2"))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_back_up() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Backups, spy);
        for name in ["sandbox_backup", "sandbox_backups", "sandbox_backup_schedule", "sandbox_restore_copy", "sandbox_volume_cutover"] {
            let out = call_in(&services, api(), name, fields(&[("row_id", json!("v")), ("generation", json!(1))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_clean_up() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Storage, spy);
        for name in ["sandbox_storage_apply", "sandbox_storage_preview", "sandbox_storage_usage"] {
            let out = call_in(&services, api(), name, fields(&[("preview_id", json!("p")), ("ids", json!(["a"]))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_remove_the_vm() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Settings, spy);
        services.set(Service::Recovery, spy);
        for name in ["sandbox_vm_remove", "sandbox_recover", "sandbox_recovery"] {
            let out = call_in(&services, api(), name, fields(&[("action", json!("forget")), ("generation", json!(1))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_network_or_clear_click_checks_the_number_the_rows_page_answered() {
        let (inv, _, _) = crate::sandbox::inventory::tests::setup(crate::sandbox::vm::EngineState::Ready, 1);
        let _watch = inv.watch();
        inv.tick();
        let shown = crate::sandbox::rows::rows(&inv, "", 0, "")["generation"].as_u64().expect("the rows answer their generation");
        // Listings that find the same rows (the timer's, a read's) leave the tab's number current:
        // running stacks refreshed the rows all the time, and every join was refused as stale.
        for _ in 0..3 {
            inv.invalidate(None);
            for kind in inv.kinds() {
                inv.refresh(&kind);
            }
        }
        assert_eq!(rows_generation(Some(&inv)), shown);
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_join_a_network() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        for family in [Service::Compose, Service::Inspect, Service::Storage] {
            services.set(family, spy);
        }
        for name in ["sandbox_network_join", "sandbox_network_leave", "sandbox_processes", "sandbox_clear"] {
            let out = call_in(&services, api(), name, fields(&[("row_ids", json!(["ducky-net-team", "shop"])), ("generation", json!(1))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_apply_a_compose_file() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Compose, spy);
        for name in ["sandbox_compose_preview", "sandbox_compose_apply", "sandbox_compose_services", "sandbox_service_publish"] {
            let out = call_in(&services, api(), name, fields(&[("token", json!("p1"))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The body of the top-level `fn <name>` (any visibility, `async` or not) in `source`.
    pub fn body_in(source: &'static str, name: &str) -> &'static str {
        let start = ["fn ", "async fn ", "pub fn ", "pub async fn ", "pub(super) fn ", "pub(crate) fn "]
            .iter()
            .find_map(|head| source.find(&format!("\n{head}{name}(")))
            .unwrap_or_else(|| panic!("fn {name}"));
        let rest = &source[start..];
        &rest[..rest.find("\n}\n").expect("end of fn")]
    }

    #[test]
    fn a_row_action_is_counted_by_its_own_word() {
        let ran = |action: &str| json!({"ok": true, "action": action});
        assert_eq!(count_word("sandbox_action", &ran("start")), Some("start"));
        assert_eq!(count_word("sandbox_action", &ran("delete")), Some("remove"));
        assert_eq!(count_word("sandbox_image_remove", &ran("")), Some("image_remove"));
        assert_eq!(count_word("sandbox_action", &ran("restart")), None);
        assert_eq!(count_word("sandbox_vm_stop", &ran("")), None);
        // A refused click still counts (ok=false); one that never ran does not.
        assert_eq!(count_word("sandbox_image_remove", &json!({"ok": false, "code": "in_use"})), Some("image_remove"));
        assert_eq!(count_word("sandbox_image_remove", &unsupported("sandbox_image_remove")), None);
    }

    #[tokio::test]
    async fn the_registered_method_runs_the_adapter_locally() {
        // The registered method reaches the adapter as a local caller (never `forbidden`).
        // `sandbox_recover` with no generation changes nothing and says the list moved on.
        let method = methods().remove("sandbox_recover").expect("registered");
        let out = (method.run)(api(), Fields::new()).await.expect("an answer, not an error");
        assert_eq!(out["code"], "stale_generation", "{out}");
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
