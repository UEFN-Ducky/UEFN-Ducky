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
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::sandbox::changes::{self, Probe, Recovery, Snapshot, Spec};
use crate::sandbox::events::Reader;
use crate::sandbox::walls::{self, level};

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
    "sandbox_logs" => Logs, Read, ["row_id", "cursor=''", "limit=500"];
    "sandbox_timeline" => Logs, Read, ["job_id", "filter=None"];
    "sandbox_diagnostic_preview" => Logs, Read, [];
    "sandbox_terminals" => Terminals, Read, ["row_id=''"];
    "sandbox_shell" => Terminals, Write, ["row_id"];
    "sandbox_metrics" => Metrics, Read, ["row_ids", "since=0", "range=''"];
    "sandbox_pods" => Metrics, Read, ["row_id"];
    "sandbox_action" => Actions, Write, ["row_id", "action", "generation"];
    "sandbox_stop_container" => Actions, Write, ["conv_id", "name"];
    "sandbox_preview" => Preview, Read, ["row_id"];
    "sandbox_transfer" => Transfer, Write, ["row_id", "direction", "host_path", "guest_path"];
    "sandbox_backup" => Backups, Write, ["row_id", "label=''"];
    "sandbox_backups" => Backups, Read, ["row_id", "cursor=''", "chat_id=''"];
    "sandbox_restore" => Backups, Write, ["backup_id", "generation"];
    "sandbox_restore_copy" => Backups, Write, ["backup_id", "target_project", "generation", "chat_id=''"];
    "sandbox_inspect" => Inspect, Read, ["row_id"];
    "sandbox_files" => Inspect, Read, ["row_id", "path"];
    "sandbox_copy_out" => Inspect, Write, ["row_id", "path", "dry_run=False"];
    "sandbox_jobs" => Jobs, Read, ["cursor=''", "limit=100"];
    "sandbox_job" => Jobs, Read, ["job_id"];
    "sandbox_job_cancel" => Jobs, Write, ["job_id"];
    "sandbox_revisions" => Revisions, Read, ["cursor=''", "limit=100"];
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
    "sandbox_build_start" => Builds, Write, ["request"];
    "sandbox_build_cancel" => Builds, Write, ["job_id"];
    "sandbox_build_watch" => Builds, Read, ["job_id"];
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
    "walls_enable_wsl" => Walls, Write, [];
    "walls_update_wsl" => Walls, Write, [];
    "wsl_open_settings" => Walls, Write, [];
    "walls_allow_apparmor" => Walls, Write, [];
    "walls_allow_local" => Walls, Write, ["conv_id", "on"];
}

/// The methods [`builtin`] serves; every other catalog name answers `unsupported` there.
pub const SERVED: &[&str] = &[
    "sandbox_overview",
    "sandbox_rows",
    "sandbox_logs",
    "sandbox_metrics",
    "sandbox_pods",
    "sandbox_shell",
    "sandbox_service_action",
    "sandbox_build_start",
    "sandbox_image_transfer",
    "sandbox_image_preview",
    "sandbox_registry_connect",
    "sandbox_registry_revoke",
    "sandbox_container_create",
    "sandbox_compose_services",
    "sandbox_compose_files",
    "sandbox_compose_preview",
    "sandbox_compose_apply",
    // Served through `connect_row_actions`, which sandbox/mod.rs calls.
    "sandbox_action",
    "sandbox_image_remove",
    "sandbox_vm_start",
    "sandbox_vm_stop",
    "sandbox_network_join",
    "sandbox_network_leave",
    "sandbox_processes",
    "sandbox_build_history",
    "sandbox_build_watch",
    "sandbox_build_cancel",
    "sandbox_backup",
    "sandbox_backups",
    "sandbox_restore_copy",
    "sandbox_storage_usage",
    "sandbox_preview",
    "sandbox_diagnostic_preview",
    "sandbox_jobs",
    "sandbox_job",
    "sandbox_job_cancel",
    "sandbox_timeline",
    "sandbox_clear",
    "sandbox_volumes",
    "sandbox_volume_remove",
    "sandbox_delete_volumes",
    "sandbox_kube_action",
    "sandbox_kube_overview",
    "sandbox_inspect",
    "sandbox_files",
    "sandbox_copy_out",
    "sandbox_set_budget",
    "sandbox_set_limits",
    "sandbox_stop_container",
    "sandbox_check",
    "sandbox_check_result",
    "sandbox_rules",
    "sandbox_os_get",
    "sandbox_os_set",
    "walls_enable_wsl",
    "walls_update_wsl",
    "wsl_open_settings",
    "walls_allow_apparmor",
    "sandbox_vm_remove",
    "sandbox_checks",
    "sandbox_volume_cutover",
    "sandbox_volume_attach",
    "sandbox_volume_detach",
    "sandbox_storage_preview",
    "sandbox_storage_apply",
    "sandbox_recovery",
    "sandbox_recover",
    "sandbox_change_compare",
    "sandbox_change_propose",
    "sandbox_change_apply",
    "sandbox_change_undo",
];

/// Catalog names `sandbox::methods()` serves itself (its own handler wins over ours).
pub const SERVED_ELSEWHERE: &[&str] = &["walls_allow_local"];

/// Catalog names that answer `unsupported` in production today, with what is missing and
/// where. A name served through a hook nobody connects in `sandbox/mod.rs` is listed too.
/// Every catalog name is in exactly one of [`SERVED`], [`SERVED_ELSEWHERE`] and this list.
pub const UNSERVED: &[(&str, &str)] = &[
    ("sandbox_settings_get", "no panel arm over settings::load (sandbox/panel.rs over sandbox/settings.rs)"),
    ("sandbox_settings_set", "no whole-settings save with a generation check (sandbox/settings.rs)"),
    ("sandbox_terminals", "no per-row terminal list in terminals::manager (terminals/manager.rs)"),
    ("sandbox_transfer", "no PC-to-container file copy: inspect.rs only copies out (sandbox/inspect.rs)"),
    ("sandbox_restore", "no in-place restore in backup.rs (sandbox/backup.rs)"),
    ("sandbox_revisions", "no panel reader over saved revisions (sandbox/services.rs)"),
    ("sandbox_service_publish", "no loopback publish for a running service's port (sandbox/local_servers.rs or sandbox/vm/networks.rs)"),
];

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
fn later_method(name: &str) -> Option<&'static str> {
    use crate::sandbox::vm::{not_in_this_version, Later};
    match name {
        "sandbox_compose_preview" | "sandbox_compose_apply" => not_in_this_version(Later::Stacks),
        "sandbox_kube_action" => not_in_this_version(Later::Cluster),
        _ => None,
    }
}

/// `sandbox_os_get` while a Linux box is not in this version: no choice is offered, and the
/// note says so (for a choice an earlier build saved: with the way back).
fn os_get_now(mut out: Value) -> Value {
    use crate::sandbox::vm::{not_in_this_version, Later, SAVED_BOX_OS};
    if let Some(why) = not_in_this_version(Later::BoxOs) {
        let saved = out["os"].as_str().is_some_and(|os| !os.is_empty());
        out["choices"] = json!([]);
        out["note"] = json!(if saved { SAVED_BOX_OS } else { why });
    }
    // What the tab shows a sentence for instead of its controls: only what is left out.
    let later: serde_json::Map<String, Value> = [("os", Later::BoxOs), ("stacks", Later::Stacks), ("kube", Later::KubeFiles), ("cluster", Later::Cluster)]
        .into_iter()
        .filter_map(|(key, what)| not_in_this_version(what).map(|why| (key.to_string(), json!(why))))
        .collect();
    out["not_in_this_version"] = Value::Object(later);
    out
}

// ── the built-in handler: the services on main ──────────────────────────────

fn no_engine() -> Value {
    refusal("disconnected", "No container engine is set up on this PC yet.".into(), Some("Open the Sandbox tab's Linux setup."))
}

fn limit(args: &Fields, default: usize) -> usize {
    args.get("limit").and_then(Value::as_u64).map_or(default, |n| n as usize)
}

/// The sandboxes' sizes on disk, as the tab shows them (`overview::Sizes::shown`).
static TAB_SIZES: std::sync::LazyLock<Arc<crate::sandbox::overview::Sizes>> = std::sync::LazyLock::new(crate::sandbox::overview::Sizes::production);

/// The chats a page of rows belongs to, once each.
fn row_chats(out: &Value) -> Vec<String> {
    let chats: std::collections::BTreeSet<&str> = out["items"].as_array().into_iter().flatten().filter_map(|r| r["owner_chat"].as_str()).filter(|c| !c.is_empty()).collect();
    chats.into_iter().map(String::from).collect()
}

/// Each row says its chat's title (a sandbox was listed by its chat's id), and a sandbox its
/// size on disk once that was measured.
fn name_rows(out: &mut Value, titles: &std::collections::HashMap<String, String>, size: &dyn Fn(&str) -> Option<u64>) {
    for row in out["items"].as_array_mut().into_iter().flatten() {
        let chat = row["owner_chat"].as_str().unwrap_or_default().to_string();
        let title = titles.get(&chat).filter(|title| !title.trim().is_empty());
        if let Some(title) = title {
            row["chat_title"] = json!(title);
        }
        if row["kind"] == "sandbox" {
            if let Some(title) = title {
                row["name"] = json!(title);
            }
            if let Some(bytes) = size(&chat) {
                row["disk_mb"] = json!((bytes as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0);
            }
        }
    }
}

/// Serves [`SERVED`]; the rest of the catalog answers [`unsupported`]. Only reached by a
/// local caller ([`call_in`] refuses a remote one first).
fn builtin(api: Arc<Api>, name: &'static str, args: Fields) -> Reply {
    use crate::sandbox::{check, inventory, overview, rows, wsl};
    Box::pin(async move {
        match name {
            "sandbox_overview" => {
                // The same running programs `rows::native_rows` lists as `app` rows.
                let running_apps = tokio::task::spawn_blocking(|| crate::sandbox::programs::all().into_iter().filter(|p| p.alive()).count()).await.unwrap_or(0);
                // What Windows lets every Linux distro use together: the Limits dialog names it.
                let ceiling = if cfg!(windows) { Some(crate::sandbox::vm::windows::wsl_ceiling().await.memory_mb) } else { None };
                inventory::shared().map_or_else(no_engine, |inv| {
                    let mut out = overview::overview(&inv);
                    overview::add_native_apps(&mut out, running_apps);
                    out["linux_ceiling_mb"] = json!(ceiling);
                    ok(out)
                })
            }
            // The engine's rows and this PC's own sandboxes and apps (S9.12).
            "sandbox_rows" => {
                let native = tokio::task::spawn_blocking(rows::native_rows).await.unwrap_or_default();
                let inv = inventory::shared();
                if inv.is_none() && native.iter().all(|s| s.rows.is_empty()) {
                    no_engine()
                } else {
                    let mut out = ok(rows::rows_with(inv.as_deref(), native, &arg(&args, "cursor"), limit(&args, 100), &arg(&args, "kind")));
                    let mut titles = std::collections::HashMap::new();
                    for chat in row_chats(&out) {
                        let title = crate::sandbox::chat_title(&api, &chat).await;
                        titles.insert(chat, title);
                    }
                    name_rows(&mut out, &titles, &|chat| TAB_SIZES.shown(chat));
                    out
                }
            }
            "sandbox_logs" => logs_answer(inventory::shared(), &args).await,
            "sandbox_metrics" => {
                use crate::sandbox::{resource_control, stats, watchdog};
                tokio::task::spawn_blocking(move || {
                    // Containers too (the watchdog's own list): a running service has a row.
                    let (apps, containers) = (watchdog::app_rows(), inventory::watched());
                    // The tab's own ask (no row, no chat) also gets every row's cap.
                    let all = args.get("row_ids").and_then(Value::as_array).is_none_or(Vec::is_empty) && asking_chat(&args).is_empty();
                    let caps = all.then(|| resource_control::shown_caps(&apps, &containers.iter().map(|w| w.target.sandbox.clone()).collect()));
                    let targets: Vec<stats::Target> = apps.into_iter().chain(watchdog::pid_rows()).chain(containers).map(|w| w.target).collect();
                    let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                    let mut out = metrics_answer(stats::meter(), &stats::Live, &targets, &rows, &args);
                    if let Some(caps) = caps.filter(|_| out["ok"] == true) {
                        out["limits"] = json!(caps);
                    }
                    out
                })
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            "sandbox_pods" => pods_answer(inventory::shared(), &arg(&args, "row_id")).await,
            "sandbox_volumes" | "sandbox_volume_remove" | "sandbox_delete_volumes" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || volumes_answer(name, &args, inv.as_deref()))
                    .await
                    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            // The Volumes page's Attach / Detach: the agent tools' own code (`tools::tab_volume_action`).
            "sandbox_volume_attach" | "sandbox_volume_detach" => volume_attach_answer(name, args).await,
            "sandbox_compose_services" => services_answer(inventory::services(), &asking_chat(&args)),
            "sandbox_build_history" | "sandbox_build_watch" | "sandbox_build_cancel" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || {
                    use crate::sandbox::{builds, vm};
                    let rows: Vec<Row> = inv.as_deref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                    let history = |chat: &str| builds::history(chat);
                    match name {
                        "sandbox_build_history" => build_history_answer(&args, &rows, &history),
                        "sandbox_build_watch" => build_watch_answer(&args, &rows, &history),
                        // Reads the engine's state only: no VM answers `disconnected`.
                        _ => cancel_build(&args, &rows, &history, vm::production().map(|engine| move |chat: &str, id: u64| builds::cancel(engine.as_ref(), chat, id))),
                    }
                })
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            "sandbox_jobs" | "sandbox_job" | "sandbox_job_cancel" | "sandbox_timeline" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || {
                    use crate::sandbox::project_services;
                    let rows: Vec<Row> = inv.as_deref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                    // The one journal: the same `Operations` the agent tools read and cancel through.
                    let ops = project_services::operations();
                    // `""`: the tab named no chat, so every chat's jobs.
                    let list = |chat: &str| if chat.is_empty() { ops.list_all() } else { ops.list(chat) };
                    match name {
                        "sandbox_jobs" => jobs_answer_with(&args, &rows, &list, &crate::sandbox::tab_jobs_kept()),
                        // A backup settles in its own call and keeps no journal entry: its id finds its manifest.
                        // The tab's own Start / Stop / Restart run as tab jobs (`tab-…` ids).
                        "sandbox_job" if crate::sandbox::tab_job_status(&pick(&args, "job_id")).is_some() => {
                            json!({"ok": true, "job": crate::sandbox::tab_job_status(&pick(&args, "job_id"))})
                        }
                        "sandbox_job" => Some(job_answer(&args, &rows, &list))
                            .filter(|out| out["code"] != "not_found")
                            .or_else(|| backup_job(&args, &crate::app_data_dir().join("sandbox-backups")))
                            .unwrap_or_else(|| no_job(&args)),
                        "sandbox_job_cancel" => cancel_job(&args, &rows, &list, |id, owner| ops.cancel(id, owner)),
                        _ => timeline_answer(&args, &list, &stored_events),
                    }
                })
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            "sandbox_network_join" | "sandbox_network_leave" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || network_live(name == "sandbox_network_join", &args, inv.as_deref()))
                    .await
                    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            "sandbox_processes" => {
                let inv = inventory::shared();
                let rows: Vec<Row> = inv.as_ref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                // After a start or stop the cached state is old until the next listing.
                let stale = inv.as_ref().and_then(|inv| inv.snapshot("service")).is_some_and(|s| s.stale);
                // `podman top` runs only on a ready machine; a sleeping one stays asleep.
                tokio::task::spawn_blocking(move || {
                    processes_answer(&rows, stale, &asking_chat(&args), &arg(&args, "row_id"), &arg(&args, "cursor"), |container| {
                        top_reply(crate::sandbox::vm::podman_quiet_output(&["top", container, "pid", "comm"].map(String::from)))
                    })
                })
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            "sandbox_clear" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || {
                    use crate::sandbox::{containers, paths, vm};
                    let rows: Vec<Row> = inv.as_deref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                    let ids: Vec<String> = args.get("row_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    clear_rows(&rows, &asking_chat(&args), &ids, args.get("generation").and_then(Value::as_u64), rows_generation(inv.as_deref()), |chat, project| {
                        let root = match paths::sandbox_dir(chat, false) {
                            Ok(dir) => dir,
                            Err(error) => return refusal("invalid", error, None),
                        };
                        // The one volume store: the one `with_live` hands over.
                        containers::with_live(chat, project, &root, |ctx| vm::stacks::clear_live(chat, ctx.volumes, now)).unwrap_or_else(|_| no_engine())
                    })
                })
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            // Both read and write revision files and run compose or queue jobs: off the async threads.
            "sandbox_compose_files" => tokio::task::spawn_blocking(move || compose_files_live(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_compose_preview" => tokio::task::spawn_blocking(move || compose_preview_live(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_compose_apply" => tokio::task::spawn_blocking(move || compose_apply_live(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_service_publish" => {
                // No function on main opens a running service's port on this PC's loopback.
                let mut out = unsupported(name);
                out["fix"] = "Opening a service's port from the tab comes with a newer Ducky; nothing was opened.".into();
                out
            }
            // The inventory's last snapshot only: no engine call, the VM is never woken.
            "sandbox_preview" => {
                let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                row_preview_answer(&rows, &arg(&args, "row_id"))
            }
            "sandbox_diagnostic_preview" => {
                let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                diagnostic_answer(crate::sandbox::events::store(), &rows, &asking_chat(&args))
            }
            "sandbox_storage_usage" => tokio::task::spawn_blocking(|| {
                use crate::sandbox::{image_archive, storage};
                let measure = || {
                    let data = crate::app_data_dir();
                    let cache = storage::usage_cache_path();
                    // A running engine is measured; no engine or a sleeping one answers the cached figures. Never started.
                    let inv = match storage::production_disk() {
                        Some(disk) => storage::inventory(&disk, &cache, None),
                        None => storage::inventory(&CachedOnly, &cache, None),
                    };
                    storage_usage_answer(inv, image_archive::disk_space(&data))
                };
                match STORAGE_USAGE.answer(STORAGE_WAIT, measure) {
                    Some(fresh) => fresh,
                    // Still measuring: the figures last written to the cache, said to be old.
                    None => stale(storage_usage_answer(storage::inventory(&CachedOnly, &storage::usage_cache_path(), None), image_archive::disk_space(&crate::app_data_dir()))),
                }
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            // Podman and the resources index block: off the async threads.
            "sandbox_storage_preview" => tokio::task::spawn_blocking(move || match STORAGE_PREVIEW.answer(STORAGE_WAIT, move || storage_live(name, &args)) {
                Some(fresh) => fresh,
                None => last_preview(STORAGE_PREVIEW.last(), &STORAGE_PREVIEWS),
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_storage_apply" => tokio::task::spawn_blocking(move || storage_live(name, &args))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_backup" | "sandbox_backups" | "sandbox_restore_copy" | "sandbox_volume_cutover" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || backups_live(name, &args, inv.as_deref()))
                    .await
                    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            // The credential store, the registry and Podman block: off the async threads.
            "sandbox_registry_connect" | "sandbox_registry_revoke" | "sandbox_image_preview" | "sandbox_container_create" => tokio::task::spawn_blocking(move || {
                use crate::sandbox::registry;
                match name {
                    "sandbox_image_preview" => preview_answer(registry::shared(), &args),
                    "sandbox_container_create" => create_answer(&args),
                    _ => registry_answer(registry::shared(), name, &args),
                }
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_action" | "sandbox_image_remove" | "sandbox_vm_start" | "sandbox_vm_stop" => {
                let answer = row_action(name, args).await;
                if let Some(word) = count_word(name, &answer) {
                    crate::api::usage_events::sandbox_images(&api, word, answer["ok"] == true).await;
                }
                answer
            }
            // The Apps menu's Stop: the same stop as the tab's for that container, stack or pod.
            "sandbox_stop_container" => {
                let rows = inventory::shared().map(|inv| rows::container_rows(&inv)).unwrap_or_default();
                let ids: Vec<Row> = inventory::shared().and_then(|inv| inv.snapshot("service")).map(|s| s.rows).unwrap_or_default();
                match stop_target(&arg(&args, "conv_id"), &arg(&args, "name"), &rows, &ids) {
                    Ok(row_id) => {
                        let click = Fields::from_iter([("row_id".to_string(), json!(row_id)), ("action".to_string(), json!("stop"))]);
                        row_action("sandbox_action", click).await
                    }
                    Err(no) => no,
                }
            }
            // A row's Limits: the agents' own change (`vm::limits::change`) for the row's chat.
            "sandbox_set_limits" => {
                let inv = inventory::shared();
                let answer = tokio::task::spawn_blocking(move || set_limits_answer(inv.as_deref(), &args, &crate::sandbox::resource_control::set_limits))
                    .await
                    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
                crate::api::usage_events::sandbox_limits_set("row", "person", &answer);
                answer
            }
            "sandbox_shell" => shell_answer(&api, inventory::shared(), &arg(&args, "row_id")).await,
            "sandbox_set_budget" => {
                let answer = budget_answer(&api, args.get("patch").unwrap_or(&Value::Null)).await;
                crate::api::usage_events::sandbox_limits_set("budget", "person", &answer);
                answer
            }
            // The Clusters page's buttons for the chat it names (`chat_id`, in the call or in its
            // `args`): the agent tools' own code and checks (`tools::tab_kube_action`).
            "sandbox_kube_action" => {
                let chat = asking_chat(&args);
                if chat.is_empty() {
                    refusal("invalid", "sandbox_kube_action needs the chat whose cluster it acts on (chat_id); nothing ran.".into(), None)
                } else {
                    let page = args.get("args").cloned().unwrap_or(Value::Null);
                    crate::sandbox::tools::tab_kube_action(&chat, &pick(&args, "action"), &page).await
                }
            }
            // Remove: the row's own Delete for that service's container (its named volume stays).
            "sandbox_service_action" if pick(&args, "action") == "remove" => {
                let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                match service_row(&args, &rows) {
                    Ok(row_id) => {
                        let mut click = Fields::new();
                        click.insert("row_id".into(), json!(row_id));
                        click.insert("action".into(), json!("delete"));
                        row_action("sandbox_action", click).await
                    }
                    Err(no) => no,
                }
            }
            "sandbox_service_action" | "sandbox_build_start" | "sandbox_image_transfer" => match match service_change(name, &args) {
                // A stop or restart of a service its project doesn't run would "succeed" doing nothing.
                Ok(change) if matches!(change.verb, crate::sandbox::project_services::Verb::Stop | crate::sandbox::project_services::Verb::Restart) => {
                    let cached: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                    // A miss lists the services again (Podman, seconds through limactl): never on the async thread.
                    tokio::task::spawn_blocking(move || service_present(change, &cached, || inventory::shared().and_then(|inv| inv.refresh("service")).map(|s| s.rows)))
                        .await
                        .unwrap_or_else(|error| Err(refusal("unknown", error.to_string(), None)))
                }
                other => other,
            } {
                // The one checked path: no change starts around `submit`'s checks.
                Ok(change) => {
                    use crate::sandbox::project_services;
                    let ops = project_services::operations;
                    tokio::task::spawn_blocking(move || {
                        submit_within(APPLY_WAIT, change, move |change| submit_answer(project_services::submit(ops(), project_services::checks(), change)), |chat, request| {
                            project_services::started(ops(), chat, request)
                        })
                    })
                    .await
                    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
                }
                Err(refused) => refused,
            },
            "sandbox_inspect" | "sandbox_files" | "sandbox_copy_out" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || inspect_answer(name, &args, inv.as_deref()))
                    .await
                    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            "sandbox_check" => ok(check::sandbox_check(&Value::Object(args))),
            "sandbox_check_result" => ok(check::sandbox_check_result(&Value::Object(args))),
            // A read of the job list: starts no check and never reaches the VM.
            "sandbox_checks" => {
                let mut results: Vec<Value> = check::recent().iter().map(|id| check::sandbox_check_result(&json!({"id": id}))).collect();
                results.reverse(); // `checks_from` takes them oldest first
                checks_from(&results)
            }
            // One `podman ps` on a machine that is already up; with the engine off, the empty
            // state. `vm::orphans` never sets up, starts or wakes the VM.
            "sandbox_recovery" => tokio::task::spawn_blocking(|| recovery_answer(&crate::sandbox::vm::orphans()))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            // `stop_all` blocks. `builtin` is only reached by a local caller, and the name is no agent tool.
            "sandbox_recover" => {
                let inv = inventory::shared();
                tokio::task::spawn_blocking(move || {
                    use crate::sandbox::vm;
                    local_only(true, "recover rows", || {
                        // The tab sends its ROWS generation and never reads `sandbox_recovery`: once that is
                        // current, list the rows now and act on that listing (the recovery book's own counter).
                        recover_answer(&args, rows_generation(inv.as_deref()), |action| vm::recover(action, vm::orphans().generation))
                    })
                })
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
            }
            // `builtin` is only reached by a local caller, and the name is no agent tool.
            "sandbox_vm_remove" => tokio::task::spawn_blocking(|| {
                local_only(true, "remove the sandbox VM", || vm_remove_answer(&crate::cli::read_vm_facts(), crate::sandbox::vm::uninstall::run_program, remove_tree, crate::cli::forget_removed_volumes))
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            "sandbox_rules" => {
                // `level()` may run the walls' self-test once: off the async threads.
                tokio::task::spawn_blocking(move || {
                    let chat = asking_chat(&args);
                    let level = if chat.is_empty() { level::level().clone() } else { level::level_for(&chat) };
                    rules_answer(&args, &level.to_select(), backend_of(&level), home().as_deref())
                })
                .await
                .unwrap_or_else(|error| refusal("invalid", format!("'{name}' stopped: {error}"), None))
            }
            "sandbox_kube_overview" => kube_overview_answer(&asking_chat(&args)).await,
            "sandbox_os_get" => tokio::task::spawn_blocking(move || {
                let chat = asking_chat(&args);
                let os = if chat.is_empty() { String::new() } else { level::chosen_os(&chat) };
                os_get_now(os_get_answer(os, vm_ready()))
            })
            .await
            .unwrap_or_else(|error| refusal("invalid", format!("'{name}' stopped: {error}"), None)),
            "sandbox_os_set" => tokio::task::spawn_blocking(move || os_set_answer(&args, level::choose_os))
                .await
                .unwrap_or_else(|error| refusal("invalid", format!("'{name}' stopped: {error}"), None)),
            "walls_enable_wsl" => wsl::enable_wsl().await,
            "walls_update_wsl" | "wsl_open_settings" => match wsl::LocalClick::from_panel(true) {
                Ok(click) if name == "walls_update_wsl" => crate::sandbox::vm::windows::update_wsl(&click).await,
                Ok(click) => wsl::open_settings(&click).await,
                Err(error) => refusal("forbidden", error, None),
            },
            // `builtin` is only reached by a local caller, and the name is no agent tool.
            "walls_allow_apparmor" => tokio::task::spawn_blocking(|| {
                let out = apparmor_answer(true, crate::sandbox::apparmor::allow);
                if out["ok"] == true {
                    level::recheck(); // the fix counts now, not when the back-off ends
                }
                out
            })
                .await
                .unwrap_or_else(|error| json!({"ok": false, "error": format!("'{name}' stopped: {error}")})),
            n if n.starts_with("sandbox_change_") => changes_handler(api, name, args).await,
            _ => unsupported(name),
        }
    })
}

/// A change only the person's own click on this PC may make (`this_pc`, the check
/// `wsl::LocalClick` holds): an agent or remote caller is refused and `run` never starts.
fn local_only(this_pc: bool, what: &str, run: impl FnOnce() -> Value) -> Value {
    match crate::sandbox::wsl::LocalClick::from_panel(this_pc) {
        Ok(_) => run(),
        Err(_) => refusal("forbidden", format!("Only your own click in Ducky on this PC can {what}; nothing ran."), None),
    }
}

#[allow(clippy::disallowed_methods)] // sync: the VM removal runs inside spawn_blocking
fn remove_tree(dir: &Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(dir)
}

/// `walls_allow_apparmor` (S5.4): `{ok, message}` or `{ok: false, error}`. It asks for admin
/// rights, so only the person's own click on this PC (`this_pc`) runs `allow`. The arm then
/// measures the level again (`level::recheck`), so the next sandbox call is walled.
fn apparmor_answer(this_pc: bool, allow: impl FnOnce() -> Result<String, String>) -> Value {
    if !this_pc {
        return refusal("forbidden", "Only your own click in Ducky on this PC can allow the AppArmor rule; nothing ran.".into(), None);
    }
    match allow() {
        Ok(message) => json!({"ok": true, "message": message}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

// ── row actions (S8.18), the shell (S8.16) and the logs pane (S8.14) ─────────────────

use crate::sandbox::inventory::{Inventory, Row};

/// The row the tab names, from the inventory (never from the caller's text).
fn find_row(inv: &Inventory, row_id: &str) -> Option<Row> {
    inv.snapshots().into_iter().flat_map(|snapshot| snapshot.rows).find(|row| row.id == row_id)
}

/// `sandbox_logs(row_id, cursor, limit)`; no inventory: the typed `unsupported` refusal.
async fn logs_answer(inv: Option<Arc<Inventory>>, args: &Fields) -> Value {
    use crate::sandbox::logs;
    let Some(inv) = inv else { return unsupported("sandbox_logs") };
    let engine = crate::sandbox::vm::production();
    let limit = limit(args, logs::PANEL_LIMIT_DEFAULT).min(logs::PANEL_LIMIT_MAX);
    logs::panel_logs(&inv, engine.as_deref(), &arg(args, "chat_id"), &arg(args, "row_id"), &arg(args, "cursor"), limit).await
}

// ── the Stats page: its range and a cluster's pods (S8.33) ─────────────────────────

const HISTORY_NOTE: &str = "kept in memory: it starts again when Ducky restarts";

/// The containers behind a row the tab names: a service row's own container, and for
/// `stack:<chat>/<compose project>` every container of that project. Ducky's rows only, and
/// with an asking chat (`chat`) only its own. None: not a container row.
fn row_containers(rows: &[Row], id: &str, chat: &str) -> Option<Vec<String>> {
    let allowed = |owner: &str| !owner.is_empty() && (chat.is_empty() || owner == chat);
    let project = |r: &Row| serde_json::from_str::<Value>(&r.detail).ok().and_then(|d| d["project"].as_str().map(String::from)).unwrap_or_default();
    if let Some((owner, wanted)) = id.strip_prefix(super::STACK_ROW).and_then(|rest| rest.split_once('/')) {
        let mine = allowed(owner) && !wanted.is_empty();
        return Some(rows.iter().filter(|r| mine && r.kind == "service" && r.owner_chat == owner && project(r) == wanted).map(|r| r.name.clone()).collect());
    }
    let row = rows.iter().find(|r| r.kind == "service" && r.id == id)?;
    Some(if allowed(&row.owner_chat) { vec![row.name.clone()] } else { Vec::new() })
}

/// One tab line from `names`' points over `range`: summed per moment, `at` in seconds.
fn summed_series(meter: &crate::sandbox::stats::Meter, names: &[String], range: crate::sandbox::stats::Range, now: std::time::Instant) -> Vec<Value> {
    let mut by_at: std::collections::BTreeMap<u64, (f64, u64)> = std::collections::BTreeMap::new();
    for point in names.iter().flat_map(|n| meter.history_range(n, range, now)) {
        let at = by_at.entry(point.at_ms).or_default();
        at.0 += point.cpu_percent;
        at.1 += point.memory_mb;
    }
    by_at.into_iter().map(|(at_ms, (cpu, mb))| json!({"at": at_ms / 1000, "cpu_percent": (cpu * 10.0).round() / 10.0, "memory_mb": mb})).collect()
}

/// `sandbox_metrics(row_ids, since, range)`: today's figures, and `series` keyed by each asked
/// row id (what the tab's Stats page reads): a service row its container, a stack row the sum
/// of its containers, any other row the meter's own name. `range` (`10m`, `1h`, `24h`, default
/// 10m) also fills `history` by name. An asking chat gets only its own rows.
fn metrics_answer(meter: &crate::sandbox::stats::Meter, src: &dyn crate::sandbox::stats::Source, targets: &[crate::sandbox::stats::Target], rows: &[Row], args: &Fields) -> Value {
    use crate::sandbox::stats::Range;
    let word = arg(args, "range");
    let range = match word.trim() {
        "" => None,
        w => match Range::parse(w) {
            Some(range) => Some(range),
            None => return refusal("invalid", "range is 10m, 1h or 24h".into(), None),
        },
    };
    let now = std::time::Instant::now();
    let chat = asking_chat(args);
    let mut snap = meter.snapshot(src, targets, None, true, now);
    snap.rows.extend(service_rows(meter, &snap, targets));
    if !chat.is_empty() {
        snap.rows.retain(|r| r.sandbox == chat);
        snap.sandboxes.retain(|name, _| *name == chat);
    }
    let mut out = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    // A meter name an asking chat may read: one of its own rows.
    let named = |id: &str| chat.is_empty() || snap.rows.iter().any(|r| r.name == id);
    let ids: Vec<String> = args.get("row_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    let series: Map<String, Value> = ids
        .iter()
        .map(|id| {
            let names = row_containers(rows, id, &chat).unwrap_or_else(|| if named(id) { vec![id.clone()] } else { Vec::new() });
            (id.clone(), json!(summed_series(meter, &names, range.unwrap_or(Range::TenMinutes), now)))
        })
        .collect();
    out["series"] = Value::Object(series);
    if let Some(range) = range {
        let history: Map<String, Value> = ids.iter().filter(|id| named(id)).map(|id| (id.clone(), json!(meter.history_range(id, range, now)))).collect();
        out["history"] = Value::Object(history);
        out["range"] = json!(range.word());
        out["history_note"] = json!(HISTORY_NOTE);
    }
    ok(out)
}

/// A stack's services as meter rows: the meter measures a stack as one row and keeps each
/// container's own figures apart, but the tab finds a service's meter by its container's
/// name. Under the stack's chat; the chat's sums already count them.
fn service_rows(meter: &crate::sandbox::stats::Meter, snap: &crate::sandbox::stats::Snapshot, targets: &[crate::sandbox::stats::Target]) -> Vec<crate::sandbox::stats::Row> {
    use crate::sandbox::stats::{Measure, Row as MeterRow};
    targets
        .iter()
        .filter(|t| t.kind == "stack")
        .flat_map(|t| match &t.measure {
            Measure::Containers(names) => names.iter().map(|n| (t.sandbox.clone(), n.clone())).collect(),
            Measure::Tree(_) => Vec::new(),
        })
        .filter(|(_, name)| !snap.rows.iter().any(|r| r.name == *name))
        .filter_map(|(sandbox, name)| {
            let (cpu_percent, memory_mb) = *snap.parts.get(&name)?;
            let peak_mb = meter.history(&name).iter().map(|p| p.memory_mb).max().unwrap_or(0).max(memory_mb);
            Some(MeterRow { name, kind: "service".into(), sandbox, cpu_percent, memory_mb, limit_mb: None, peak_mb, pids: 0 })
        })
        .collect()
}

/// `sandbox_pods(row_id)`: a cluster row's pods, heaviest first. Starts nothing: a stopped
/// cluster answers its state and no pods.
async fn pods_answer(inv: Option<Arc<Inventory>>, row_id: &str) -> Value {
    use crate::sandbox::vm::{cluster, kind, pod_stats};
    let Some(inv) = inv else { return unsupported("sandbox_pods") };
    let row = find_row(&inv, row_id);
    if row.as_ref().is_some_and(|r| r.kind == "cluster" && r.state == "running") {
        // A running cluster needed kubectl, so this finds it and downloads nothing.
        let tools = kind::ensure_tools().await;
        return tokio::task::spawn_blocking(move || {
            pods_reply(row, |name| {
                let tools = tools?;
                pod_stats::pods(&tools.kubectl, &cluster::MACHINE.kubeconfig(name), name).map_err(|e| e.to_string())
            })
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    }
    pods_reply(row, |_| Ok(Vec::new()))
}

/// The pods answer for `row`; `list` runs only for a running cluster.
fn pods_reply(row: Option<Row>, list: impl FnOnce(&str) -> Result<Vec<crate::sandbox::vm::pod_stats::Pod>, String>) -> Value {
    let Some(row) = row.filter(|r| r.kind == "cluster") else {
        return refusal("not_found", "No cluster with that id in the Sandbox tab.".into(), None);
    };
    let mut out = json!({"ok": true, "row_id": row.id, "name": row.name, "state": row.state, "pods": []});
    if row.state == "running" {
        match list(&row.name) {
            Ok(pods) => out["pods"] = json!(pods),
            Err(error) => out["error"] = error.into(),
        }
    }
    out
}

/// The `sandbox.images` word a click counts under (S8.18b, `actions::COUNT_*`); None for
/// anything else, and for a click that never ran (`unavailable`).
fn count_word(name: &str, answer: &Value) -> Option<&'static str> {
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
async fn row_action(name: &'static str, args: Fields) -> Value {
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

/// `sandbox_shell(row_id)`: a container row's shell (`podman exec`), or a chat's folder
/// shell for the tab's own row ids (see [`shell_row`]). `terminals::manager` refuses another
/// chat's or a stopped container.
async fn shell_answer(api: &Arc<Api>, inv: Option<Arc<Inventory>>, row_id: &str) -> Value {
    let manager = &crate::terminals::manager::MANAGER;
    if let Some(row) = inv.as_deref().and_then(|inv| find_row(inv, row_id)) {
        return manager.sandbox_shell(api, &row.owner_chat, &row.name, "").await;
    }
    let (conv, app) = shell_row(row_id);
    match crate::sandbox::paths::valid_conv(conv) {
        Ok(conv) => manager.sandbox_shell(api, &conv, app, "").await,
        Err(_) if inv.is_none() => unsupported("sandbox_shell"),
        Err(_) => refusal("not_found", format!("No sandbox or container row '{row_id}'."), None),
    }
}

/// The chat and app a tab row names: `sandbox:<chat>` (the chat's shell), `app:<chat>/<name>`
/// (its shell in the app's folder) or a bare chat id. The tab sent these row ids and got
/// `not_found` (S9.12 #3, #8): only the container inventory and bare ids were read.
fn shell_row(row_id: &str) -> (&str, &str) {
    if let Some(chat) = row_id.strip_prefix("sandbox:") {
        return (chat, "");
    }
    match row_id.strip_prefix("app:") {
        Some(app) => app.split_once('/').unwrap_or((app, "")),
        None => (row_id, ""),
    }
}

/// What the Apps menu's Stop names (`conv_id`, `name`) as the row `sandbox_action` takes: the
/// chat's stack or Kubernetes-file pod by its group, else its container.
fn stop_target(chat: &str, name: &str, rows: &[crate::sandbox::vm::logs::ContainerRow], ids: &[Row]) -> Result<String, Value> {
    let found = rows.iter().find(|r| !chat.is_empty() && r.conv_id == chat && (r.name == name || r.container == name));
    let Some(row) = found else {
        return Err(refusal("not_found", format!("Nothing named '{name}' runs in that chat's sandbox."), None));
    };
    match row.kind.as_str() {
        "stack" => Ok(format!("stack:{chat}/{}", row.name)),
        "kube" => Ok(format!("pod:{chat}/{}", row.name)),
        "cluster" => Err(refusal("unsupported", "A cluster is stopped on the Sandbox tab's Clusters page.".into(), None)),
        _ => ids
            .iter()
            .find(|r| r.owner_chat == chat && r.name == row.container)
            .map(|r| r.id.clone())
            .ok_or_else(|| refusal("not_found", format!("'{name}' is no longer listed."), None)),
    }
}

/// `sandbox_set_limits(row_id, limits, force)`: the row's chat and name come from the inventory,
/// or from the tab's own id of an app (`app:<chat>/<name>`), never from the caller's text alone.
fn set_limits_answer(inv: Option<&Inventory>, args: &Fields, set: &dyn Fn(&str, &str, u64, f64, bool) -> Value) -> Value {
    let row_id = arg(args, "row_id");
    let (chat, name) = match inv.and_then(|inv| find_row(inv, &row_id)) {
        Some(row) => (row.owner_chat, row.name),
        None => match row_id.strip_prefix("app:").and_then(|id| id.split_once('/')) {
            Some((chat, name)) => (chat.to_string(), name.to_string()),
            None => return refusal("not_found", format!("No row '{row_id}' in the Sandbox tab: refresh it."), None),
        },
    };
    let limits = args.get("limits").unwrap_or(&Value::Null);
    let (memory_mb, cpus) = (limits["memory_mb"].as_u64().unwrap_or(0), limits["cpus"].as_f64().unwrap_or(0.0));
    if memory_mb == 0 && cpus == 0.0 {
        return refusal("invalid", "Give a memory cap in MB, a CPU cap in cores, or both.".into(), None);
    }
    set(&chat, &name, memory_mb, cpus, args.get("force").and_then(Value::as_bool).unwrap_or(false))
}

// ── service changes, Inspect and the budget ─────────────────────────────────────

/// `sandbox_set_budget(patch)`: saves; the save itself puts the saved rows and idle time to
/// work (`settings::take_effect`), so boxes made from now on get the new size.
async fn budget_answer(api: &Api, patch: &Value) -> Value {
    use crate::sandbox::settings;
    let out = match settings::set_budget(api, patch).await {
        Ok(out) => out,
        Err(error) => return refusal("unknown", error, None),
    };
    if let Some(error) = out.get("error").and_then(Value::as_str) {
        return refusal("invalid", error.to_string(), None);
    }
    ok(out)
}

/// A text field of the call, or of the object the page nests it in (`request`, `req`, `args`).
fn pick(args: &Fields, key: &str) -> String {
    let top = arg(args, key);
    if !top.is_empty() {
        return top;
    }
    ["request", "req", "args"].iter().filter_map(|nest| args.get(*nest).and_then(Value::as_object)).map(|inner| arg(inner, key)).find(|v| !v.is_empty()).unwrap_or_default()
}

/// The page's service, build, transfer or cluster click as one [`Change`] for
/// `project_services::submit`: `request` = the call's id, `owner` = the asking chat, `seen` =
/// the generation the page previewed. A click with no verb answers `unsupported`.
///
/// [`Change`]: crate::sandbox::project_services::Change
fn service_change(name: &str, args: &Fields) -> Result<crate::sandbox::project_services::Change, Value> {
    use crate::sandbox::project_services::{Change, Input, Verb};
    use crate::sandbox::vm::{Generation, OwnerKey};
    let action = pick(args, "action");
    let transfer = if name == "sandbox_image_transfer" { Some(transfer_job(args)?) } else { None };
    let (verb, resource) = match (name, action.as_str()) {
        ("sandbox_service_action", "start") => (Verb::Up, pick(args, "service")),
        // Stop keeps the container (compose `stop`); the page's Remove is the one that removes it.
        ("sandbox_service_action", "stop") => (Verb::Stop, pick(args, "service")),
        ("sandbox_service_action", "rebuild") => (Verb::Build, pick(args, "service")),
        ("sandbox_service_action", "update") => (Verb::Update, pick(args, "service")),
        ("sandbox_service_action", "restart") => (Verb::Restart, pick(args, "service")),
        ("sandbox_build_start", _) => (Verb::Build, pick(args, "service")),
        ("sandbox_image_transfer", _) => (Verb::Transfer, transfer.as_ref().map(|(resource, _)| resource.clone()).unwrap_or_default()),
        _ => return Err(refusal("unsupported", format!("'{action}' from {name} is not available in this Ducky yet; nothing ran."), None)),
    };
    let chat = [pick(args, "chat_id"), pick(args, "conv_id")].into_iter().find(|c| !c.is_empty()).unwrap_or_default();
    if chat.is_empty() {
        return Err(refusal("invalid", format!("{name} needs the chat whose service it changes (chat_id)."), None));
    }
    // The project the page names (its stack name, or the compose project `ducky-<hash>-<stack>`);
    // else the one applied project of the chat that runs the service (the stack ledger), else
    // the chat's own lone containers. Two projects running it is never guessed between.
    let given = pick(args, "project");
    let project = if !given.is_empty() {
        stack_of(&chat, &given)
    } else {
        match ledger_projects(&chat, &resource).as_slice() {
            [] => chat.clone(),
            [one] => one.clone(),
            many => return Err(refusal("invalid", format!("'{resource}' runs in several of this chat's projects ({}); say which project. Nothing ran.", many.join(", ")), None)),
        }
    };
    // ponytail: no request id from the page = a fresh one, so a resend is a second job; the
    // page sends `request_id` to make retries land on the first.
    let request = Some(pick(args, "request_id")).filter(|r| !r.is_empty()).unwrap_or_else(crate::api::uuid4);
    let seen = args.get("generation").and_then(Value::as_u64).unwrap_or(0);
    Ok(Change {
        request,
        owner: OwnerKey::new(chat, project),
        resource,
        seen: Generation(seen),
        verb,
        // A transfer's arguments in the order `image_archive::run_transfer` reads them; the
        // grant never goes here (it rides in the job's env).
        args: transfer.map(|(_, job)| job).unwrap_or_default(),
        input: Input::None,
        grant: None,
        last_good: None,
        temps: Vec::new(),
    })
}

/// The Compose page's service as the row its Remove deletes: the asking chat's container
/// whose compose service (or own name) it is; `project` narrows it when the page sends one.
fn service_row(args: &Fields, rows: &[Row]) -> Result<String, Value> {
    let chat = [pick(args, "chat_id"), pick(args, "conv_id")].into_iter().find(|c| !c.is_empty()).unwrap_or_default();
    if chat.is_empty() {
        return Err(refusal("invalid", "sandbox_service_action needs the chat whose service it removes (chat_id).".into(), None));
    }
    let (service, project) = (pick(args, "service"), pick(args, "project"));
    rows.iter()
        .find(|r| {
            let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
            let field = |key: &str| detail[key].as_str().unwrap_or_default().to_string();
            r.kind == "service" && r.owner_chat == chat && (field("service") == service || r.name == service) && (project.is_empty() || in_project(&field("project"), &chat, &stack_of(&chat, &project)))
        })
        .map(|r| r.id.clone())
        .ok_or_else(|| refusal("not_found", format!("No service '{service}' of this chat in the Sandbox tab; nothing was removed."), Some("Refresh the rows, then remove it again.")))
}

/// A service click's job, answered within `wait`: its own answer when it ends in time, else
/// the request's job as it stands (`standing(chat, request)`), still running. A stop or build
/// takes minutes and the panel route ends at 30 s; the Activity page follows the job.
fn submit_within(
    wait: std::time::Duration,
    change: crate::sandbox::project_services::Change,
    submit: impl FnOnce(crate::sandbox::project_services::Change) -> Value + Send + 'static,
    standing: impl FnOnce(&str, &str) -> Vec<Value>,
) -> Value {
    let (chat, request) = (change.owner.chat.clone(), change.request.clone());
    crate::sandbox::project_services::within(wait, move || submit(change), || {
        let mut out = standing(&chat, &request).into_iter().next().unwrap_or_else(|| json!({"job": null}));
        out["ok"] = true.into();
        out["running"] = true.into();
        out
    })
}

/// The names of `chat`'s applied compose projects that run `service`, from the stack ledger.
/// A unit test never reads this install's ledger.
fn ledger_projects(chat: &str, service: &str) -> Vec<String> {
    if cfg!(test) {
        return Vec::new();
    }
    let Ok(stacks) = crate::sandbox::vm::stacks::production() else { return Vec::new() };
    stacks.mine(chat).into_iter().filter(|s| s.services.iter().any(|n| n == service)).map(|s| s.name).collect()
}

/// The stack name of `project` as the page may send it: the stack name itself, or the compose
/// project Ducky runs it as (`stacks::project_name`, `ducky-<hash>-<stack>`).
fn stack_of(chat: &str, project: &str) -> String {
    let prefix = crate::sandbox::vm::stacks::project_name(chat, "");
    project.strip_prefix(prefix.as_str()).filter(|s| !s.is_empty()).unwrap_or(project).to_string()
}

/// A row's `detail.project` names `chat`'s stack `stack` (by its compose project or its own name).
fn in_project(row_project: &str, chat: &str, stack: &str) -> bool {
    row_project == stack || row_project == crate::sandbox::vm::stacks::project_name(chat, stack)
}

/// A stop or restart's check that its project runs the service: the cached rows first; a miss
/// lists the services once more (`relist`) before it refuses. A listing taken before the
/// service came up (the apply's last service, macOS run 50572508195: `web` up and answering,
/// the cache still api and db) refused a stop of a running service.
fn service_present(
    change: crate::sandbox::project_services::Change,
    cached: &[Row],
    relist: impl FnOnce() -> Option<Vec<Row>>,
) -> Result<crate::sandbox::project_services::Change, Value> {
    let Some(missing) = service_missing(&change, cached) else { return Ok(change) };
    match relist() {
        Some(rows) if service_missing(&change, &rows).is_none() => Ok(change),
        _ => Err(missing),
    }
}

/// A stop or restart whose project runs no such service: the refusal, else None.
fn service_missing(change: &crate::sandbox::project_services::Change, rows: &[Row]) -> Option<Value> {
    let (chat, stack, service) = (&change.owner.chat, &change.owner.sandbox, &change.resource);
    let found = rows.iter().any(|r| {
        let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
        let field = |key: &str| detail[key].as_str().unwrap_or_default().to_string();
        r.kind == "service" && r.owner_chat == *chat && (field("service") == *service || r.name == *service) && (stack == chat || in_project(&field("project"), chat, stack))
    });
    (!found).then(|| refusal("not_found", format!("Project '{stack}' of this chat runs no service '{service}'; nothing ran."), Some("Refresh the rows, then try again.")))
}

// ── the Images page: registry logins, image preview, new saved containers ───────────

/// `sandbox_registry_connect(req)` / `sandbox_registry_revoke(project, registry)`: the page's
/// `{connection}`. The secret goes to the credential store only: never in an answer or error.
fn registry_answer(reg: &crate::sandbox::registry::Registry, name: &str, args: &Fields) -> Value {
    use crate::sandbox::registry::Secret;
    let (project, registry) = (pick(args, "project"), pick(args, "registry"));
    let connection = if name == "sandbox_registry_connect" {
        reg.connect_login(&project, &registry, &pick(args, "username"), &Secret::new(pick(args, "secret")))
    } else {
        reg.revoke_login(&project, &registry)
    };
    if connection["state"] == "failed" {
        let error = connection["error"].as_str().unwrap_or("The registry login didn't change.").to_string();
        let mut out = refusal("invalid", error, None);
        out["connection"] = connection;
        return out;
    }
    json!({"ok": true, "connection": connection})
}

/// `sandbox_kube_overview`: the asking chat's cluster (`vm::cluster::ClusterMachine::overview`).
/// Reads only. On Linux no container runs: an empty overview that says why.
async fn kube_overview_answer(chat: &str) -> Value {
    if chat.is_empty() {
        return refusal("invalid", "'sandbox_kube_overview' needs the asking chat (chat_id); nothing ran.".into(), None);
    }
    if let Some(why) = crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster) {
        return json!({"ok": true, "state": "unsupported", "reason": why, "cluster": null, "workloads": [], "claims": []});
    }
    crate::sandbox::vm::cluster::MACHINE.overview(chat).await
}

/// The asking chat (`chat_id`, else `conv_id`), or "".
fn asking_chat(args: &Fields) -> String {
    [pick(args, "chat_id"), pick(args, "conv_id")].into_iter().find(|c| !c.is_empty()).unwrap_or_default()
}

/// `sandbox_image_preview(ref, project)`: source, platform and digest from the registry's
/// manifest or the VM's store. Pulls nothing.
fn preview_answer(reg: &crate::sandbox::registry::Registry, args: &Fields) -> Value {
    use crate::sandbox::registry::Reference;
    use crate::sandbox::vm::run_image::{unresolved_message, Unresolved};
    use crate::sandbox::vm::OwnerKey;
    let image = pick(args, "ref");
    if image.trim().is_empty() {
        return refusal("invalid", "Name an image, like alpine:3.".into(), None);
    }
    let project = pick(args, "project");
    let chat = Some(asking_chat(args)).filter(|c| !c.is_empty()).unwrap_or_else(|| project.clone());
    let owner = OwnerKey::new(chat.clone(), project);
    // The chat's own build (`app:current`, `ducky-<short>/…`) is its local image, as a run reads
    // it; without this the preview looked it up on Docker Hub.
    let asked = image.clone();
    let image = match crate::sandbox::containers::run_name(&owner, &image, &crate::sandbox::builds::history(&chat)) {
        Ok(full) if full.starts_with("localhost/") => full,
        Ok(_) => image,
        Err(why) => return refusal("invalid", why, None),
    };
    let r = Reference::parse(&image);
    let mut preview = json!({"ref": asked, "image": null, "cached": false, "registry": if r.is_local() { "local_only" } else { "reachable" }, "host_platform": reg.platform, "platform_ok": true, "platform_known": false, "source": r.source(), "platform": reg.platform});
    // The store only (`Registry::peek`): asking the registry pulls the image.
    match reg.peek(&owner, &image) {
        Ok(resolved) => {
            preview["image"] = reg.image_info(&image).unwrap_or(Value::Null);
            stored_platform(&mut preview, &reg.platform);
            preview["cached"] = resolved.cached.into();
            preview["describe"] = reg.describe(&image, &resolved).into();
            preview["digest"] = resolved.id.into();
        }
        Err(Unresolved::NotCached) => {
            preview["note"] = format!("{image} isn't on this PC yet; running it pulls it, and its platform is checked then.").into();
        }
        Err(why @ Unresolved::NoGrant { .. }) => {
            preview["registry"] = "needs_login".into();
            preview["error"] = unresolved_message(&image, &why).into();
        }
        Err(why) => return refusal("invalid", unresolved_message(&image, &why), None),
    }
    json!({"ok": true, "preview": preview})
}

/// A stored image's own platform is what runs: one that isn't this PC's previews as not
/// runnable here (an arm64 digest read `platform_ok` on an amd64 PC). Nothing stored: the
/// platform is not known until a run pulls it (`platform_known: false`); the preview never
/// pulls, so it does not claim one (the Mac VM had no copy of an arm64 digest and said ok).
fn stored_platform(preview: &mut Value, host: &str) {
    if let Some(platform) = preview["image"]["platform"].as_str().map(String::from) {
        preview["platform_known"] = true.into();
        preview["platform_ok"] = (platform == host).into();
        preview["platform"] = platform.into();
    }
}

/// The page's `ContainerSpec` as a saved container's [`Spec`](crate::sandbox::containers::Spec).
fn container_spec(page: &Value) -> Result<crate::sandbox::containers::Spec, String> {
    use crate::sandbox::containers::{Data, Port, Spec};
    // ponytail: no table maps a page's mount id to a folder (and no page lists approved
    // folders yet), so a spec naming one is refused rather than mounted blind.
    if page["mounts"].as_array().is_some_and(|m| !m.is_empty()) {
        return Err("Approved folders can't be mounted into a new container in this Ducky yet; remove them and try again.".into());
    }
    let host = crate::sandbox::registry::host_platform();
    let platform = page["platform"].as_str().unwrap_or_default();
    if !platform.is_empty() && platform != host {
        return Err(format!("This PC runs {host} images only; {platform} isn't run here."));
    }
    let words = |key: &str| page[key].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>());
    let command = match (words("command"), words("args")) {
        (None, None) => None,
        (command, args) => Some(command.unwrap_or_default().into_iter().chain(args.unwrap_or_default()).collect()),
    };
    let list = |key: &str| page[key].as_array().cloned().unwrap_or_default();
    // No limit named: an image run's own caps (the containers budget, at most
    // `DEFAULT_MEMORY_MB`), never none: a create with no limits was refused as 0 MB.
    let room = crate::sandbox::resource_control::budgets().containers;
    Ok(Spec {
        name: page["name"].as_str().unwrap_or_default().to_string(),
        image: page["image"].as_str().unwrap_or_default().to_string(),
        command,
        ports: list("ports").iter().map(|p| Port { container: p["guest_port"].as_u64().unwrap_or(0) as u16, host: p["host_port"].as_u64().unwrap_or(0) as u16 }).collect(),
        data: list("volumes").iter().map(|v| Data { name: v["name"].as_str().unwrap_or_default().into(), target: v["guest"].as_str().unwrap_or_default().into() }).collect(),
        env: page["env"].as_object().map(|env| env.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default(),
        memory_mb: page["limits"]["memory_mb"].as_u64().filter(|mb| *mb > 0).unwrap_or_else(|| room.memory_mb.min(crate::sandbox::containers::DEFAULT_MEMORY_MB)),
        cpus: page["limits"]["cpus"].as_f64().filter(|c| *c > 0.0).unwrap_or_else(|| f64::from(room.cpus)),
        ..Spec::default()
    })
}

/// `sandbox_container_create(spec, generation)`: through the saved containers on Ducky's VM
/// (`containers::with_live`), answered by `containers::saved_reply`.
fn create_answer(args: &Fields) -> Value {
    use crate::sandbox::{containers, paths};
    let page = args.get("spec").cloned().unwrap_or(Value::Null);
    let chat = Some(asking_chat(args)).filter(|c| !c.is_empty()).or_else(|| page["chat_id"].as_str().map(String::from)).unwrap_or_default();
    if chat.is_empty() {
        return refusal("invalid", "sandbox_container_create needs the chat whose sandbox runs it (chat_id).".into(), None);
    }
    let spec = match container_spec(&page) {
        Ok(spec) => spec,
        Err(error) => return refusal("invalid", error, None),
    };
    let project = Some(page["project"].as_str().unwrap_or_default().to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| chat.clone());
    let root = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    let owner = crate::sandbox::vm::OwnerKey::new(chat.clone(), project.clone());
    let name = spec.name.clone();
    create_job(crate::sandbox::project_services::operations(), owner, &name, CREATE_WAIT, move || {
        match containers::with_live(&chat, &project, &root, |ctx| containers::saved_reply(&spec.name, containers::create(ctx, &spec))) {
            Ok(out) => out,
            Err(error) => refusal("disconnected", error, Some("Open the Sandbox tab's Linux setup.")),
        }
    })
}

/// How long the tab's create waits before answering with its job. Its call gives up at 30 s,
/// and a VM wake or an image pull takes minutes (S9.23: the create timed out and left no job).
const CREATE_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// The tab's create as a job in the one journal, so the jobs strip, `sandbox_job` and the agent
/// see it and a failure stays on the job. A refusal within `wait` (a taken port, with its
/// suggestion) comes back as the answer itself, as before.
fn create_job(ops: &'static crate::sandbox::operations::Operations, owner: OwnerKey, name: &str, wait: std::time::Duration, work: impl FnOnce() -> Value + Send + 'static) -> Value {
    use crate::sandbox::operations::{Action, Request};
    use crate::sandbox::vm::{JobSpec, OperationKey};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    // A new key every click: the work is never replayed after an exit (`spawn_local`).
    let request = Request {
        key: OperationKey(format!("create/tab/{}/{name}/{nanos}", owner.chat)),
        owner: owner.clone(),
        resource: name.into(),
        generation: Generation(0),
        action: Action::Run(JobSpec { program: "container".into(), args: vec!["create".into(), name.into()], cwd: None, env: Vec::new(), timeout: std::time::Duration::from_secs(3600) }),
        heavy: false,
        temps: Vec::new(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let started = ops.spawn_local(request, move || {
        let out = work();
        let failed = (out["ok"] != true).then(|| out["error"].as_str().unwrap_or("The container was not created.").to_string());
        let _ = tx.send(out);
        failed.map_or(Ok(()), Err)
    });
    let job = match started {
        Ok(job) => job,
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    if let Ok(out) = rx.recv_timeout(wait) {
        if out["ok"] != true {
            return out;
        }
    }
    let job = ops.status(job.id, &owner).unwrap_or(job);
    let page = page_job(&job, &[]);
    json!({"ok": true, "name": name, "generation": 1, "job": page, "row_id": page["row_id"]})
}

// ── the Projects page: compose preview, apply and the service list ────────────────

use crate::sandbox::compose_preview;
use crate::sandbox::project_services::{Change, Input, Verb};
use crate::sandbox::vm::{Generation, OwnerKey};

/// One preview's inputs, kept by its token so apply rebuilds the same `Request`.
#[derive(Clone, Debug)]
struct Kept {
    chat: String,
    project: String,
    root: PathBuf,
    files: Vec<PathBuf>,
    profiles: Vec<String>,
    /// (service, plan action) for each service the preview changes.
    changed: Vec<(String, &'static str)>,
    expires: u64,
}

type KeptStore = std::sync::Mutex<Vec<(String, Kept)>>;

static KEPT: KeptStore = std::sync::Mutex::new(Vec::new());

/// Previews kept per chat; a newer one drops the oldest.
const KEPT_PER_CHAT: usize = 4;

fn keep(store: &KeptStore, token: &str, kept: Kept, now: u64) {
    let mut all = store.lock().unwrap_or_else(|poison| poison.into_inner());
    all.retain(|(t, k)| k.expires >= now && t != token);
    let chat = kept.chat.clone();
    all.push((token.to_string(), kept));
    while all.iter().filter(|(_, k)| k.chat == chat).count() > KEPT_PER_CHAT {
        if let Some(i) = all.iter().position(|(_, k)| k.chat == chat) {
            all.remove(i);
        }
    }
}

/// The inputs kept for `token`, dropped on use; an expired one is gone.
fn take(store: &KeptStore, token: &str, now: u64) -> Option<Kept> {
    let mut all = store.lock().unwrap_or_else(|poison| poison.into_inner());
    let i = all.iter().position(|(t, _)| t == token)?;
    let (_, kept) = all.remove(i);
    (kept.expires >= now).then_some(kept)
}

/// Where preview revisions live: Ducky's own stack state, outside every sandbox.
fn compose_dir() -> PathBuf {
    crate::sandbox::vm::stacks::default_root().join("previews")
}

/// The page's compose files as paths inside `root`. One outside it (another chat's
/// sandbox, a `..` step) is refused before compose ever reads it.
fn compose_files(root: &Path, names: &[String]) -> Result<Vec<PathBuf>, Value> {
    use crate::sandbox::paths::norm;
    if names.is_empty() {
        return Err(refusal("invalid", "Pick a compose file; nothing was read.".into(), None));
    }
    let inside = norm(root);
    names
        .iter()
        .map(|name| {
            let path = Path::new(name);
            let full = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
            if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) || !norm(&full).starts_with(&inside) {
                return Err(refusal("forbidden", format!("{name} is outside this chat's sandbox; nothing was read."), None));
            }
            Ok(full)
        })
        .collect()
}

/// `sandbox_compose_preview(inputs)`: the files are checked to sit in `root`, resolved,
/// then planned by `compose_preview::preview`. A clean preview's inputs are kept by its
/// token (`token` in the answer) for apply.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // blocking already: it runs the compose resolve (the panel's blocking pool)
fn preview_with(chat: &str, root: &Path, inputs: &Value, dir: &Path, store: &KeptStore, now: u64, resolve: impl FnOnce(&Path, &str) -> Result<String, String>, facts: impl FnOnce(&str) -> compose_preview::Facts) -> Value {
    let strings = |key: &str| -> Vec<String> { inputs.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect() };
    let files = match compose_files(root, &strings("files")) {
        Ok(files) => files,
        Err(refused) => return refused,
    };
    let profiles = strings("profiles");
    // The project is the file's own top-level `name:`, as compose names it, else its folder:
    // the resolve's `-p` overrides `name:`, so the folder alone named every project after it.
    let own_name = std::fs::read_to_string(&files[0]).ok().and_then(|text| serde_norway::from_str::<Value>(&text).ok()).and_then(|model| model["name"].as_str().map(String::from)).filter(|n| !n.is_empty());
    let folder = own_name.unwrap_or_else(|| files[0].parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    // ponytail: compose resolves the base file; override files are read and fingerprinted by preview, not merged into the model.
    let resolved: Value = match resolve(&files[0], &folder).and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string())) {
        Ok(model) => model,
        Err(error) => return refusal("invalid", error, None),
    };
    let project = resolved.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&folder).to_string();
    let facts = facts(&project);
    let req = compose_preview::Request { owner: chat, root, files: &files, profiles: &profiles, env: &[], resolved: &resolved, joined: &[] };
    let preview = compose_preview::preview(&req, &facts, dir, now);
    if let Some(id) = &preview.id {
        let changed = preview.services.iter().filter(|s| s.action != "unchanged").map(|s| (s.name.clone(), s.action)).collect();
        keep(store, id, Kept { chat: chat.to_string(), project, root: root.to_path_buf(), files, profiles, changed, expires: preview.expires_at }, now);
    }
    page_preview(&preview)
}

/// The preview as `ComposeProject.tsx`'s `ComposePreview` reads it. `token` is "" when the
/// preview found problems (nothing to apply). Fields the backend can't fill go out empty.
fn page_preview(preview: &compose_preview::Preview) -> Value {
    let (mut errors, mut conflicts, mut short) = (Vec::new(), Vec::new(), Vec::new());
    for p in &preview.problems {
        match p.kind {
            "port" => conflicts.push(p.message.clone()),
            "shortfall" => short.push(p.message.clone()),
            // 0 = the line wasn't found (the page shows the file alone).
            _ => errors.push(json!({"file": p.file.clone().unwrap_or_default(), "line": p.line.unwrap_or(0), "field": p.field.clone().or_else(|| p.service.clone()).unwrap_or_default(), "message": p.message})),
        }
    }
    conflicts.extend(preview.outage.iter().map(|s| format!("{s} is interrupted while its dependency changes")));
    let retained: Vec<&str> = preview.volumes.iter().filter_map(|v| v.strip_prefix("retain ")).collect();
    let services: Vec<Value> = preview
        .services
        .iter()
        .map(|s| {
            let exposure: Vec<&String> = preview.ports.iter().filter(|p| p.contains(&format!("-> {}:", s.name))).collect();
            let kept: Vec<&String> = s.mounts.iter().filter(|m| retained.contains(&m.as_str())).collect();
            json!({
                "name": s.name,
                "change": if s.action == "stop" { "remove" } else { s.action },
                "dependsOn": s.depends_on,
                // ponytail: no `from` yet: the running copy is known by image id only, not by name.
                "image": s.image.as_ref().map_or(json!({}), |to| json!({"to": to})),
                "mounts": s.mounts,
                "retainedData": kept,
                "exposure": exposure,
            })
        })
        .collect();
    let mut note: Vec<String> = short.clone();
    note.extend(preview.pending.iter().map(|p| format!("not checked yet: {p}")));
    json!({
        "ok": true,
        "token": preview.id.clone().unwrap_or_default(),
        "errors": errors,
        "services": services,
        "conflicts": conflicts,
        // ponytail: free room isn't measured for the panel; fits = no shortfall found.
        "capacity": {"memoryMb": 0, "cpus": 0, "fits": short.is_empty(), "note": (!note.is_empty()).then(|| note.join("; "))},
    })
}

/// `sandbox_compose_apply(token)`: `ApplyResult`. `compose_preview::confirm` rechecks the
/// kept inputs; then each changed service goes through the checked path (`submit`). An
/// unknown, expired, used or changed preview starts nothing: `{stale: true}`, "Preview again."
fn apply_with(args: &Fields, dir: &Path, store: &KeptStore, now: u64, facts: impl FnOnce(&Kept) -> compose_preview::Facts, generation: impl Fn(&OwnerKey, &str) -> Result<Generation, String>, mut submit: impl FnMut(Change) -> Result<Value, String>) -> Value {
    let stale = |error: String| {
        let mut out = refusal("stale_generation", error, Some("Preview again."));
        out["stale"] = true.into();
        out
    };
    let token = pick(args, "token");
    let Some(kept) = take(store, &token, now) else {
        return stale("That preview is unknown or expired; nothing was started.".into());
    };
    let asking = asking_chat(args);
    if !asking.is_empty() && asking != kept.chat {
        return stale("That preview belongs to another chat; nothing was started.".into());
    }
    let req = compose_preview::Request { owner: &kept.chat, root: &kept.root, files: &kept.files, profiles: &kept.profiles, env: &[], resolved: &Value::Null, joined: &[] };
    let checked = match compose_preview::confirm(dir, &token, &req, &facts(&kept), now) {
        Ok(checked) => checked,
        Err(error) => return stale(error),
    };
    let folder = kept.files[0].parent().map_or_else(|| kept.root.clone(), Path::to_path_buf);
    let owner = OwnerKey::new(kept.chat.clone(), kept.project.clone());
    let mut jobs = Vec::new();
    for (service, action) in &kept.changed {
        let verb = match *action {
            "create" => Verb::Up,
            "replace" => Verb::Update,
            _ => Verb::Down,
        };
        let input = if verb == Verb::Down { Input::None } else { Input::Compose { model: checked.clone(), root: folder.clone(), joined: Vec::new() } };
        // `confirm` just checked the running services, so the generation now is the one seen.
        let started = generation(&owner, service).and_then(|seen| {
            submit(Change { request: format!("{token}/{service}"), owner: owner.clone(), resource: service.clone(), seen, verb, args: Vec::new(), input, grant: None, last_good: None, temps: Vec::new() })
        });
        match started {
            Ok(job) => jobs.push(job),
            Err(message) => return json!({"ok": false, "stale": false, "failure": {"service": service, "message": message, "previousImageId": null, "currentImageId": null, "irreversible": []}, "jobs": jobs}),
        }
    }
    json!({"ok": true, "jobs": jobs})
}

/// The `Facts` a preview and its apply both read, built the same way both times: the
/// inventory's cached services, the project's volumes from the one store, the VM's arch.
fn live_facts(chat: &str, project: &str, root: &Path) -> compose_preview::Facts {
    use crate::sandbox::{containers, inventory, vm::stacks::project_name};
    let labels = [project.to_string(), project_name(chat, project)];
    let current = inventory::services()
        .into_iter()
        .filter(|s| s.owner == chat && labels.contains(&s.project))
        .map(|s| (s.service, compose_preview::Running { hash: s.revision, image_id: Some(s.image).filter(|i| !i.is_empty()), ports: s.ports }))
        .collect();
    let volumes = containers::with_live(chat, project, root, |ctx| ctx.volumes.list(chat).into_iter().filter(|v| v.key.project == project).map(|v| v.key.name).collect()).unwrap_or_default();
    compose_preview::Facts {
        arch: if std::env::consts::ARCH == "aarch64" { "arm64" } else { "amd64" }.into(),
        current,
        volumes,
        // ponytail: free room isn't measured here; the containers budget and the watchdog hold the caps.
        free_disk_mb: u64::MAX,
        free_memory_mb: u64::MAX,
        free_cpus: f64::MAX,
        ..Default::default()
    }
}

fn compose_preview_live(args: &Fields) -> Value {
    use crate::sandbox::{paths, vm::stacks};
    let chat = asking_chat(args);
    if chat.is_empty() {
        return refusal("invalid", "The Compose page didn't say which chat it is; nothing was read.".into(), None);
    }
    let root = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    // Reads state only: a sleeping VM stays asleep and the preview answers `disconnected`.
    // A running VM without docker-compose yet gets it (`live_runner_fetching`, in the
    // background), as the first sandbox_stack_up does: the page is told to preview again.
    let runner = match stacks::live_runner_fetching(&chat) {
        Ok(runner) => runner,
        Err(error) if error == stacks::FETCHING_COMPOSE => return refusal("setting_up", error, None),
        Err(error) if stacks::vm_away(&error) => return refusal("disconnected", error, Some("Start Ducky's VM from the Sandbox tab, then preview again.")),
        Err(error) => return refusal("unavailable", error, None),
    };
    let inputs = args.get("inputs").cloned().unwrap_or_else(|| Value::Object(args.clone()));
    let facts_root = root.clone();
    preview_with(&chat, &root, &inputs, &compose_dir(), &KEPT, compose_preview::now_secs(), |file, project| stacks::Runner::resolve(&runner, file, project), |project| {
        live_facts(&chat, project, &facts_root)
    })
}

/// How deep and how many: a sandbox can hold a whole repo.
const COMPOSE_FILES_DEPTH: usize = 6;
const COMPOSE_FILES_MAX: usize = 200;
/// Folders never searched: dependencies and build output, never a project's own file.
const COMPOSE_FILES_SKIP: [&str; 3] = ["node_modules", ".git", "target"];

/// `compose*.y(a)ml` or `docker-compose*.y(a)ml`, any case.
fn is_compose_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    (n.starts_with("compose") || n.starts_with("docker-compose")) && (n.ends_with(".yml") || n.ends_with(".yaml"))
}

/// `sandbox_compose_files(chat_id)`: the compose files in `root`, as `/` paths from it (what
/// the preview takes), sorted. Never follows a link or junction, and skips anything that
/// resolves outside `root`. Reads folders only: no VM, no engine.
#[allow(clippy::disallowed_methods)] // blocking already: it runs on the panel's blocking pool
fn compose_file_list(root: &Path) -> Value {
    use crate::sandbox::paths::norm;
    let base = norm(root);
    let (mut files, mut truncated) = (Vec::new(), false);
    let mut dirs = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            // A link or junction is never followed, wherever it points (Rust counts junctions as links).
            if kind.is_symlink() || !norm(&path).starts_with(&base) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                if depth + 1 < COMPOSE_FILES_DEPTH && !COMPOSE_FILES_SKIP.contains(&name.as_str()) {
                    dirs.push((path, depth + 1));
                }
            } else if kind.is_file() && is_compose_file(&name) {
                if files.len() == COMPOSE_FILES_MAX {
                    truncated = true;
                    continue;
                }
                let rel = path.strip_prefix(root).unwrap_or(&path);
                files.push(rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/"));
            }
        }
    }
    files.sort();
    json!({"ok": true, "files": files.iter().map(|p| json!({"path": p})).collect::<Vec<_>>(), "truncated": truncated})
}

fn compose_files_live(args: &Fields) -> Value {
    let chat = asking_chat(args);
    if chat.is_empty() {
        return json!({"ok": true, "files": [], "truncated": false, "reason": "The Compose page didn't say which chat it is, so no folder was read."});
    }
    match crate::sandbox::paths::sandbox_dir(&chat, false) {
        Ok(root) => compose_file_list(&root),
        Err(error) => refusal("invalid", error, None),
    }
}

/// How long the Compose page's apply waits for its jobs: a build or pull runs for minutes and
/// the panel call ends at 30 s. Past it the apply answers the jobs started so far (running);
/// they go on, and the Activity page follows them.
const APPLY_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

fn compose_apply_live(args: &Fields) -> Value {
    use crate::sandbox::project_services;
    let (owned, token, chat) = (args.clone(), pick(args, "token"), asking_chat(args));
    let apply = move || {
        apply_with(
            &owned,
            &compose_dir(),
            &KEPT,
            compose_preview::now_secs(),
            |kept| live_facts(&kept.chat, &kept.project, &kept.root),
            |owner, service| project_services::Checks::generation(project_services::checks(), owner, service),
            |change| project_services::submit(project_services::operations(), project_services::checks(), change),
        )
    };
    project_services::within(APPLY_WAIT, apply, || json!({"ok": true, "jobs": project_services::started(project_services::operations(), &chat, &token)}))
}

/// `sandbox_compose_services()`: `{services: ServiceState[]}` from the inventory's cache (no
/// engine call, a sleeping VM stays asleep); the asking chat's only when it says which.
fn services_answer(list: Vec<crate::sandbox::resource_control::Service>, chat: &str) -> Value {
    let services: Vec<Value> = list
        .into_iter()
        .filter(|s| chat.is_empty() || s.owner == chat)
        .map(|s| {
            let status = match (s.running, s.restarting, s.healthy) {
                (_, true, _) => "waiting",
                (true, _, Some(true)) => "ready",
                (true, _, Some(false)) => "unhealthy",
                (true, _, None) => "running",
                _ => "stopped",
            };
            let mut out = json!({"name": s.service, "status": status, "imageId": s.image, "shell": s.running, "project": s.project, "owner": s.owner, "row": s.row});
            if !s.running {
                out["shellReason"] = "the service isn't running".into();
            }
            out
        })
        .collect();
    json!({"ok": true, "services": services})
}

// ── the Activity page: jobs, one job, cancel, timeline ─────────────────────────────

use crate::sandbox::operations::{Job, JobState, OpError};

type JobList<'a> = &'a dyn Fn(&str) -> Vec<Job>;

/// The chats whose jobs the tab may show: the asking chat, else every chat with a row.
fn job_chats(args: &Fields, rows: &[Row]) -> Vec<String> {
    let asking = asking_chat(args);
    if !asking.is_empty() {
        return vec![asking];
    }
    let mut chats: Vec<String> = rows.iter().map(|r| r.owner_chat.clone()).filter(|c| !c.is_empty()).collect();
    chats.sort();
    chats.dedup();
    chats
}

/// One job as `SandboxJob` (panel.ts). `started` is 0: the journal keeps no times.
fn page_job(job: &Job, rows: &[Row]) -> Value {
    let (state, error) = match &job.state {
        JobState::Queued => ("queued", None),
        JobState::Running => ("running", None),
        JobState::Succeeded => ("done", None),
        JobState::Failed(why) | JobState::Uncertain(why) => ("failed", Some(why.clone())),
        JobState::Cancelled => ("cancelled", None),
        JobState::Interrupted => ("failed", Some("Ducky stopped before the engine finished it; run it again.".to_string())),
    };
    // The operation key starts with the verb word (`up/<request>/<sandbox>/<service>@<gen>`).
    let action = job.key.0.split('/').next().unwrap_or_default();
    let service_of = |r: &Row| serde_json::from_str::<Value>(&r.detail).ok().and_then(|d| d["service"].as_str().map(String::from));
    let row_id = rows.iter().find(|r| r.owner_chat == job.owner.chat && (r.name == job.resource || service_of(r).as_deref() == Some(job.resource.as_str()))).map(|r| r.id.clone());
    json!({
        "id": job.id.to_string(),
        "job_id": job.id,
        "row_id": row_id,
        "action": action,
        "kind": format!("service {action}"),
        "resource": job.resource,
        // Every chat's jobs share the page when no chat asks: each names its own.
        "chat": job.owner.chat,
        "state": state,
        "started": 0,
        "ended": null,
        "error": error,
        "lines": job.progress,
    })
}

/// The job `job_id` names among the chats the caller may see.
fn find_job(args: &Fields, list: JobList) -> Option<Job> {
    let id = pick(args, "job_id").trim().parse::<u64>().ok().or_else(|| args.get("job_id").and_then(Value::as_u64))?;
    tab_jobs(args, list).into_iter().find(|job| job.id == id)
}

/// The jobs the caller may see: the asking chat's, else every chat's (`list("")`). Read from
/// the journal, never from the rows: a chat whose only job failed has no row, so an agent's
/// failed create and the tab's own were missing from the tab (S9.23).
fn tab_jobs(args: &Fields, list: JobList) -> Vec<Job> {
    list(&asking_chat(args))
}

fn no_job(args: &Fields) -> Value {
    refusal("not_found", format!("No job '{}' in the Sandbox tab.", pick(args, "job_id")), None)
}

/// `sandbox_jobs(cursor, limit)`: `SandboxPage<SandboxJob>`, newest first.
#[cfg(test)]
fn jobs_answer(args: &Fields, rows: &[Row], list: JobList) -> Value {
    jobs_answer_with(args, rows, list, &[])
}

/// [`jobs_answer`] with the tab's own Start / Stop / Restart jobs (`tab_job`) first, newest
/// first: they ran outside the journal, so Activity said "No jobs yet" after a stack Stop.
fn jobs_answer_with(args: &Fields, rows: &[Row], list: JobList, tab: &[Value]) -> Value {
    let chat = asking_chat(args);
    let mut all: Vec<Value> = tab.iter().rev().filter_map(|job| tab_job_item(job, rows, &chat)).collect();
    let mut journal: Vec<Job> = tab_jobs(args, list);
    journal.sort_by(|a, b| b.id.cmp(&a.id));
    all.extend(journal.iter().map(|job| page_job(job, rows)));
    let from = pick(args, "cursor").parse::<usize>().unwrap_or(0).min(all.len());
    let limit = args.get("limit").and_then(Value::as_u64).map_or(100, |l| l.clamp(1, 500) as usize);
    let to = (from + limit).min(all.len());
    json!({"ok": true, "items": all[from..to].to_vec(), "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// One tab job (`tab-sandbox_action-<action>-<row id>-<generation>`) as `SandboxJob`; with an
/// asking chat, only a job on one of its rows (a project row names its chat).
fn tab_job_item(job: &Value, rows: &[Row], chat: &str) -> Option<Value> {
    let id = job["id"].as_str()?;
    let (action, rest) = id.strip_prefix("tab-sandbox_action-")?.split_once('-')?;
    let target = rest.rsplit_once('-').map_or(rest, |(target, _)| target);
    let owner = match target.strip_prefix("stack:") {
        Some(stack) => stack.split_once('/').map(|(owner, _)| owner.to_string()),
        None => rows.iter().find(|r| r.id == target).map(|r| r.owner_chat.clone()),
    };
    if !chat.is_empty() && owner.as_deref() != Some(chat) {
        return None;
    }
    let resource = target.strip_prefix("stack:").and_then(|s| s.split_once('/')).map(|(_, project)| project.to_string())
        .or_else(|| rows.iter().find(|r| r.id == target).map(|r| r.name.clone()))
        .unwrap_or_else(|| target.to_string());
    Some(json!({
        "id": id,
        "row_id": target,
        "action": action,
        "kind": format!("tab {action}"),
        "resource": resource,
        "state": job["state"],
        "started": job["started"].as_u64().unwrap_or(0),
        "ended": job["ended"],
        "error": job["error"],
        "lines": [],
    }))
}

/// `sandbox_job(job_id)`: `{job}` (VolumesPage's `VolumeJob` reads the same fields).
fn job_answer(args: &Fields, rows: &[Row], list: JobList) -> Value {
    match find_job(args, list) {
        Some(job) => json!({"ok": true, "job": page_job(&job, rows)}),
        None => no_job(args),
    }
}

/// `sandbox_job_cancel(job_id)`: the owner comes from the journal, never the arguments.
fn cancel_job(args: &Fields, rows: &[Row], list: JobList, cancel: impl FnOnce(u64, &OwnerKey) -> Result<Job, OpError>) -> Value {
    let Some(job) = find_job(args, list) else { return no_job(args) };
    if !matches!(job.state, JobState::Queued | JobState::Running) {
        let mut out = refusal("already_done", crate::sandbox::tools::agent_actions::ALREADY_DONE.into(), None);
        out["job"] = page_job(&job, rows);
        return out;
    }
    match cancel(job.id, &job.owner) {
        Ok(job) => json!({"ok": true, "job": page_job(&job, rows), "cancel_requested": true}),
        Err(OpError::NotFound | OpError::NotOwner) => no_job(args),
        Err(error) => refusal("conflict", error.to_string(), None),
    }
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

/// Every event the store keeps for (chat, project), oldest first. The tab reads every owner.
fn stored_events(chat: &str, project: &str) -> Vec<crate::sandbox::events::Event> {
    let store = crate::sandbox::events::store();
    let (mut out, mut after) = (Vec::new(), 0);
    while let Ok(page) = store.page(Reader::Ui, chat, project, after, 1000) {
        out.extend(page.events);
        match page.next {
            Some(next) if next > after => after = next,
            _ => break,
        }
    }
    out
}

/// `sandbox_timeline(job_id, filter)`: `TimelineReply`, the job's service's events oldest first.
// ponytail: events carry no job id in production (`op_id` is unset), so the job's service stands in for it.
fn timeline_answer(args: &Fields, list: JobList, events: &dyn Fn(&str, &str) -> Vec<crate::sandbox::events::Event>) -> Value {
    use crate::sandbox::events::Kind;
    let Some(job) = find_job(args, list) else { return no_job(args) };
    let filter = args.get("filter").cloned().unwrap_or(Value::Null);
    let service = filter["service"].as_str().filter(|s| !s.is_empty()).unwrap_or(&job.resource).to_string();
    let since = filter["since"].as_u64().unwrap_or(0);
    let mut list: Vec<(u64, u64, Value)> = events(&job.owner.chat, &job.owner.sandbox)
        .into_iter()
        .filter(|e| e.draft.service == service)
        .map(|e| {
            let d = &e.draft;
            let kind = match d.kind {
                Kind::Lifecycle | Kind::Health | Kind::Exit => "state",
                Kind::Limit | Kind::Stats => "stats",
                Kind::Build | Kind::Operation => "stage",
            };
            (utc_ms(&e.at), e.seq, json!({"at": utc_ms(&e.at), "kind": kind, "text": d.said(), "service": d.service}))
        })
        .filter(|(at, _, _)| *at >= since)
        .collect();
    list.sort_by_key(|(at, seq, _)| (*at, *seq));
    json!({"ok": true, "jobId": job.id.to_string(), "events": list.into_iter().map(|(_, _, e)| e).collect::<Vec<_>>(), "gaps": []})
}

// ── the Builds page: history, watch, cancel ─────────────────────────────────────

use crate::sandbox::builds::{History, Record};

type BuildHistory<'a> = &'a dyn Fn(&str) -> History;

/// One build as `BuildsPage.tsx`'s `BuildRecord`. `id` is the build's job id (unique, names its chat).
fn page_build(r: &Record) -> Value {
    let running = r.result == "running";
    let stages: Vec<Value> = r
        .stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let status = match r.result.as_str() {
                "running" => "running",
                "failed" if r.failed_stage.as_deref() == Some(s.name.as_str()) => "failed",
                "cancelled" => "cancelled",
                _ => "done",
            };
            json!({"id": i.to_string(), "name": s.name, "status": status, "cached": (s.steps > 0 && s.unknown == 0).then_some(s.cached == s.steps), "elapsed_s": null})
        })
        .collect();
    // ponytail: a stage's log is one text; lines are split here and stamped with the build's start.
    let log: Vec<Value> = r
        .stages
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.log.lines().map(move |text| json!({"at": r.started, "stream": "stdout", "text": text, "stage": i.to_string()})))
        .collect();
    json!({
        "id": r.job,
        "build": r.id,
        "source": "chat",
        "status": r.result,
        "request": {"context": r.context, "dockerfile": "", "target": null, "platform": r.platform, "tag": r.target, "cache": if r.no_cache { "no_cache" } else { "normal" }},
        "revision": r.revision,
        "started": r.started,
        "finished": (!running).then_some(r.started + r.seconds),
        "stages": stages,
        "cache": r.stages_known.then(|| json!({"hits": r.stages.iter().map(|s| s.cached).sum::<usize>(), "misses": r.stages.iter().map(|s| s.built).sum::<usize>()})),
        "image": r.image_id,
        "log": log,
        "log_truncated": false,
        "changed_inputs": r.changes,
        "error": r.error,
    })
}

/// The chats' records: the asking chat's, else every chat with a row. Each record stays
/// with the chat whose history holds it.
fn chat_builds(args: &Fields, rows: &[Row], history: BuildHistory) -> Vec<Record> {
    build_chats(args, rows, crate::sandbox::builds::chats).iter().flat_map(|chat| history(chat).records.into_iter().map(move |mut r| {
        r.chat = chat.clone();
        r
    })).collect()
}

/// Whose builds the page shows: the asking chat's; else every chat with a row and every chat
/// with a build history (`saved`). A chat with builds but no live row (its containers gone,
/// the VM asleep) was missing, so the page listed no build at all.
fn build_chats(args: &Fields, rows: &[Row], saved: impl FnOnce() -> Vec<String>) -> Vec<String> {
    let mut chats = job_chats(args, rows);
    if asking_chat(args).is_empty() {
        chats.extend(saved());
        chats.sort();
        chats.dedup();
    }
    chats
}

fn find_build(args: &Fields, rows: &[Row], history: BuildHistory) -> Result<Record, Value> {
    let id = pick(args, "job_id");
    chat_builds(args, rows, history).into_iter().find(|r| r.job == id).ok_or_else(|| refusal("not_found", format!("No build '{id}' in the Sandbox tab."), None))
}

/// `sandbox_build_history(cursor, limit)`: `SandboxPage<BuildRecord>`, newest first.
fn build_history_answer(args: &Fields, rows: &[Row], history: BuildHistory) -> Value {
    let mut all = chat_builds(args, rows, history);
    all.sort_by(|a, b| b.started.total_cmp(&a.started).then(b.id.cmp(&a.id)));
    let from = pick(args, "cursor").parse::<usize>().unwrap_or(0).min(all.len());
    let limit = args.get("limit").and_then(Value::as_u64).map_or(100, |l| l.clamp(1, 500) as usize);
    let to = (from + limit).min(all.len());
    let items: Vec<Value> = all[from..to].iter().map(page_build).collect();
    json!({"ok": true, "items": items, "builds": items, "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// `sandbox_build_watch(job_id)`: `{build}` as builds.rs last recorded it.
// ponytail: `vm::build` hands its output back only once podman exits, so a running build shows no new lines until it ends.
fn build_watch_answer(args: &Fields, rows: &[Row], history: BuildHistory) -> Value {
    match find_build(args, rows, history) {
        Ok(record) => json!({"ok": true, "build": page_build(&record)}),
        Err(refused) => refused,
    }
}

/// `sandbox_build_cancel(job_id)`: `builds::cancel` for the chat whose history holds the build.
fn cancel_build(args: &Fields, rows: &[Row], history: BuildHistory, cancel: Option<impl FnOnce(&str, u64) -> Result<(), String>>) -> Value {
    let record = match find_build(args, rows, history) {
        Ok(record) => record,
        Err(refused) => return refused,
    };
    let Some(cancel) = cancel else { return no_engine() };
    match cancel(&record.chat, record.id) {
        Ok(()) => {
            let now = history(&record.chat).records.into_iter().find(|r| r.id == record.id).unwrap_or(record);
            json!({"ok": true, "build": page_build(&now), "cancel_requested": true})
        }
        Err(error) => refusal("conflict", error, None),
    }
}

// ── row commands: shared networks, processes, project clear ───────────────────────

use crate::sandbox::vm::networks::{self, Member};

/// The tab's row `generation`: the number `sandbox_rows` answered (`rows::generation`, the
/// newest change to the rows). The snapshots' revision moved on every listing, so a
/// network join or clear was refused as stale while stacks ran.
fn rows_generation(inv: Option<&Inventory>) -> u64 {
    crate::sandbox::rows::generation(inv)
}

fn stale_rows() -> Value {
    refusal("stale_generation", "The Sandbox tab's rows changed since you picked them; nothing ran.".into(), Some("Look at the rows again, then retry."))
}

/// Join or leave one shared network for `me`, its containers as `members`, after the
/// generation check. The person's click is the Allow (`networks::allow_prompt`).
fn network_answer<E: crate::sandbox::vm::Commands + ?Sized>(engine: &E, ledger: &networks::Ledger, join: bool, me: &networks::Chat, name: &str, members: &[Member], seen: Option<u64>, current: u64) -> Value {
    if seen != Some(current) {
        return stale_rows();
    }
    let done = if join { networks::join(engine, ledger, me, name, members) } else { networks::leave(engine, ledger, me, name) };
    done.unwrap_or_else(|error| refusal("conflict", error, None))
}

/// `sandbox_network_join|leave(row_ids, generation)`: `row_ids` is `[networkId, project]`
/// (`NetworksPage.tsx`); the project's chat and containers come from the inventory.
fn network_live(join: bool, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{paths, vm};
    let ids: Vec<String> = args.get("row_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    let [network, project] = ids.as_slice() else {
        return refusal("invalid", "A network change names [network, project]; nothing ran.".into(), None);
    };
    let name = network.strip_prefix(networks::PREFIX).unwrap_or(network.as_str());
    let rows: Vec<Row> = inv.map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
    let project_of = |r: &Row| serde_json::from_str::<Value>(&r.detail).ok().and_then(|d| d["project"].as_str().map(String::from)).unwrap_or_default();
    let chat = Some(asking_chat(args)).filter(|c| !c.is_empty()).or_else(|| rows.iter().find(|r| project_of(r) == *project).map(|r| r.owner_chat.clone())).unwrap_or_default();
    if chat.is_empty() {
        return refusal("not_found", format!("No project '{project}' in the Sandbox tab."), None);
    }
    let members: Vec<Member> = rows
        .iter()
        .filter(|r| r.kind == "service" && r.owner_chat == chat && project_of(r) == *project)
        .map(|r| {
            let service = serde_json::from_str::<Value>(&r.detail).ok().and_then(|d| d["service"].as_str().map(String::from)).filter(|s| !s.is_empty()).unwrap_or_else(|| r.name.clone());
            Member { container: r.name.clone(), service }
        })
        .collect();
    let Some(engine) = vm::production() else { return no_engine() };
    let sandbox = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    let owner = vm::OwnerKey::new(chat.clone(), project.clone());
    let me = networks::Chat { owner: &owner, title: project, sandbox: &sandbox };
    let ledger = networks::Ledger::new(paths::root().join("networks.json"));
    network_answer(engine.as_ref(), &ledger, join, &me, name, &members, args.get("generation").and_then(Value::as_u64), rows_generation(inv))
}

const PROCESS_PAGE: usize = 100;

/// `sandbox_processes(row_id, cursor)`: `InspectPage<InspectProcess>` for a container row.
/// Another chat's container is refused; a stopped one is an empty page; `top` reads
/// `podman top <container> pid comm` (header line first). With `stale` rows (a start or stop
/// since the last listing) the cached state is not trusted: `top` answers for it.
fn processes_answer(rows: &[Row], stale: bool, chat: &str, row_id: &str, cursor: &str, top: impl FnOnce(&str) -> Result<String, Value>) -> Value {
    let Some(row) = rows.iter().find(|r| r.id == row_id && r.kind == "service") else {
        return refusal("not_found", format!("No container row '{row_id}'."), None);
    };
    if !chat.is_empty() && row.owner_chat != chat {
        return refusal("forbidden", "That container belongs to another chat; nothing was read.".into(), None);
    }
    if row.state != "running" && !stale {
        return json!({"ok": true, "items": [], "next_cursor": null});
    }
    let text = match top(&row.name) {
        Ok(text) => text,
        Err(refused) => return refused,
    };
    let all: Vec<Value> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (pid, name) = line.trim().split_once(char::is_whitespace)?;
            Some(json!({"pid": pid.parse::<u64>().ok()?, "name": name.trim()}))
        })
        .collect();
    let from = cursor.parse::<usize>().unwrap_or(0).min(all.len());
    let to = (from + PROCESS_PAGE).min(all.len());
    json!({"ok": true, "items": &all[from..to], "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// `podman top`'s answer for [`processes_answer`]. A machine that isn't ready answers an
/// empty page with its reason: the process list never wakes it.
fn top_reply(ran: Result<Vec<u8>, String>) -> Result<String, Value> {
    ran.map(|out| String::from_utf8_lossy(&out).into_owned())
        .map_err(|reason| json!({"ok": true, "items": [], "next_cursor": null, "reason": reason}))
}

/// `sandbox_clear(row_ids, generation)`: after the generation check, `clear` runs once per
/// (chat, project) the named rows belong to. The chat is the row's owner in the inventory;
/// an asking chat that isn't it is refused. Named volumes are kept and listed by `clear`.
fn clear_rows(rows: &[Row], asking: &str, ids: &[String], seen: Option<u64>, current: u64, mut clear: impl FnMut(&str, &str) -> Value) -> Value {
    if seen != Some(current) {
        return stale_rows();
    }
    let mut targets: Vec<(String, String)> = Vec::new();
    for id in ids {
        let Some(row) = rows.iter().find(|r| r.id == *id) else {
            return refusal("not_found", format!("No row '{id}' in the Sandbox tab; nothing was removed."), None);
        };
        if !asking.is_empty() && row.owner_chat != asking {
            return refusal("forbidden", "That project belongs to another chat; nothing was removed.".into(), None);
        }
        let project = serde_json::from_str::<Value>(&row.detail).ok().and_then(|d| d["project"].as_str().map(String::from)).filter(|p| !p.is_empty()).unwrap_or_else(|| row.name.clone());
        let target = (row.owner_chat.clone(), project);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    let cleared: Vec<Value> = targets.iter().map(|(chat, project)| json!({"chat": chat, "project": project, "result": clear(chat, project)})).collect();
    json!({"ok": true, "cleared": cleared})
}

// ── the Volumes page: list, remove, the rows' delete ──────────────────────────────────

use crate::sandbox::volumes::{EngineVolume, Volume, VolumeEngine, Volumes};

/// The page's `generation`: changes whenever any listed volume is re-attached, changed, added
/// or removed, so a click made on an older list is refused. A digest of the listed volumes
/// (engine name, generation, revision; in any order), never a sum: a sum went down when one
/// volume was removed and up when another was made, so an old page's number came back and a
/// stale confirmation deleted a store. 53 bits, so the page's JavaScript reads it exactly; an
/// empty list is 0.
fn volumes_generation(vols: &[Volume]) -> u64 {
    use sha2::{Digest, Sha256};
    if vols.is_empty() {
        return 0;
    }
    let mut rows: Vec<(&str, u64, u64)> = vols.iter().map(|v| (v.engine.as_str(), v.generation, v.revision)).collect();
    rows.sort_unstable();
    let mut hash = Sha256::new();
    for (engine, generation, revision) in rows {
        hash.update(engine.as_bytes());
        hash.update([0]);
        hash.update(generation.to_le_bytes());
        hash.update(revision.to_le_bytes());
    }
    let digest = hash.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    // Never 0: that is the empty page's number.
    (u64::from_le_bytes(first) & ((1u64 << 53) - 1)).max(1)
}

fn listed(store: &Volumes, chats: &[String]) -> Vec<Volume> {
    chats.iter().flat_map(|chat| store.list(chat)).collect()
}

/// The chats the Volumes page lists, and so the set its `generation` sums: the asking one,
/// else every chat with a row plus every chat whose only trace is kept data (`kept`: a cleared
/// chat has no rows, and its volumes must stay on the page to be removed). The backup,
/// restore and cutover checks use the same set, or a page with a cleared chat's volume on it
/// sent a generation they never computed and every click was refused as stale.
fn page_chats(asking: &str, rows: &[Row], kept: impl FnOnce() -> Vec<String>) -> Vec<String> {
    let mut chats: Vec<String> = if asking.is_empty() {
        rows.iter().map(|r| r.owner_chat.clone()).chain(kept()).filter(|c| !c.is_empty()).collect()
    } else {
        vec![asking.to_string()]
    };
    chats.sort();
    chats.dedup();
    chats
}

/// One `VolumeInfo` as `VolumesPage.tsx` reads it. `identity` is the volume's own name: the
/// word a person types to remove it.
fn volume_info(v: &Volume) -> Value {
    json!({
        "id": v.engine,
        "name": v.key.name,
        "identity": v.key.name,
        // `known` false: found in the engine with no record; its owner is read from its label or name.
        "owner": {"project": v.key.project, "conv_id": v.key.chat, "chat_exists": v.state != crate::sandbox::volumes::State::Retained, "known": !v.found},
        "mounts": v.mounts.iter().map(|m| json!({"row_id": m, "name": m, "writing": true})).collect::<Vec<_>>(),
        "retained": v.state == crate::sandbox::volumes::State::Retained,
        // null: not measured yet, never "0 MB".
        "size_mb": v.size.map(|bytes| bytes / (1024 * 1024)),
        // `verified` null: listing never re-hashes; `sandbox_backups` verifies each one.
        "latest_backup": backups_of(&backups_dir(&v.key.chat), &v.engine).first().map(|(_, m)| json!({"id": backup_id(m), "created": m.created, "size_mb": m.archive_bytes / (1024 * 1024), "verified": null})),
        "references": v.dependents.iter().collect::<Vec<_>>(),
        // Other stacks' services and lone containers of the same chat that mount it too.
        "attached_to": crate::sandbox::volumes::attach::attached_rows(v),
    })
}

/// `sandbox_volume_attach(volume, target, mode, chat_id, path)` / `sandbox_volume_detach(volume,
/// target, chat_id)`: for `chat_id`, else for the listed volume's own chat (the person at this
/// PC acts for its owner). Only that chat's volumes and targets; data is never deleted.
async fn volume_attach_answer(name: &str, args: Fields) -> Value {
    let volume = pick(&args, "volume");
    let mut chat = asking_chat(&args);
    if chat.is_empty() {
        let id = volume.clone();
        chat = tokio::task::spawn_blocking(move || crate::sandbox::containers::volume_owner(&id)).await.ok().flatten().unwrap_or_default();
    }
    if chat.is_empty() {
        return refusal("not_found", format!("No volume '{volume}' in the Sandbox tab; nothing was changed."), None);
    }
    let page = json!({"volume": volume, "target": pick(&args, "target"), "mode": pick(&args, "mode"), "path": pick(&args, "path")});
    crate::sandbox::tools::tab_volume_action(&chat, name == "sandbox_volume_attach", page).await
}

/// `sandbox_volumes()`: `VolumesInventory` plus the `generation` later clicks send back.
fn volumes_page(store: &Volumes, chats: &[String], online: bool, now: u64) -> Value {
    let vols = listed(store, chats);
    json!({"ok": true, "generation": volumes_generation(&vols), "online": online, "at": now, "volumes": vols.iter().map(volume_info).collect::<Vec<_>>(), "binds": []})
}

fn stale_volumes() -> Value {
    stale_volumes_for("deleted", "remove")
}

/// The stale answer in the action's own words (a restore said "nothing was deleted … then remove").
fn stale_volumes_for(done: &str, verb: &str) -> Value {
    refusal("stale_generation", format!("The volumes changed since the page loaded; nothing was {done}."), Some(&format!("Look at the Volumes page again, then {verb}.")))
}

/// The two-step delete, as the person at this PC. A mounted volume is refused with its users named.
fn delete_volume(store: &Volumes, engine: &dyn VolumeEngine, v: &Volume, now: u64) -> Result<(), String> {
    use crate::sandbox::volumes::Actor;
    let confirmation = store.request_delete(Actor::LocalPerson, &v.key.chat, &v.key.project, &v.key.name, now)?;
    store.confirm_delete(Actor::LocalPerson, &v.key.chat, &confirmation.token, engine, now)
}

/// `sandbox_volume_remove(volume_id, identity, generation)`: `identity` must be the volume's
/// own name and `generation` the page's current one, or nothing is deleted.
fn remove_volume(store: &Volumes, engine: &dyn VolumeEngine, chats: &[String], args: &Fields, now: u64) -> Value {
    let vols = listed(store, chats);
    if args.get("generation").and_then(Value::as_u64) != Some(volumes_generation(&vols)) {
        return stale_volumes();
    }
    let id = arg(args, "volume_id");
    let Some(v) = vols.iter().find(|v| v.engine == id) else {
        return refusal("not_found", format!("No volume '{id}' in the Sandbox tab."), None);
    };
    if arg(args, "identity") != v.key.name {
        return refusal("invalid", format!("Type the volume's name, {}, to remove it; nothing was deleted.", v.key.name), None);
    }
    match delete_volume(store, engine, v, now) {
        Ok(()) => json!({"ok": true, "deleted": [v.key.name]}),
        Err(error) => refusal("conflict", format!("{}: {error}", v.key.name), None),
    }
}

/// `sandbox_delete_volumes(row_ids, generation)`: every named volume of the rows' projects
/// (`(chat, project)` each); the first refusal stops the rest and is named.
fn delete_row_volumes(store: &Volumes, engine: &dyn VolumeEngine, chats: &[String], rows: &[(String, String)], generation: Option<u64>, now: u64) -> Value {
    let vols = listed(store, chats);
    if generation != Some(volumes_generation(&vols)) {
        return stale_volumes();
    }
    let mut deleted = Vec::new();
    for v in vols.iter().filter(|v| rows.iter().any(|(chat, project)| v.key.chat == *chat && v.key.project == *project)) {
        if let Err(error) = delete_volume(store, engine, v, now) {
            let mut out = refusal("conflict", format!("{}: {error}; the volumes after it were kept.", v.key.name), None);
            out["deleted"] = json!(deleted);
            return out;
        }
        deleted.push(v.key.name.clone());
    }
    json!({"ok": true, "deleted": deleted})
}

// ── volume backups: make, list, restore to a copy, cutover ──

use crate::sandbox::backup::{self, Manifest, VolumeIo};

/// Ducky's own backups folder for `chat`, outside every sandbox.
// ponytail: defined here; move to backup.rs or paths.rs when another caller needs it.
fn backups_dir(chat: &str) -> PathBuf {
    crate::app_data_dir().join("sandbox-backups").join(chat)
}

fn backup_id(m: &Manifest) -> String {
    m.archive.strip_suffix(".tar").unwrap_or(&m.archive).to_string()
}

/// Every backup in `dir` (their manifests), unordered.
#[allow(clippy::disallowed_methods)] // sync: the backup arms run inside spawn_blocking
fn all_backups(dir: &Path) -> Vec<(PathBuf, Manifest)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".manifest.json"))
        .filter_map(|p| Some((p.clone(), serde_json::from_slice::<Manifest>(&std::fs::read(&p).ok()?).ok()?)))
        .collect()
}

/// `engine`'s backups in `dir` (their manifests), newest first.
fn backups_of(dir: &Path, engine: &str) -> Vec<(PathBuf, Manifest)> {
    let mut out: Vec<(PathBuf, Manifest)> = all_backups(dir).into_iter().filter(|(_, m)| m.source.engine == engine).collect();
    out.sort_by(|a, b| b.1.created.cmp(&a.1.created).then(b.0.cmp(&a.0)));
    out
}

/// A settled job as `VolumeJob` reads it.
fn settled(id: &str, action: &str, now: u64, result: Result<Value, String>) -> Value {
    let mut job = json!({"id": id, "action": action, "started": now, "ended": now});
    match result {
        Ok(extra) => {
            job["state"] = "done".into();
            if let (Some(job), Some(extra)) = (job.as_object_mut(), extra.as_object()) {
                job.extend(extra.clone());
            }
        }
        Err(error) => {
            job["state"] = "failed".into();
            job["error"] = error.into();
        }
    }
    json!({"ok": true, "job": job})
}

/// `sandbox_job(job_id)` for a backup: `sandbox_backup` answers its job settled (id
/// `<volume>-<time>-<tag>`, [`new_backup_id`]) and writes no journal entry, so the id is found again
/// from the manifest in the asking chat's backups folder (every chat's when none is named).
#[allow(clippy::disallowed_methods)] // sync: the jobs arm runs inside spawn_blocking
fn backup_job(args: &Fields, root: &Path) -> Option<Value> {
    let plain = |s: &str| !s.is_empty() && !s.contains(['/', '\\']) && !s.contains("..");
    let id = pick(args, "job_id").trim().to_string();
    let chat = asking_chat(args);
    if !plain(&id) || !(chat.is_empty() || plain(&chat)) {
        return None;
    }
    let dirs: Vec<PathBuf> = if chat.is_empty() { std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect() } else { vec![root.join(&chat)] };
    let (path, m) = dirs
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()))
        .filter(|p| p.to_string_lossy().ends_with(".manifest.json"))
        .filter_map(|p| Some((p.clone(), serde_json::from_slice::<Manifest>(&std::fs::read(&p).ok()?).ok()?)))
        .find(|(_, m)| backup_id(m) == id)?;
    let check = backup::verify(&path, &backup::Limits::default()).map(|_| json!({"integrity": "pass", "row_id": m.source.engine})).map_err(|e| e.to_string());
    Some(settled(&id, "backup", m.created, check))
}

fn find_volume<'a>(vols: &'a [Volume], id: &str) -> Result<&'a Volume, Value> {
    vols.iter().find(|v| v.engine == id).ok_or_else(|| refusal("not_found", format!("No volume '{id}' in the Sandbox tab."), None))
}

/// `<volume>-<seconds>-<tag>`: the tag is the volume's own engine name hashed, so volumes of one
/// name in two chats (or two projects) backed up in the same second never share an id. The tab
/// restores by the id alone, and a shared one restored the other chat's data.
fn new_backup_id(v: &Volume, now: u64) -> String {
    use sha2::{Digest, Sha256};
    let name: String = v.key.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let tag: String = Sha256::digest(v.engine.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{name}-{now}-{tag}")
}

/// `sandbox_backup(row_id, label)`: `preflight` (writers must be stopped) then `export_volume`
/// into the owner's backups folder, then `verify`. The owner is the volume's own, from the
/// store. `protected` (the label `protected`) is written into the manifest. A volume whose
/// size nobody could measure is still backed up (a full disk stops it and leaves nothing
/// behind); the job says the room was not checked.
#[allow(clippy::too_many_arguments)]
fn backup_answer(io: &dyn VolumeIo, vols: &[Volume], volume_id: &str, protected: bool, dir_of: &dyn Fn(&str) -> PathBuf, free_bytes: u64, forbidden: &[PathBuf], now: u64) -> Value {
    use backup::{Consistency, Limits, Source};
    let v = match find_volume(vols, volume_id) {
        Ok(v) => v,
        Err(refused) => return refused,
    };
    let id = new_backup_id(v, now);
    let source = Source { chat: v.key.chat.clone(), project: v.key.project.clone(), name: v.key.name.clone(), engine: v.engine.clone() };
    let dir = dir_of(&v.key.chat);
    let made = backup::preflight(io, &source, v.size.unwrap_or(0), free_bytes, &dir, forbidden, Consistency::WritersStopped)
        .and_then(|mut pf| {
            pf.protected = protected;
            backup::export_volume(io, &pf, &id, now, &Limits::default(), &mut |_| {}, &std::sync::atomic::AtomicBool::new(false))
        })
        .and_then(|made| backup::verify(&made.manifest_path, &Limits::default()))
        .map(|made| json!({"integrity": "pass", "backup": made.summary()}));
    let mut answer = settled(&id, "backup", now, made);
    if v.size.is_none() {
        answer["job"]["note"] = format!("{}'s size couldn't be measured, so the free space wasn't checked first.", v.key.name).into();
    }
    answer
}

/// `sandbox_backups(row_id, cursor)`: `SandboxPage<SandboxBackup>`, newest first, each one
/// re-checked with `verify` (`verified` false names a damaged or missing archive). A volume
/// the store no longer lists (Ducky's VM was removed, and its records with it) is read from the
/// asking `chats`' own backups folders on disk: a protected backup outlives the VM. A running
/// backend may still believe in an engine another process removed, so this never asks it.
fn backups_answer(vols: &[Volume], chats: &[String], volume_id: &str, cursor: &str, dir_of: &dyn Fn(&str) -> PathBuf) -> Value {
    let dirs: Vec<PathBuf> = match find_volume(vols, volume_id) {
        Ok(v) => vec![dir_of(&v.key.chat)],
        Err(_) if !chats.is_empty() => chats.iter().map(|chat| dir_of(chat)).collect(),
        Err(refused) => return refused,
    };
    let mut all: Vec<(PathBuf, Manifest)> = dirs.iter().flat_map(|dir| backups_of(dir, volume_id)).collect();
    all.sort_by(|a, b| b.1.created.cmp(&a.1.created).then(b.0.cmp(&a.0)));
    let from = cursor.parse::<usize>().unwrap_or(0).min(all.len());
    let to = (from + 50).min(all.len());
    let items: Vec<Value> = all[from..to]
        .iter()
        .map(|(path, m)| {
            let check = backup::verify(path, &backup::Limits::default());
            let label = if m.protected { json!("protected") } else { Value::Null };
            json!({"id": backup_id(m), "row_id": volume_id, "created": m.created, "size_mb": m.archive_bytes / (1024 * 1024), "label": label, "protected": m.protected, "verified": check.is_ok(), "error": check.err()})
        })
        .collect();
    json!({"ok": true, "items": items, "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// `sandbox_restore_copy(backup_id, target_project, generation)`: `restore_copy` into a NEW
/// volume, read back and compared; the source and the backup are never written. The owner
/// is the backup's source chat, from its manifest. The verified copy is registered in
/// `store` (`Volumes::register_restored`), so a later cutover finds it, also after a restart.
#[allow(clippy::too_many_arguments)]
fn restore_answer(io: &dyn VolumeIo, store: &Volumes, vols: &[Volume], args: &Fields, current: u64, dir_of: &dyn Fn(&str) -> PathBuf, now: u64) -> Value {
    if args.get("generation").and_then(Value::as_u64) != Some(current) {
        return stale_volumes_for("restored", "restore");
    }
    let wanted = pick(args, "backup_id");
    // The listed volumes' chats and the asking chat: a removed VM's volumes are listed no more,
    // and their protected backups still restore. Only each chat's own folder, its own backups.
    let asking = asking_chat(args);
    let mut chats: Vec<&str> = vols.iter().map(|v| v.key.chat.as_str()).chain(Some(asking.as_str()).filter(|c| !c.is_empty())).collect();
    chats.sort();
    chats.dedup();
    // Backups made before [`new_backup_id`] are named `<volume>-<seconds>`: two chats that backed
    // up in the same second share one. The asking chat's own is meant; with no asking chat
    // nothing says which, so neither is restored.
    let mut found: Vec<(PathBuf, Manifest)> = chats.iter().filter_map(|chat| all_backups(&dir_of(chat)).into_iter().find(|(_, m)| backup_id(m) == wanted && m.source.chat == *chat)).collect();
    let own = found.iter().position(|(_, m)| m.source.chat == asking);
    if own.is_none() && found.len() > 1 {
        return refusal("conflict", format!("Two chats have a backup named '{wanted}', so nothing was restored. Ask for the restore in the chat that made it."), None);
    }
    if found.is_empty() {
        return refusal("not_found", format!("No backup '{wanted}' in the Sandbox tab."), None);
    }
    let (manifest_path, manifest) = found.swap_remove(own.unwrap_or(0));
    let src = &manifest.source;
    let project = Some(pick(args, "target_project")).filter(|p| !p.trim().is_empty()).unwrap_or_else(|| src.project.clone());
    let source = vols.iter().find(|v| v.engine == src.engine);
    // Into another project: the very volume that project's stack mounts under the same name,
    // only while it is new, so its stack reads the restored data. Into the source's own
    // project: a copy beside it, for the cutover.
    let into_other = project != src.project;
    let copy = if into_other {
        crate::sandbox::volumes::engine_name(&crate::sandbox::volumes::VolumeKey { chat: src.chat.clone(), project: project.clone(), name: src.name.clone() })
    } else {
        format!("{}-copy-{now}", src.engine)
    };
    // The source volume's OWN generation (not the page's sum): what `register_restored` records.
    let source_generation = source.map_or(0, |v| v.generation);
    let kind = source.map_or(crate::sandbox::volumes::Kind::Volume, |v| v.kind);
    // Ownership is the backup's own: its chat and project. Only the asking chat's volumes are
    // listed (`job_chats`), so another chat's backup is never found above.
    let restored = backup::restore_copy(io, &manifest_path, &src.chat, &src.project, &copy, &backup::Limits::default(), &std::sync::atomic::AtomicBool::new(false));
    let result = restored.and_then(|r| {
        let recorded = if into_other {
            store.declare(&src.chat, &project, kind, &json!({ src.name.as_str(): null }), now).map(|_| ())
        } else {
            store.register_restored(&r.engine, &src.engine, &src.chat, &project, source_generation, now)
        };
        match recorded {
            Ok(()) => Ok(json!({"integrity": "pass", "copy_id": r.engine, "project": project, "entries": r.entries})),
            Err(error) => {
                // A copy the store doesn't know could never be switched to or listed: take it back.
                let _ = io.remove(&r.engine);
                Err(format!("The copy was restored but could not be recorded, so it was removed: {error}"))
            }
        }
    });
    settled(&format!("restore-{wanted}"), "restore", now, result)
}

/// `sandbox_volume_cutover(volume_id, copy_id, generation)`: after the page's generation
/// check, `apply(volume, copy_id)` switches the declared volume (production:
/// `Volumes::cut_over` with the volume's OWN generation). `copy_id` is a registered restored
/// copy, or the rollback volume to switch back. Its refusal (live mount, stale generation,
/// unregistered or foreign copy) is the error text, unchanged; the prior volume is kept.
fn cutover_answer(vols: &[Volume], args: &Fields, current: u64, apply: impl FnOnce(&Volume, &str) -> Result<(), String>) -> Value {
    if args.get("generation").and_then(Value::as_u64) != Some(current) {
        return stale_volumes_for("switched", "switch");
    }
    let v = match find_volume(vols, &pick(args, "volume_id")) {
        Ok(v) => v,
        Err(refused) => return refused,
    };
    let copy_id = pick(args, "copy_id");
    match apply(v, &copy_id) {
        Ok(()) => json!({"ok": true, "cutover": {"service": v.key.name, "prior": v.engine, "restored": copy_id}}),
        Err(error) => refusal("conflict", error, None),
    }
}

/// Podman in Ducky's VM as `backup::VolumeIo`; `None` when no engine runs (nothing woken).
pub(crate) fn podman_io() -> Option<backup::PodmanIo> {
    use crate::sandbox::vm::engine::{self, Paths};
    let e = engine::started()?;
    let (os, machine) = (e.os(), e.machine().to_string());
    Some(backup::PodmanIo { podman: Box::new(move |args: &[&str]| engine::podman(os, &Paths::this_ducky(), &machine).command(args)) })
}

fn backups_live(name: &str, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{containers, image_archive, paths};
    let rows: Vec<Row> = inv.map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
    // The Volumes page's own chats, so the generation it showed is the one checked here.
    let chats = page_chats(&asking_chat(args), &rows, containers::volume_owners);
    let Some(first) = chats.first().cloned() else { return refusal("not_found", "No sandbox volumes on this PC.".into(), None) };
    let root = match paths::sandbox_dir(&first, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // The one store: the one `with_live` hands over.
    let answer = containers::with_live(&first, &first, &root, |ctx| {
        let vols = listed(ctx.volumes, &chats);
        if name == "sandbox_backups" {
            return backups_answer(&vols, &chats, &pick(args, "row_id"), &pick(args, "cursor"), &backups_dir);
        }
        if name == "sandbox_volume_cutover" {
            // The index only: no engine call. `builtin` is only reached by a local caller.
            return local_only(true, "switch a volume to a restored copy", || {
                cutover_answer(&vols, args, volumes_generation(&vols), |v, copy| ctx.volumes.cut_over(&v.engine, copy, v.generation))
            });
        }
        let Some(io) = podman_io() else { return no_engine() };
        if name == "sandbox_backup" {
            let row = pick(args, "row_id");
            // A volume nobody has looked at yet has no size: measured now, so the room check counts it.
            let vols = if vols.iter().any(|v| v.engine == row && v.size.is_none()) {
                crate::sandbox::storage::measure_sizes_into(ctx.volumes);
                listed(ctx.volumes, &chats)
            } else {
                vols
            };
            let chat = vols.iter().find(|v| v.engine == row).map_or(first.clone(), |v| v.key.chat.clone());
            let dir = backups_dir(&chat);
            // The page's one word for it (the tab sends none): a protected backup.
            let protected = pick(args, "label").trim().eq_ignore_ascii_case("protected");
            return backup_answer(&io, &vols, &row, protected, &backups_dir, image_archive::disk_free(&dir), &[paths::root()], now);
        }
        restore_answer(&io, ctx.volumes, &vols, args, volumes_generation(&vols), &backups_dir, now)
    });
    answer.unwrap_or_else(|error| refusal("disconnected", error, Some("Open the Sandbox tab's Linux setup.")))
}

// ── Settings: remove the sandbox VM ──

/// `sandbox_vm_remove`: the removal `--remove-sandbox-vm` runs (`cli::vm_removal` then
/// `uninstall::remove_everything`). Saved volumes with no verified recovery copy, running
/// work or an unconfirmed machine refuse it before anything runs; the page sends no
/// confirmation that could override that.
fn vm_remove_answer(
    facts: &crate::cli::VmFacts,
    run: impl FnMut(&Path, &[String], &[(String, String)]) -> Result<(), String>,
    remove_dir: impl FnMut(&Path) -> std::io::Result<()>,
    forget: impl FnOnce(&crate::cli::VmFacts, &crate::sandbox::vm::uninstall::Removed) -> Result<Vec<String>, String>,
) -> Value {
    use crate::sandbox::vm::uninstall;
    let (place, blockers) = crate::cli::vm_removal(facts);
    match uninstall::remove_everything(&place, &blockers, run, remove_dir) {
        Ok(removed) => {
            let mut out = removed.to_json();
            // The removed machines' volumes leave the index (only after a removal with no failure).
            if let Err(why) = forget(facts, &removed) {
                out["forget_error"] = why.into();
            }
            if !removed.ok() {
                out["code"] = "conflict".into();
                out["error"] = format!("Part of the sandbox VM stayed: {}", removed.failed.join("; ")).into();
            }
            out
        }
        Err(why) if !blockers.unrecovered.is_empty() => {
            let n = blockers.unrecovered.len();
            let mut out = refusal("conflict", format!("{n} {} with data would be lost: {}", if n == 1 { "volume" } else { "volumes" }, blockers.unrecovered.join(", ")), Some(why.as_str()));
            out["would_lose"] = json!(blockers.unrecovered);
            out
        }
        Err(why) => refusal("conflict", why, None),
    }
}

// ── previews and past checks ──

/// `sandbox_preview(row_id)`: `{preview: SandboxPreview}` from the row's own detail: its
/// first published port as a loopback URL ('' when it serves nothing).
fn row_preview_answer(rows: &[Row], row_id: &str) -> Value {
    let Some(row) = rows.iter().find(|r| r.id == row_id) else {
        return refusal("not_found", format!("No row '{row_id}' in the Sandbox tab."), None);
    };
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let ports: Vec<u64> = detail["ports"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
    let url = match (row.state.as_str(), ports.first()) {
        ("running", Some(port)) => format!("http://127.0.0.1:{port}/"),
        _ => String::new(),
    };
    json!({"ok": true, "preview": {"row_id": row.id, "url": url, "picture": null}, "name": row.name, "image": detail["image"], "state": row.state, "ports": ports})
}

/// `sandbox_diagnostic_preview`: `DiagnosticPreview` built by `events::Store::diagnostic_preview`
/// (versions and redacted events per project; nothing is written or uploaded).
fn diagnostic_answer(store: &crate::sandbox::events::Store, rows: &[Row], asking: &str) -> Value {
    let mut pairs: Vec<(String, String)> = rows
        .iter()
        .filter(|r| asking.is_empty() || r.owner_chat == asking)
        .filter_map(|r| {
            let project = serde_json::from_str::<Value>(&r.detail).ok()?["project"].as_str()?.to_string();
            (!r.owner_chat.is_empty() && !project.is_empty()).then(|| (r.owner_chat.clone(), project))
        })
        .collect();
    pairs.sort();
    pairs.dedup();
    let version = env!("CARGO_PKG_VERSION");
    let mut bundles = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    for (chat, project) in &pairs {
        if let Ok(bundle) = store.diagnostic_preview(Reader::Ui, chat, project, &[("ducky", version)], &[]) {
            reasons.extend(bundle["events"].as_array().into_iter().flatten().filter_map(|e| e["reason"].as_str().map(String::from)));
            bundles.push(bundle);
        }
    }
    reasons.sort();
    reasons.dedup();
    let text = serde_json::to_string_pretty(&bundles).unwrap_or_default();
    let redactions = text.matches("redacted").count();
    json!({"ok": true, "text": text, "versions": {"ducky": version}, "reasonCodes": reasons, "redactions": redactions})
}

/// `sandbox_checks`: `{checks: SandboxCheck[]}` from `sandbox_check_result` answers (oldest
/// first): the newest check's lines first.
fn checks_from(results: &[Value]) -> Value {
    let checks: Vec<Value> = results
        .iter()
        .rev()
        .flat_map(|r| {
            let run = r["id"].clone();
            r["lines"].as_array().cloned().unwrap_or_default().into_iter().map(move |l| {
                let ok = l["ok"].as_bool().unwrap_or(false);
                json!({"id": format!("{}:{}", run.as_str().unwrap_or_default(), l["id"].as_str().unwrap_or_default()), "label": l["text"], "status": if ok { "pass" } else { "fail" }, "fix": if ok { Value::Null } else { l["fix"].clone() }, "check": run})
            })
        })
        .collect();
    json!({"ok": true, "checks": checks})
}

// ── the Storage page: usage, cleanup preview and apply ──

use crate::sandbox::storage::{self, Disk};

/// A `storage::Disk` that is never ready: `storage::inventory` then answers the last
/// measured figures from its cache and nothing reaches (or wakes) the engine.
struct CachedOnly;

impl Disk for CachedOnly {
    fn engine_id(&self) -> String {
        String::new()
    }
    fn state(&self) -> crate::sandbox::vm::EngineState {
        crate::sandbox::vm::EngineState::Sleeping
    }
    fn ducky_machine(&self) -> bool {
        false
    }
    fn items(&self, _: usize) -> crate::sandbox::vm::VmResult<Vec<storage::Item>> {
        Err(crate::sandbox::vm::VmError::Unavailable { op: "storage items" })
    }
    fn usage(&self) -> storage::Usage {
        storage::Usage::default()
    }
    fn remove(&self, _: &storage::Item) -> crate::sandbox::vm::VmResult<()> {
        Err(crate::sandbox::vm::VmError::Unavailable { op: "storage remove" })
    }
}

const MIB: u64 = 1024 * 1024;

/// `sandbox_storage_usage`: `StorageUsage` from the last measured inventory (`live` false
/// when read from the cache) and this PC's free space. A figure never measured is 0 and
/// named in `unknown`.
fn storage_usage_answer(inv: Option<storage::Inventory>, (host_free, host_total): (u64, u64)) -> Value {
    let mut unknown: Vec<&str> = Vec::new();
    let mut mb = |name: &'static str, bytes: Option<u64>| match bytes {
        Some(b) => b / MIB,
        None => {
            unknown.push(name);
            0
        }
    };
    let i = inv.clone();
    let get = |f: fn(&storage::Inventory) -> Option<u64>| i.as_ref().and_then(f);
    let layers = get(|i| Some(i.private_layers? + i.shared_layers?));
    let cache = get(|i| Some(i.build_cache? + i.artifacts?));
    let usage = json!({
        "host_free_mb": if host_free == u64::MAX { mb("host_free_mb", None) } else { host_free / MIB },
        "host_total_mb": if host_total == u64::MAX { mb("host_total_mb", None) } else { host_total / MIB },
        "vm_allocated_mb": get(|i| i.usage.allocation).map(|b| b / MIB),
        "active_data_mb": mb("active_data_mb", get(|i| i.volumes)),
        "image_layers_mb": mb("image_layers_mb", layers),
        "shared_layers_mb": mb("shared_layers_mb", get(|i| i.shared_layers)),
        "cache_mb": mb("cache_mb", cache),
        "backups_mb": mb("backups_mb", get(|i| i.backups)),
    });
    let live = inv.as_ref().is_some_and(|i| i.live);
    let note = match &inv {
        None => Some("Ducky's VM hasn't been measured yet; sizes appear once it runs.".to_string()),
        Some(i) if !i.live => Some(format!("Measured {} s ago; the VM isn't woken to measure again.", (crate::sandbox::compose_preview::now_secs() as f64 - i.at).max(0.0).round())),
        _ => None,
    };
    json!({"ok": true, "usage": usage, "live": live, "measured_at": inv.as_ref().map(|i| i.at), "unknown": unknown, "note": note})
}

/// The ids each storage preview offers, by preview id: apply takes only these.
static STORAGE_PREVIEWS: std::sync::Mutex<Vec<(String, Vec<String>)>> = std::sync::Mutex::new(Vec::new());

/// How long a Storage read waits for its measurement before it answers what it last had.
/// `podman system df` and the image listing took past the tab's 30 s (S9.23 rerun 2: 3
/// services, 1 volume, 5 images), so both reads timed out every time.
const STORAGE_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
static STORAGE_USAGE: Measured = Measured::new();
static STORAGE_PREVIEW: Measured = Measured::new();

/// One slow measurement at a time, on its own thread: a call waits for it up to its limit,
/// else answers `None` and the measurement goes on; its answer is kept for the next call.
/// One running longer than [`Measured::GIVE_UP`] is left behind and a new one starts.
struct Measured {
    running: std::sync::Mutex<Option<(std::time::Instant, std::sync::mpsc::Receiver<Value>)>>,
    last: std::sync::Mutex<Option<Value>>,
}

impl Measured {
    const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(300);

    const fn new() -> Self {
        Measured { running: std::sync::Mutex::new(None), last: std::sync::Mutex::new(None) }
    }

    fn last(&self) -> Option<Value> {
        self.last.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn keep(&self, value: &Value) {
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(value.clone());
    }

    /// A fresh answer within `wait`, else `None` (the last one is [`Measured::last`]).
    fn answer(&self, wait: std::time::Duration, work: impl FnOnce() -> Value + Send + 'static) -> Option<Value> {
        use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        // One that ended since the last call: keep its answer, then measure again.
        if let Some((started, rx)) = running.as_ref() {
            match rx.try_recv() {
                Ok(done) => {
                    self.keep(&done);
                    *running = None;
                }
                Err(TryRecvError::Disconnected) => *running = None,
                Err(TryRecvError::Empty) if started.elapsed() > Self::GIVE_UP => *running = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if running.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new().name("sandbox-storage-measure".into()).spawn(move || {
                let _ = tx.send(work());
            });
            if let Err(error) = spawned {
                return Some(refusal("unknown", error.to_string(), None));
            }
            *running = Some((std::time::Instant::now(), rx));
        }
        let rx = &running.as_ref()?.1;
        match rx.recv_timeout(wait) {
            Ok(done) => {
                self.keep(&done);
                *running = None;
                Some(done)
            }
            Err(RecvTimeoutError::Disconnected) => {
                *running = None;
                Some(refusal("unknown", "The storage measurement stopped before it answered.".into(), Some("Try again.")))
            }
            Err(RecvTimeoutError::Timeout) => None,
        }
    }
}

/// An answer read while a newer measurement runs: `stale` and `measuring` true.
fn stale(mut answer: Value) -> Value {
    if let Some(map) = answer.as_object_mut() {
        map.insert("stale".into(), true.into());
        map.insert("measuring".into(), true.into());
    }
    answer
}

/// The cleanup preview while a new one is being made: the last one, `stale`, only while apply
/// still takes its id; else an empty preview that says it is still measuring (no id to apply).
fn last_preview(last: Option<Value>, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    let offered = |id: &str| kept.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|(known, _)| known == id);
    match last.filter(|v| v["ok"] == true && v["preview"]["preview_id"].as_str().is_some_and(offered)) {
        Some(mut answer) => {
            answer["preview"]["stale"] = true.into();
            stale(answer)
        }
        None => stale(json!({
            "ok": true,
            "preview": {"preview_id": "", "items": [], "measured_at": Value::Null, "stale": true},
            "reclaimable_mb": Value::Null,
            "note": "Ducky is still measuring the VM's storage; preview again in a moment.",
        })),
    }
}

/// `sandbox_storage_preview`: `CleanupPreview` over `storage::preview_cleanup` (only while
/// the engine is already ready; never started for this).
fn storage_preview_answer(disk: &dyn Disk, index: &crate::sandbox::resources::Index, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    let preview = match storage::preview_cleanup(disk, index, &Default::default()) {
        Ok(preview) => preview,
        Err(error) => return refusal("disconnected", error, None),
    };
    let ids: Vec<String> = preview.remove.iter().map(|(id, _, _)| id.clone()).collect();
    {
        let mut all = kept.lock().unwrap_or_else(|p| p.into_inner());
        all.push((preview.id.clone(), ids));
        let excess = all.len().saturating_sub(8);
        all.drain(..excess);
    }
    // An unmeasured size goes out as 0, which the page shows as "size not measured".
    let item = |id: String, name: &str| {
        let size = preview.sizes.get(name);
        let kind = match size.map(|s| s.piece) {
            Some(storage::Piece::Image) => "image",
            Some(storage::Piece::BuildCache) => "build_cache",
            _ => "cache",
        };
        let mb = |b: Option<u64>| b.map_or(0, |b| b / MIB);
        json!({"id": id, "kind": kind, "label": name, "size_mb": mb(size.and_then(|s| s.bytes)), "unique_mb": mb(size.and_then(|s| s.unique)), "last_used": 0})
    };
    let mut items: Vec<Value> = preview.remove.iter().map(|(id, name, _)| item(id.clone(), name.as_str())).collect();
    items.extend(preview.retained.iter().map(|(name, why)| {
        let mut kept = item(format!("kept:{name}"), name.as_str());
        kept["protected"] = why.as_str().into();
        kept
    }));
    json!({"ok": true, "preview": {"preview_id": preview.id, "items": items, "measured_at": crate::sandbox::compose_preview::now_secs(), "stale": false}, "reclaimable_mb": preview.reclaim.map(|b| b / MIB)})
}

/// `sandbox_storage_apply(preview_id, ids)`: only ids that preview offered; every other
/// item of it is protected for this run. An unknown, used or expired preview removes nothing.
fn storage_apply_answer(args: &Fields, disk: &dyn Disk, index: &crate::sandbox::resources::Index, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    let preview_id = pick(args, "preview_id");
    let ids: Vec<String> = args.get("ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    let offered = {
        let mut all = kept.lock().unwrap_or_else(|p| p.into_inner());
        let Some(i) = all.iter().position(|(id, _)| *id == preview_id) else {
            return refusal("stale_generation", "This cleanup preview was used, expired or never made; nothing was removed.".into(), Some("Preview again."));
        };
        all.remove(i).1
    };
    if let Some(stray) = ids.iter().find(|id| !offered.contains(id)) {
        return refusal("invalid", format!("{stray} isn't in that preview; nothing was removed."), Some("Preview again."));
    }
    let protect: std::collections::BTreeMap<String, String> = offered.iter().filter(|id| !ids.contains(id)).map(|id| (id.clone(), "not picked".to_string())).collect();
    match storage::apply_cleanup(storage::Actor::LocalPerson, &preview_id, disk, index, &protect) {
        Ok(applied) => {
            let mut outcomes: Vec<Value> = applied.removed.iter().map(|n| json!({"id": n, "state": "removed", "freed_mb": 0})).collect();
            outcomes.extend(applied.skipped.iter().filter(|(_, why)| why != "not picked").map(|(n, why)| json!({"id": n, "state": "changed", "freed_mb": 0, "error": why})));
            outcomes.extend(applied.failed.iter().map(|(n, e)| json!({"id": n, "state": "failed", "freed_mb": 0, "error": e})));
            let store_delta = applied.store_freed.map_or(0, |b| -((b / MIB) as i64));
            json!({"ok": true, "result": {"outcomes": outcomes, "store_delta_mb": store_delta, "host_free_delta_mb": applied.host_freed.map_or(0, |b| b / MIB)}})
        }
        Err(error) if error.contains("preview again") => refusal("stale_generation", error, Some("Preview again.")),
        Err(error) => refusal("conflict", error, None),
    }
}

// ── rows left running after a crash ──

/// `sandbox_recovery`: `{recovery: SandboxRecoveryState}`, with the state's fields
/// (`needed`, `orphans`, `actions`, `generation`, `engine`, `note`) at the top level too.
fn recovery_answer(state: &crate::sandbox::vm::RecoveryState) -> Value {
    let state = state.to_json();
    let mut out = state.clone();
    out["recovery"] = state;
    out["ok"] = true.into();
    out
}

/// `sandbox_recover(action, generation)`: `generation` is the tab's ROWS generation (the
/// engine bar sends the rows list's), checked against `rows_now` as `sandbox_action` does;
/// only then `recover(action)` runs. `{job}` is `Recovered::to_json`; its refusal is the
/// error text, unchanged.
fn recover_answer(args: &Fields, rows_now: u64, recover: impl FnOnce(&str) -> Result<crate::sandbox::vm::Recovered, String>) -> Value {
    if args.get("generation").and_then(Value::as_u64) != Some(rows_now) {
        return stale_rows();
    }
    let action = arg(args, "action");
    if !crate::sandbox::vm::RECOVERY_ACTIONS.contains(&action.as_str()) {
        return refusal("invalid", format!("'{action}' is not a recovery action (adopt, stop_all or forget); nothing changed."), None);
    }
    match recover(&action) {
        Ok(done) => json!({"ok": true, "job": done.to_json()}),
        Err(error) => refusal("conflict", error, None),
    }
}

/// The Storage page's "engine is off" answer: no engine on this PC, or it is asleep. Nothing ran.
fn storage_off() -> Value {
    refusal("disconnected", "Ducky's Linux VM isn't running, so there is nothing to preview or clean up; it is never started for cleanup.".into(), Some("Start the VM in the Sandbox tab, then preview again."))
}

/// `sandbox_storage_preview` over a disk. The listing comes FIRST: listing through
/// `storage::PodmanDisk` confirms the records of images Ducky built, so an index loaded
/// before it would show a freshly built image as "ownership uncertain". Only then is the
/// index loaded (`load`) and the preview made. A disk that is not ready is never listed.
fn storage_preview_live(disk: &dyn Disk, cache: &Path, load: impl FnOnce() -> Result<crate::sandbox::resources::Index, String>, kept: &std::sync::Mutex<Vec<(String, Vec<String>)>>) -> Value {
    if disk.state() != crate::sandbox::vm::EngineState::Ready {
        return storage_off();
    }
    let _ = storage::inventory(disk, cache, None);
    match load() {
        Ok(index) => storage_preview_answer(disk, &index, kept),
        Err(error) => refusal("unknown", error, None),
    }
}

/// `sandbox_storage_preview` and `sandbox_storage_apply` over Ducky's Podman, only while its
/// engine is already running (`production_disk` is `None` otherwise: it is never started or
/// woken for cleanup). Apply is the person's own click only, and removes by exact id.
fn storage_live(name: &str, args: &Fields) -> Value {
    use crate::sandbox::resources;
    let Some(disk) = storage::production_disk() else { return storage_off() };
    let load = || resources::Index::load(&resources::index_path());
    if name == "sandbox_storage_preview" {
        return storage_preview_live(&disk, &storage::usage_cache_path(), load, &STORAGE_PREVIEWS);
    }
    // `builtin` is only reached by a local caller, and the name is no agent tool.
    local_only(true, "free storage", || match load() {
        Ok(index) => storage_apply_answer(args, &disk, &index, &STORAGE_PREVIEWS),
        Err(error) => refusal("unknown", error, None),
    })
}

/// Ducky's Podman, for a confirmed volume delete.
struct PodmanVolumes;

impl VolumeEngine for PodmanVolumes {
    fn available(&self) -> bool {
        // The page's own call: answered within its 30 s, never a long look at the machine.
        crate::sandbox::vm::pod_stats::machine_ready_for_page()
    }

    fn remove(&self, engine_name: &str) -> Result<(), String> {
        use crate::sandbox::vm::engine::{self, Paths};
        let e = engine::started().ok_or("the container engine is not running; nothing was deleted")?;
        let cmd = engine::podman(e.os(), &Paths::this_ducky(), e.machine()).command(&["volume", "rm", engine_name]);
        let ran = engine::run_limited(cmd, std::time::Duration::from_secs(60)).map_err(|error| error.to_string())?;
        if ran.ok { Ok(()) } else { Err(format!("podman volume rm failed: {}", ran.stderr.trim())) }
    }
}

/// How long the Volumes page waits for the engine's volume list. The read holds the volume
/// index lock ([`Volumes::adopt_listed`]) and the page's own call ends after 30 s: with a
/// 30 s read a busy engine made the page time out (and every backup and stack up wait behind
/// it) instead of showing the volumes the index already has.
const LISTING_LIMIT: std::time::Duration = std::time::Duration::from_secs(8);

impl PodmanVolumes {
    /// The engine's `ducky-vol-*` volumes, read as the VM removal reads them.
    fn listing(&self) -> Result<Vec<EngineVolume>, String> {
        use crate::sandbox::vm::engine::{self, Paths};
        let e = engine::started().ok_or("the container engine is not running")?;
        let cmd = engine::podman(e.os(), &Paths::this_ducky(), e.machine()).command(&["volume", "ls", "--format", "json"]);
        let ran = engine::run_limited(cmd, LISTING_LIMIT).map_err(|error| error.to_string())?;
        if !ran.ok {
            return Err(format!("podman volume ls failed: {}", ran.stderr.trim()));
        }
        crate::sandbox::volumes::engine_volumes(&ran.stdout)
    }
}

/// The person's tab (no asking chat) first records the engine volumes the index has no entry
/// for ([`Volumes::adopt`]), so it lists every volume that blocks removing the Linux VM. An
/// agent's call adopts nothing and still sees only its own chat's volumes.
fn adopt_for_tab(store: &Volumes, asking: &str, engine: impl FnOnce() -> Result<Vec<EngineVolume>, String>, now: u64) -> Vec<String> {
    if !asking.is_empty() {
        return Vec::new();
    }
    // An unread engine leaves the page as the index has it; the removal reads the engine itself.
    // Read under the index lock: a listing from before another process's delete brought its row back.
    store.adopt_listed(engine, now).unwrap_or_default()
}

/// The Volumes page's three calls on the ONE volume store (`containers::with_live` hands
/// out the instance `containers.rs` opened). The chats: the asking one, else every chat with
/// a row in the Sandbox tab.
fn volumes_answer(name: &str, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{containers, paths};
    let rows: Vec<Row> = inv.map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let online = PodmanVolumes.available();
    if online {
        if let Ok(store) = containers::live_volumes() {
            adopt_for_tab(store, &asking_chat(args), || PodmanVolumes.listing(), now);
        }
    }
    let chats = page_chats(&asking_chat(args), &rows, containers::volume_owners);
    let Some(first) = chats.first().cloned() else {
        return if name == "sandbox_volumes" { json!({"ok": true, "generation": 0, "online": false, "at": now, "volumes": [], "binds": []}) } else { refusal("not_found", "No sandbox volumes on this PC.".into(), None) };
    };
    let root = match paths::sandbox_dir(&first, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    // ponytail: `row_id` → (chat, project) from the row's `detail.project`, else its chat's own project.
    let picked: Vec<(String, String)> = args
        .get("row_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|id| rows.iter().find(|r| r.id == id))
        .map(|r| {
            let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
            (r.owner_chat.clone(), detail["project"].as_str().map_or_else(|| r.owner_chat.clone(), String::from))
        })
        .collect();
    let answer = containers::with_live(&first, &first, &root, |ctx| match name {
        "sandbox_volumes" => volumes_page(ctx.volumes, &chats, online, now),
        "sandbox_volume_remove" => remove_volume(ctx.volumes, &PodmanVolumes, &chats, args, now),
        _ => delete_row_volumes(ctx.volumes, &PodmanVolumes, &chats, &picked, args.get("generation").and_then(Value::as_u64), now),
    });
    answer.unwrap_or_else(|error| refusal("disconnected", error, Some("Open the Sandbox tab's Linux setup.")))
}

/// The Images page's import or export (`ImageTransferRequest`: direction, ref, host_path) as
/// `(service, args)` for `transfer <service> <args>`:
/// `import <pc file> <image index>` or `export <image name> <pc file>`. A request without a
/// direction or a PC file, or with a file that is relative or a folder, makes no job.
fn transfer_job(args: &Fields) -> Result<(String, Vec<String>), Value> {
    let bad = |error: &str| refusal("invalid", format!("{error}; no transfer job was made."), None);
    let direction = pick(args, "direction");
    match direction.as_str() {
        "" => return Err(bad("The transfer needs a `direction` (import or export)")),
        "import" | "export" => {}
        // ponytail: a registry pull is not an archive transfer; it needs its own Pull job.
        "pull" => return Err(refusal("unsupported", "Pulling from the Images page is not available in this Ducky yet; nothing ran.".into(), Some("Update Ducky; pulls come with a newer version."))),
        other => return Err(bad(&format!("`direction` is import or export, not {other:?}"))),
    }
    let file = [pick(args, "host_path"), pick(args, "file")].into_iter().find(|f| !f.is_empty()).unwrap_or_default();
    if file.trim().is_empty() {
        return Err(bad("The transfer needs `host_path`, the file on this PC"));
    }
    let path = Path::new(&file);
    if !path.is_absolute() {
        return Err(bad(&format!("`host_path` must be the full path you picked, not {file:?}")));
    }
    if path.is_dir() {
        return Err(bad(&format!("`host_path` {file:?} is a folder; pick a file")));
    }
    let named = pick(args, "name");
    if direction == "import" {
        let index = args.get("index").or_else(|| args.get("req").and_then(|r| r.get("index"))).and_then(Value::as_u64).unwrap_or(0);
        let service = Some(named).filter(|n| !n.is_empty()).or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_default();
        return Ok((service, vec!["import".into(), file, index.to_string()]));
    }
    let image = pick(args, "ref");
    if image.trim().is_empty() {
        return Err(bad("An export needs `ref`, the image to save"));
    }
    // The service: the image's last path part without its tag (`ducky-1a2b/api:1` → `api`).
    let service = Some(named).filter(|n| !n.is_empty()).unwrap_or_else(|| image.rsplit('/').next().unwrap_or(&image).split(':').next().unwrap_or_default().to_string());
    Ok((service, vec!["export".into(), image, file]))
}

/// `submit`'s answer for the page: a stale preview is `stale_generation` ("preview again").
fn submit_answer(result: Result<Value, String>) -> Value {
    match result {
        Ok(out) => ok(out),
        Err(error) if error.ends_with("preview again") => refusal("stale_generation", error, Some("Preview again.")),
        Err(error) => refusal("invalid", error, None),
    }
}

/// The Inspect pane (`sandbox_inspect`, `sandbox_files`, `sandbox_copy_out`) on the shared
/// engine. The owner is the asking chat (`chat_id`), else the row's own chat.
fn inspect_answer(name: &str, args: &Fields, inv: Option<&Inventory>) -> Value {
    use crate::sandbox::{inspect, paths, project_services, resources};
    let row_id = arg(args, "row_id");
    if let Some(app) = row_id.strip_prefix("app:") {
        return app_details(app, &arg(args, "chat_id"), name);
    }
    let chat = Some(arg(args, "chat_id")).filter(|c| !c.is_empty()).or_else(|| inv.and_then(|inv| find_row(inv, &row_id)).map(|row| row.owner_chat)).unwrap_or_default();
    if chat.is_empty() {
        return refusal("not_found", format!("No container row '{row_id}'."), None);
    }
    let project = Some(arg(args, "project")).filter(|p| !p.is_empty()).unwrap_or_else(|| chat.clone());
    let engine = project_services::inspect_engine();
    let index = match resources::Index::load(&resources::index_path()) {
        Ok(index) => index,
        Err(error) => return refusal("unknown", error, None),
    };
    let caller = match index.owner(&engine.engine_id, &chat, &project, 0) {
        Ok(caller) => caller,
        Err(error) => return refusal("forbidden", error, None),
    };
    let work_dir = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir.join("work"),
        Err(error) => return refusal("invalid", error, None),
    };
    let ctx = inspect::Ctx { index: &index, caller: &caller, engine: &engine, work_dir: &work_dir };
    let ticket = inspect::SELECTIONS.select(&inspect::selection_key(&caller));
    match name {
        "sandbox_inspect" => inspect::summary(&ctx, &row_id),
        // A clicked file comes here too (the page's `readFile`): its text, not "not a folder".
        "sandbox_files" => inspect::files(&ctx, &row_id, &arg(args, "path"), &arg(args, "cursor"), &ticket),
        _ => inspect::copy_out(&ctx, &row_id, &arg(args, "path"), args.get("dry_run").and_then(Value::as_bool).unwrap_or(false), &ticket),
    }
}

/// Details of an app row (`app:<chat>/<name>`, `sandbox_rows`' native rows): the running
/// program itself; no container, so no files to list or copy.
fn app_details(app: &str, chat: &str, method: &str) -> Value {
    use crate::sandbox::{paths, programs, walls_tag};
    let Some((conv, name)) = app.split_once('/') else { return refusal("not_found", format!("No app row 'app:{app}'."), None) };
    if !chat.is_empty() && chat != conv {
        return refusal("forbidden", "That app belongs to another chat's sandbox.".into(), None);
    }
    if method != "sandbox_inspect" {
        return refusal("unsupported", "An app's files are its sandbox's: open the sandbox folder.".into(), None);
    }
    let Some(prog) = programs::of(conv).into_iter().find(|p| p.name == name && p.alive()) else {
        return refusal("not_found", format!("The app '{name}' is not running."), None);
    };
    let procs = crate::proc::table();
    let tree = prog.tree(&procs);
    let bytes: u64 = tree.iter().filter_map(|pid| procs.get(pid)).map(|p| p.rss).sum();
    let mut out = app_summary(&prog.row(None), &prog.argv, &prog.cwd, tree.len(), bytes, prog.memory_cap_mb(), walls_tag(&level::level_for(conv)));
    let events = paths::sandbox_dir(conv, false).map(|dir| paths::events(&dir)).unwrap_or_default();
    out["env_names"] = json!(launch_env_names(&events, prog.pid));
    ok(out)
}

/// The names of the env vars this run's launch set (its record in the sandbox's manifest),
/// sorted; never their values. Details showed no "Env names" line (S9.12 #9).
fn launch_env_names(events: &[Value], pid: u32) -> Vec<String> {
    let launch = events.iter().rev().find(|e| e["kind"] == "launch" && e["pid"].as_u64() == Some(u64::from(pid)));
    let mut names: Vec<String> = match launch.map(|e| &e["env"]) {
        Some(Value::Object(env)) => env.keys().cloned().collect(),
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(|e| e.split('=').next().unwrap_or_default().to_string()).collect(),
        _ => Vec::new(),
    };
    names.sort();
    names
}

fn app_summary(row: &Value, argv: &[String], cwd: &str, processes: usize, bytes: u64, cap_mb: i64, walls: &str) -> Value {
    let mut out = row.clone();
    out["kind"] = json!("app");
    out["command"] = json!(argv);
    out["cwd"] = json!(cwd);
    out["processes"] = json!(processes);
    out["memory_mb"] = json!(((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0);
    out["memory_cap_mb"] = json!(cap_mb.max(0));
    out["walls"] = json!(walls);
    out
}

fn backend_of(level: &level::Level) -> &'static str {
    match level {
        level::Level::Native(backend) => backend,
        level::Level::Vm => "vm",
        level::Level::Missing(_) => "none",
        level::Level::Off => "off",
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// `sandbox_rules(conv_id)`: the tab reads as that chat; an agent asking through the panel
/// (`chat_id`) reads only its own. `sandbox_rules`' errors pass through unchanged.
fn rules_answer(args: &Fields, level: &walls::Level, backend: &str, home: Option<&Path>) -> Value {
    let conv = arg(args, "conv_id");
    let chat = arg(args, "chat_id");
    let caller = if chat.is_empty() { conv.clone() } else { chat };
    // A foreign caller is refused by `sandbox_rules` before it reads the folder.
    let sandbox = match crate::sandbox::paths::sandbox_dir(&conv, false) {
        Ok(dir) => dir,
        Err(error) if caller == conv => return refusal("invalid", error, None),
        Err(_) => PathBuf::new(),
    };
    match crate::sandbox::rules::sandbox_rules(&caller, &conv, &sandbox, level, backend, home, walls::rules) {
        Ok(rules) => ok(serde_json::to_value(rules).unwrap_or(Value::Null)),
        Err(error) if error == crate::sandbox::rules::NOT_YOURS => refusal("forbidden", error, None),
        Err(error) => refusal("invalid", error, None),
    }
}

// ── the sandbox's OS choice (OS1 `vm::image::BOX_OSES`, OS2 `walls::level::choose_os`) ──

fn os_pc() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Whether a Linux choice would run in Ducky's VM (`level_for` answering `Vm`): the walls
/// aren't switched off and the VM is installed with its image. Never wakes the VM.
// ponytail: mirrors mod.rs's private `vm_req`; call it once it is public.
fn vm_ready() -> bool {
    use crate::sandbox::vm::{self, EngineState};
    !matches!(level::level(), level::Level::Off)
        && matches!(
            vm::production().map(|engine| engine.state()),
            Some(EngineState::Ready | EngineState::Starting | EngineState::Sleeping | EngineState::Stopping)
        )
}

/// `sandbox_os_get(chat_id)`: the chat's choice (`""` = this PC's own OS) and the box OSes.
fn os_get_answer(os: String, vm_ready: bool) -> Value {
    let choices: Vec<Value> = crate::sandbox::vm::image::BOX_OSES.iter().map(|os| json!({"id": os.id, "label": os.label})).collect();
    json!({"ok": true, "os": os, "choices": choices, "pc": os_pc(), "vm_ready": vm_ready})
}

/// `sandbox_os_set(os, chat_id)`: `""` clears, else a box OS id. Starts nothing: the next
/// command or `sandbox_open` makes the box.
fn os_set_answer(args: &Fields, save: impl FnOnce(&str, &str) -> Result<(), String>) -> Value {
    let chat = asking_chat(args);
    if chat.is_empty() {
        return refusal("invalid", "Setting a sandbox's OS needs its chat (chat_id).".into(), None);
    }
    let os = arg(args, "os").trim().to_string();
    if !os.is_empty() && crate::sandbox::vm::image::box_os(&os).is_none() {
        let ids: Vec<&str> = crate::sandbox::vm::image::BOX_OSES.iter().map(|o| o.id).collect();
        let why = format!("No sandbox OS {os:?}: choose one of {}, or \"\" for this PC's own OS.", ids.join(", "));
        return refusal("invalid", why, None);
    }
    match save(&chat, &os) {
        Ok(()) => json!({"ok": true, "os": os}),
        Err(error) => refusal("invalid", error, None),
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

/// `ok: true` on a success answer; an answer that already says `ok` keeps it.
fn ok(mut out: Value) -> Value {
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_stale_restore_or_switch_says_its_own_action() {
        let restore = super::stale_volumes_for("restored", "restore");
        assert_eq!(restore["code"], "stale_generation");
        assert!(restore["error"].as_str().unwrap().ends_with("nothing was restored.") && restore["fix"].as_str().unwrap().ends_with("then restore."), "{restore}");
        assert!(!restore.to_string().contains("deleted") && !restore.to_string().contains("remove"));
        let remove = super::stale_volumes();
        assert!(remove["error"].as_str().unwrap().contains("nothing was deleted") && remove["fix"].as_str().unwrap().ends_with("then remove."));
        let source = include_str!("panel.rs");
        let body = |name: &str| source[source.find(name).unwrap()..].split("\n}\n").next().unwrap().to_string();
        assert!(body("fn restore_answer(").contains("stale_volumes_for(\"restored\", \"restore\")"));
        assert!(body("fn cutover_answer(").contains("stale_volumes_for(\"switched\", \"switch\")"));
    }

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
        let access = |name| find(name).map(|m| m.access);
        for write in ["sandbox_restore", "sandbox_set_budget", "sandbox_change_apply", "walls_update_wsl", "sandbox_kube_action", "sandbox_storage_apply"] {
            assert_eq!(access(write), Some(Access::Write), "{write}");
        }
        for read in ["sandbox_rows", "sandbox_rules", "sandbox_check_result", "sandbox_change_propose", "sandbox_kube_overview"] {
            assert_eq!(access(read), Some(Access::Read), "{read}");
        }
        assert_eq!(find("sandbox_restore").map(|m| m.params), Some(&["backup_id", "generation"][..]));
    }

    #[test]
    fn an_app_rows_details_come_from_its_program() {
        let code = |v: Value| v["code"].as_str().unwrap_or_default().to_string();
        let inspect = |row: &str, chat: &str| inspect_answer("sandbox_inspect", &Fields::from_iter([("row_id".to_string(), json!(row)), ("chat_id".to_string(), json!(chat))]), None);
        assert_eq!(code(inspect("app:chat-a/web", "chat-b")), "forbidden", "another chat's app");
        assert_eq!(code(inspect("app:chat-a", "")), "not_found", "no app name");
        assert_eq!(code(inspect("app:chat-s912-none/web", "")), "not_found", "not running");
        assert_eq!(code(app_details("chat-a/web", "chat-a", "sandbox_files")), "unsupported");
        let row = json!({"pid": 4242, "name": "web", "alive": true});
        let out = app_summary(&row, &["node".into(), "server.js".into()], "/w", 3, 64 * 1024 * 1024, 512, "native");
        assert_eq!((&out["kind"], &out["pid"], &out["processes"]), (&json!("app"), &json!(4242), &json!(3)));
        assert_eq!((&out["memory_mb"], &out["memory_cap_mb"], &out["walls"]), (&json!(64.0), &json!(512), &json!("native")));
        assert_eq!(out["command"], json!(["node", "server.js"]));
    }

    #[test]
    fn the_tabs_row_ids_name_their_chat_and_app() {
        assert_eq!(shell_row("sandbox:31aa"), ("31aa", ""));
        assert_eq!(shell_row("app:31aa/devapp"), ("31aa", "devapp"));
        assert_eq!(shell_row("app:31aa"), ("31aa", ""));
        assert_eq!(shell_row("31aa"), ("31aa", ""), "a bare chat id still works");
        let body = &include_str!("panel.rs")[include_str!("panel.rs").find("async fn shell_answer(").unwrap()..];
        assert!(body[..body.find("\n}\n").unwrap()].contains("valid_conv(conv)"), "the parsed chat is the one checked");
    }

    #[test]
    fn an_apps_details_name_its_env_and_never_show_a_value() {
        let events = [
            json!({"kind": "launch", "pid": 7, "env": {"OLD": "x"}}),
            json!({"kind": "launch", "pid": 9, "env": {"S912_TOKEN": "secret-value-1", "API_URL": "http://x"}}),
            json!({"kind": "exited", "pid": 9, "env": {"NOT": "me"}}),
        ];
        let names = launch_env_names(&events, 9);
        assert_eq!(names, ["API_URL", "S912_TOKEN"]);
        let mut out = app_summary(&json!({"pid": 9, "name": "envapp"}), &["node".into()], "/w", 1, 0, 0, "native");
        out["env_names"] = json!(names);
        let text = out.to_string();
        assert!(!text.contains("secret-value-1") && !text.contains("http://x"), "{text}");
        assert!(launch_env_names(&events, 5).is_empty(), "no launch record: no names");
        assert_eq!(launch_env_names(&[json!({"kind": "launch", "pid": 3, "env": ["A=1"]})], 3), ["A"]);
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
    fn volume_attach_and_detach_bind_new_parameters_after_the_chat() {
        assert_eq!(find("sandbox_volume_attach").map(|m| (m.params, m.access)), Some((&["volume", "target", "mode='ro'", "chat_id=''", "path=''"][..], Access::Write)));
        assert_eq!(find("sandbox_volume_detach").map(|m| m.params), Some(&["volume", "target", "chat_id=''"][..]));
        assert!(SERVED.contains(&"sandbox_volume_attach") && SERVED.contains(&"sandbox_volume_detach"));
        let src = include_str!("panel.rs");
        assert!(src.contains("tools::tab_volume_action(&chat, name == \"sandbox_volume_attach\", page)"), "the page runs the agent tools' own code");
    }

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
        for name in SERVED {
            assert!(find(name).is_some(), "{name} is served but not in the catalog");
        }
        // The rest answer the typed refusal and run nothing (the served ones are not run
        // here: they would start a PC check or a WSL prompt).
        for method in CATALOG.iter().filter(|m| !SERVED.contains(&m.name)) {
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
    fn the_rules_method_refuses_a_foreign_chat() {
        let args = Fields::from_iter([("conv_id".to_string(), json!("chat-a")), ("chat_id".to_string(), json!("chat-b"))]);
        let out = rules_answer(&args, &walls::Level::Off, "off", None);
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["code"], "forbidden");
        assert_eq!(out["error"], crate::sandbox::rules::NOT_YOURS, "the error passes through unchanged");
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

    fn fields(pairs: &[(&str, Value)]) -> Fields {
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
        assert!(SERVED.contains(&"sandbox_shell"));
        assert!(methods()["sandbox_shell"].reach == Reach::ThisPc);
        let out = call(api(), "sandbox_shell", fields(&[("row_id", json!("svc-1"))]), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden", "{out}");
    }

    #[tokio::test]
    async fn logs_without_an_inventory_are_unsupported() {
        let out = logs_answer(None, &fields(&[("row_id", json!("svc-1"))])).await;
        assert_eq!(out["code"], "unsupported", "{out}");
        assert_eq!(out["unavailable"], true);
    }

    #[test]
    fn a_range_reaches_the_history() {
        use crate::sandbox::stats::tests::{p, set, Fake};
        use crate::sandbox::stats::{Measure, Meter, Target};
        let (fake, meter) = (Fake::default(), Meter::default());
        set(&fake, &[p(10, 1, "node", 612, 0.0)]);
        let shop = [Target { name: "shop".into(), kind: "app".into(), sandbox: "s1".into(), measure: Measure::Tree(10), limit_mb: None }];
        let today = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("row_ids", json!(["shop"]))]));
        assert_eq!(today["ok"], true, "{today}");
        assert!(today.get("history").is_none(), "no range: today's answer only: {today}");
        let day = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("row_ids", json!(["shop"])), ("range", json!("24h"))]));
        assert_eq!(day["range"], "24h", "{day}");
        assert!(day["history"]["shop"].is_array(), "{day}");
        assert_eq!(day["history_note"], HISTORY_NOTE);
        let bad = metrics_answer(&meter, &fake, &shop, &[], &fields(&[("range", json!("1w"))]));
        assert_eq!(bad["code"], "invalid", "{bad}");
    }

    #[test]
    fn the_restore_checks_the_generation_over_the_chats_the_volumes_page_listed() {
        use crate::sandbox::volumes::Kind;
        let store = Volumes::in_memory();
        store.declare("chat-a", "shop", Kind::Volume, &json!({"orders": null}), 1).unwrap();
        // A cleared chat's kept volume: no row, still on the page to be removed.
        store.declare("chat-b", "old", Kind::Volume, &json!({"data": null}), 1).unwrap();
        let rows = [container("svc-a", "chat-a", "running")];
        let kept = || vec!["chat-b".to_string()];
        let page = volumes_page(&store, &page_chats("", &rows, kept), true, 2);
        let checked = volumes_generation(&listed(&store, &page_chats("", &rows, kept)));
        assert_eq!(page["generation"], json!(checked), "the tab sends the page's generation back unchanged: {page}");
        // The old check summed the rows' chats only: never the page's number while a kept volume was listed.
        let rows_only = volumes_generation(&listed(&store, &job_chats(&Fields::new(), &rows)));
        assert_ne!(json!(rows_only), page["generation"], "{page}");
        // An agent naming its chat gets that chat's page and check.
        assert_eq!(page_chats("chat-a", &rows, kept), ["chat-a"]);
        // Two listings of the same set, in another order or later, give the same generation.
        let mut later = listed(&store, &page_chats("", &rows, kept));
        later.reverse();
        assert_eq!(volumes_generation(&later), checked);
        let source = include_str!("panel.rs");
        let body = |name: &str| source[source.find(name).unwrap()..].split("\n}\n").next().unwrap().to_string();
        for f in ["fn backups_live(", "fn volumes_answer("] {
            assert!(body(f).contains("page_chats(&asking_chat(args), &rows, containers::volume_owners)"), "{f} lists the page's chats");
        }
    }

    fn cluster_row(state: &str) -> Row {
        Row { id: "ducky-a-1".into(), kind: "cluster".into(), name: "ducky-a-1".into(), owner_chat: "chat-a".into(), state: state.into(), ..Default::default() }
    }

    fn pod(name: &str, memory_mb: u64) -> crate::sandbox::vm::pod_stats::Pod {
        crate::sandbox::vm::pod_stats::Pod { namespace: "default".into(), name: name.into(), cpu_percent: 1.0, memory_mb }
    }

    #[test]
    fn pods_are_read_for_a_cluster_row() {
        let out = pods_reply(Some(cluster_row("running")), |name| {
            assert_eq!(name, "ducky-a-1");
            Ok(vec![pod("shop-api-1", 480), pod("coredns-1", 12)])
        });
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["pods"][0]["name"], "shop-api-1");
        assert_eq!(out["pods"][1]["memory_mb"], 12);
        let not_a_cluster = Row { kind: "container".into(), ..cluster_row("running") };
        assert_eq!(pods_reply(Some(not_a_cluster), |_| panic!("only a cluster is asked"))["code"], "not_found");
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
    fn a_stopped_cluster_starts_nothing() {
        let out = pods_reply(Some(cluster_row("stopped")), |_| panic!("a stopped cluster runs no kubectl"));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["state"], "stopped");
        assert_eq!(out["pods"], json!([]));
    }

    // ── the Images page ──

    const CANARY: &str = "canary-t0ken-9e2b";

    /// The credential store in memory; `down` makes every write fail.
    #[derive(Default)]
    struct MemVault {
        keys: std::sync::Mutex<HashMap<String, String>>,
        down: bool,
    }

    impl crate::sandbox::registry::Vault for MemVault {
        fn put(&self, key: &str, value: &crate::sandbox::registry::Secret) -> Result<(), String> {
            if self.down {
                return Err("the credential store is locked".into());
            }
            self.keys.lock().unwrap().insert(key.into(), value.expose().into());
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<crate::sandbox::registry::Secret>, String> {
            Ok(self.keys.lock().unwrap().get(key).map(|v| crate::sandbox::registry::Secret::new(v.clone())))
        }
        fn remove(&self, key: &str) -> Result<(), String> {
            self.keys.lock().unwrap().remove(key);
            Ok(())
        }
    }

    static PULLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// A registry that offers one digest for this PC's platform and counts pulls. A manifest
    /// read counts too: Ducky's real client (`PodmanClient::manifest`) pulls to read one.
    struct Offers;

    impl crate::sandbox::registry::Client for Offers {
        fn manifest(&self, _: &crate::sandbox::registry::Reference, platform: &str, _: Option<&crate::sandbox::registry::Secret>) -> Result<crate::sandbox::registry::Manifest, crate::sandbox::registry::PullError> {
            PULLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::sandbox::registry::Manifest { digest: format!("sha256:{}", "a".repeat(64)), platform: platform.into() })
        }
        fn pull(&self, _: &crate::sandbox::registry::Reference, digest: &str, _: &str, _: Option<&crate::sandbox::registry::Secret>, _: std::time::Duration) -> Result<String, crate::sandbox::registry::PullError> {
            PULLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(digest.into())
        }
        fn cached(&self, _: &crate::sandbox::registry::Reference, _: Option<&str>) -> Option<String> {
            None
        }
    }

    fn test_registry(vault: MemVault) -> crate::sandbox::registry::Registry {
        crate::sandbox::registry::Registry::new(Box::new(Offers), Box::new(vault), Box::new(|o: &crate::sandbox::vm::OwnerKey| Some(o.sandbox.clone())), None)
    }

    fn connect_req(username: &str) -> Fields {
        fields(&[("req", json!({"project": "P", "registry": "ghcr.io", "username": username, "secret": CANARY}))])
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_connect_a_registry() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Images, spy);
        for name in ["sandbox_registry_connect", "sandbox_registry_revoke", "sandbox_container_create"] {
            let out = call_in(&services, api(), name, connect_req("me"), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
            assert!(!out.to_string().contains(CANARY));
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst), "no handler ran for a remote caller");
    }

    #[test]
    fn the_secret_is_in_no_answer_and_no_error() {
        let reg = test_registry(MemVault::default());
        let ok = registry_answer(&reg, "sandbox_registry_connect", &connect_req("me"));
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["connection"]["state"], "connected");
        let bad_name = registry_answer(&reg, "sandbox_registry_connect", &connect_req("me:you"));
        assert_eq!(bad_name["code"], "invalid", "{bad_name}");
        let down = registry_answer(&test_registry(MemVault { down: true, ..Default::default() }), "sandbox_registry_connect", &connect_req("me"));
        assert_eq!(down["ok"], false, "{down}");
        let revoked = registry_answer(&reg, "sandbox_registry_revoke", &fields(&[("project", json!("P")), ("registry", json!("ghcr.io"))]));
        assert_eq!(revoked["connection"]["state"], "revoked", "{revoked}");
        for out in [ok, bad_name, down, revoked] {
            assert!(!out.to_string().contains(CANARY), "the secret leaked: {out}");
        }
    }

    #[test]
    fn a_create_goes_through_the_saved_containers() {
        let body = body_of("create_answer");
        assert!(body.contains("containers::with_live(") && body.contains("containers::create(ctx, &spec)") && body.contains("containers::saved_reply("), "{body}");
        let page = json!({"project": "P", "image": "nginx:1", "name": "web", "command": null, "args": ["-g", "daemon off;"], "ports": [{"host_ip": "127.0.0.1", "host_port": 0, "guest_port": 80}], "volumes": [{"name": "data", "guest": "/data"}], "mounts": [], "env": {"A": "1"}, "limits": {"memory_mb": 256, "cpus": 0.5}, "platform": ""});
        let spec = container_spec(&page).unwrap();
        assert_eq!((spec.name.as_str(), spec.image.as_str(), spec.memory_mb), ("web", "nginx:1", 256));
        assert_eq!(spec.command, Some(vec!["-g".to_string(), "daemon off;".to_string()]));
        assert_eq!((spec.ports[0].container, spec.ports[0].host), (80, 0));
        assert_eq!(spec.data[0].target, "/data");
        // No limits named (or 0): an image run's caps, never a refused 0 MB.
        let room = crate::sandbox::resource_control::budgets().containers;
        for limits in [json!(null), json!({"memory_mb": 0, "cpus": 0})] {
            let bare = container_spec(&json!({"image": "nginx:1", "name": "web", "limits": limits})).unwrap();
            assert_eq!((bare.memory_mb, bare.cpus), (room.memory_mb.min(crate::sandbox::containers::DEFAULT_MEMORY_MB), f64::from(room.cpus)));
            assert!(bare.memory_mb >= 64 && bare.cpus > 0.0);
        }
        let no_chat = create_answer(&fields(&[("spec", page)]));
        assert_eq!(no_chat["code"], "invalid", "a create without its chat starts nothing: {no_chat}");
        assert!(body_of("create_answer").contains("create_job(crate::sandbox::project_services::operations(),"), "the tab's create is a job in the one journal");
    }

    #[test]
    fn the_tabs_create_answers_its_job_at_once_and_a_quick_refusal_as_before() {
        use crate::sandbox::operations::{MemJournal, Operations};
        use std::time::{Duration, Instant};
        let ops: &'static Operations = Box::leak(Box::new(Operations::open(Arc::new(crate::sandbox::vm::FakeEngine::ready()), Arc::new(MemJournal::default()), 1)));
        let owner = OwnerKey::new("chat-a", "P");
        // A wake and a pull take minutes (S9.23: the tab's call timed out at 30 s, no job left):
        // the answer is the running job.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let at = Instant::now();
        let slow = create_job(ops, owner.clone(), "web", Duration::from_millis(50), move || {
            let _ = wait.recv();
            json!({"ok": false, "name": "web", "error": "VM operation not available: run"})
        });
        assert!(at.elapsed() < Duration::from_secs(5));
        assert_eq!((&slow["ok"], &slow["job"]["state"], &slow["job"]["action"]), (&json!(true), &json!("running"), &json!("create")), "{slow}");
        let id = slow["job"]["job_id"].as_u64().unwrap();
        go.send(()).unwrap();
        // Its failure stays on the job the tab polls.
        let failed = loop {
            let now = ops.status(id, &owner).unwrap();
            if now.state != JobState::Running {
                break now;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(failed.state, JobState::Failed("VM operation not available: run".into()));
        // A refusal within the wait is the answer itself, its conflict kept for the retry button.
        let conflict = json!({"field": "port", "value": 5432, "suggestion": 5433});
        let taken = create_job(ops, owner.clone(), "db", Duration::from_secs(5), move || json!({"ok": false, "name": "db", "error": "Port 5432 is in use on this PC.", "conflict": conflict}));
        assert_eq!((&taken["ok"], &taken["conflict"]["suggestion"]), (&json!(false), &json!(5433)), "{taken}");
        assert_eq!(ops.list("chat-a").len(), 2, "both are jobs in the one journal");
    }

    #[test]
    fn a_preview_pulls_nothing() {
        let before = PULLS.load(std::sync::atomic::Ordering::SeqCst);
        let out = preview_answer(&test_registry(MemVault::default()), &fields(&[("ref", json!("ghcr.io/team/api:1")), ("project", json!("P"))]));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["preview"]["source"], crate::sandbox::registry::Reference::parse("ghcr.io/team/api:1").source());
        // Not in the store: said so, no digest (reading one from the registry pulls).
        assert_eq!(out["preview"]["cached"], false);
        assert!(out["preview"]["digest"].is_null(), "{out}");
        assert!(out["preview"]["note"].as_str().unwrap().contains("isn't on this PC yet"), "{out}");
        assert_eq!(PULLS.load(std::sync::atomic::Ordering::SeqCst), before, "a preview never pulls");
        assert!(body_of("preview_answer").contains("reg.peek(&owner, &image)") && !body_of("preview_answer").contains("reg.resolve("));
    }

    #[test]
    fn a_stored_image_for_another_platform_previews_as_not_runnable() {
        let mut foreign = json!({"platform": "linux/amd64", "platform_ok": true, "image": {"platform": "linux/arm64"}});
        stored_platform(&mut foreign, "linux/amd64");
        assert_eq!((&foreign["platform"], &foreign["platform_ok"]), (&json!("linux/arm64"), &json!(false)));
        let mut native = json!({"platform": "linux/amd64", "platform_ok": true, "image": {"platform": "linux/amd64"}});
        stored_platform(&mut native, "linux/amd64");
        assert_eq!(native["platform_ok"], true);
        assert_eq!((&foreign["platform_known"], &native["platform_known"]), (&json!(true), &json!(true)), "read from the stored image");
        let mut unknown = json!({"platform": "linux/amd64", "platform_ok": true, "platform_known": false, "image": null});
        stored_platform(&mut unknown, "linux/amd64");
        assert_eq!(unknown["platform_ok"], true, "nothing stored: Run stays offered (the run checks)");
        assert_eq!(unknown["platform_known"], false, "nothing stored: the preview says it does not know the platform");
    }

    // ── image import and export ──

    /// A PC file the person picked: absolute on every OS (it need not exist yet).
    fn picked(name: &str) -> String {
        std::env::temp_dir().join(format!("ducky-transfer-{}", crate::api::uuid4())).join(name).to_string_lossy().into_owned()
    }

    fn transfer_req(req: Value) -> Fields {
        fields(&[("req", req), ("chat_id", json!("chat-a")), ("generation", json!(3))])
    }

    #[test]
    fn an_import_job_carries_the_file_then_the_index() {
        let file = picked("api.tar");
        let change = service_change("sandbox_image_transfer", &transfer_req(json!({"direction": "import", "ref": "", "project": "shop", "host_path": file, "overwrite": false}))).unwrap();
        assert_eq!(change.resource, "api");
        assert_eq!(change.args, vec!["import".to_string(), file.clone(), "0".to_string()]);
        assert!(change.grant.is_none(), "no grant in the arguments");
        let with_index = service_change("sandbox_image_transfer", &transfer_req(json!({"direction": "import", "host_path": file, "index": 2}))).unwrap();
        assert_eq!(with_index.args[2], "2");
    }

    #[test]
    fn an_export_job_carries_the_image_then_the_file() {
        let file = picked("api.tar");
        let change = service_change("sandbox_image_transfer", &transfer_req(json!({"direction": "export", "ref": "ducky-1a2b/api:1", "project": "shop", "host_path": file, "overwrite": false}))).unwrap();
        assert_eq!(change.resource, "api");
        assert_eq!(change.args, vec!["export".to_string(), "ducky-1a2b/api:1".to_string(), file]);
        assert_eq!(change.seen.0, 3);
    }

    #[test]
    fn a_transfer_without_a_file_makes_no_job() {
        let cases = [
            json!({"direction": "import", "host_path": ""}),
            json!({"host_path": picked("api.tar")}),
            json!({"direction": "export", "ref": "ducky-1a2b/api:1", "host_path": "api.tar"}),
            json!({"direction": "import", "host_path": std::env::temp_dir().to_string_lossy()}),
            json!({"direction": "export", "ref": "", "host_path": picked("api.tar")}),
        ];
        for req in cases {
            let refused = service_change("sandbox_image_transfer", &transfer_req(req.clone())).err().unwrap_or_else(|| panic!("a job was made for {req}"));
            assert_eq!(refused["code"], "invalid", "{req}: {refused}");
            assert!(refused["error"].as_str().unwrap().contains("no transfer job was made"), "{refused}");
        }
        assert!(refused_names_field("host_path"));
    }

    fn refused_names_field(field: &str) -> bool {
        let refused = service_change("sandbox_image_transfer", &transfer_req(json!({"direction": "import"}))).err().unwrap();
        refused["error"].as_str().unwrap().contains(field)
    }

    #[test]
    fn every_catalog_name_is_served_or_listed() {
        let src = include_str!("panel.rs");
        let rows = &src[src.find("\ncatalog! {\n").expect("the catalog")..];
        let rows = &rows[..rows.find("\n}\n").expect("its end")];
        let names: Vec<&str> = rows.lines().filter_map(|line| line.trim().strip_prefix('"')?.split_once("\" =>").map(|(name, _)| name)).collect();
        assert_eq!(names.len(), CATALOG.len(), "every catalog row was read");
        let arms = body_of("builtin");
        let unserved: Vec<&str> = UNSERVED.iter().map(|(name, _)| *name).collect();
        for name in &names {
            let served = SERVED.contains(name) || SERVED_ELSEWHERE.contains(name);
            let listed = unserved.contains(name);
            assert!(served != listed, "{name}: in exactly one of SERVED/SERVED_ELSEWHERE and UNSERVED (served {served}, listed {listed})");
            if SERVED.contains(name) {
                let armed = arms.contains(&format!("\"{name}\"")) || name.starts_with("sandbox_change_");
                assert!(armed, "{name} is served but no handler arm (other than `_`) names it");
            }
        }
        for (name, why) in UNSERVED {
            assert!(names.contains(name), "{name} is listed but not in the catalog");
            assert!(!why.trim().is_empty(), "{name} needs its reason");
        }
        assert_eq!(unserved.len(), unserved.iter().collect::<std::collections::BTreeSet<_>>().len(), "a name listed twice");
    }

    // ── row commands: networks, processes, clear ──

    /// A VM that answers every podman call (`network exists`: no) and records it.
    #[derive(Default)]
    struct NetVm(std::sync::Mutex<Vec<Vec<String>>>);

    impl crate::sandbox::vm::Commands for NetVm {
        fn run(&self, _: &crate::sandbox::vm::OperationKey, _: &crate::sandbox::vm::OwnerKey, job: &crate::sandbox::vm::JobSpec) -> crate::sandbox::vm::VmResult<crate::sandbox::vm::JobResult> {
            self.0.lock().unwrap().push(job.args.clone());
            let exit_code = if job.args.get(1).map(String::as_str) == Some("exists") { 1 } else { 0 };
            Ok(crate::sandbox::vm::JobResult { exit_code, stdout: Vec::new(), stderr: Vec::new() })
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-panel-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_join_goes_through_the_ledger() {
        let dir = scratch("net");
        let ledger = networks::Ledger::new(dir.join("networks.json"));
        let owner = crate::sandbox::vm::OwnerKey::new("chat-a", "shop");
        let me = networks::Chat { owner: &owner, title: "shop", sandbox: &dir };
        let members = [Member { container: "ducky-chat-a-api".into(), service: "api".into() }];
        let vm = NetVm::default();
        let stale = network_answer(&vm, &ledger, true, &me, "team", &members, Some(4), 5);
        assert_eq!(stale["code"], "stale_generation", "{stale}");
        assert!(vm.0.lock().unwrap().is_empty() && ledger.read().is_empty(), "a stale click changes nothing");
        let out = network_answer(&vm, &ledger, true, &me, "team", &members, Some(5), 5);
        assert_eq!(out["ok"], true, "{out}");
        assert!(ledger.read().get("team").is_some_and(|chats| chats.contains_key("chat-a")), "the seat is in the ledger");
        assert!(vm.0.lock().unwrap().iter().any(|a| a.starts_with(&["network".to_string(), "connect".to_string()])));
        let left = network_answer(&vm, &ledger, false, &me, "team", &[], Some(5), 5);
        assert_eq!(left["ok"], true, "{left}");
        assert!(!ledger.read().get("team").is_some_and(|chats| chats.contains_key("chat-a")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn container(id: &str, chat: &str, state: &str) -> Row {
        Row { id: id.into(), kind: "service".into(), name: format!("ducky-{id}"), owner_chat: chat.into(), state: state.into(), detail: "{}".into() }
    }

    #[test]
    fn processes_of_another_chats_container_are_refused() {
        let rows = [container("web", "chat-a", "running"), container("db", "chat-a", "exited")];
        let out = processes_answer(&rows, false, "chat-b", "web", "", |_| panic!("another chat's container is never read"));
        assert_eq!(out["code"], "forbidden", "{out}");
        let page = processes_answer(&rows, false, "chat-a", "web", "", |name| {
            assert_eq!(name, "ducky-web");
            Ok("PID   COMMAND\n1     nginx\n29    nginx\n".into())
        });
        assert_eq!(page["items"][1], json!({"pid": 29, "name": "nginx"}), "{page}");
        assert_eq!(page["next_cursor"], Value::Null);
        let stopped = processes_answer(&rows, false, "chat-a", "db", "", |_| panic!("a stopped container runs no podman"));
        assert_eq!((stopped["ok"].clone(), stopped["items"].clone()), (json!(true), json!([])), "{stopped}");
        // Started from the tab since the last listing: the cache still says exited, top answers.
        let started = processes_answer(&rows, true, "chat-a", "db", "", |_| Ok("PID COMMAND\n1 nginx\n".into()));
        assert_eq!(started["items"], json!([{"pid": 1, "name": "nginx"}]), "{started}");
    }

    struct NoCompose;

    impl crate::sandbox::vm::stacks::Runner for NoCompose {
        fn resolve(&self, _: &Path, _: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn compose(&self, _: &[String], _: Option<&[u8]>, _: u64) -> Result<String, String> {
            Ok(String::new())
        }
        fn volume_create(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn job(id: u64, chat: &str, resource: &str, state: JobState) -> Job {
        Job {
            id,
            key: crate::sandbox::vm::OperationKey(format!("up/r{id}/shop/{resource}@0")),
            owner: OwnerKey::new(chat, "shop"),
            resource: resource.into(),
            generation: Generation(0),
            kind: crate::sandbox::operations::Kind::Run,
            state,
            outcome: None,
            progress: vec![],
            journal_error: None,
        }
    }

    /// chat-a has jobs 1, 2, 3; chat-b has job 9; chat-c (no row: its create failed) has job 5.
    /// `""` is every chat's, as the dispatch's `ops.list_all()`.
    fn journal(chat: &str) -> Vec<Job> {
        match chat {
            "chat-a" => vec![job(1, "chat-a", "web", JobState::Succeeded), job(2, "chat-a", "db", JobState::Failed("boom".into())), job(3, "chat-a", "web", JobState::Running)],
            "chat-b" => vec![job(9, "chat-b", "api", JobState::Queued)],
            "chat-c" => vec![job(5, "chat-c", "probe", JobState::Failed("VM operation not available: run".into()))],
            "" => ["chat-a", "chat-b", "chat-c"].into_iter().flat_map(journal).collect(),
            _ => vec![],
        }
    }

    #[test]
    fn the_job_list_is_newest_first_and_paged() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let first = jobs_answer(&fields(&[("chat_id", json!("chat-a")), ("limit", json!(2))]), &rows, &journal);
        let ids: Vec<&str> = first["items"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert_eq!(ids, ["3", "2"], "{first}");
        assert_eq!(first["next_cursor"], "2");
        assert_eq!(first["items"][1]["state"], "failed");
        assert_eq!(first["items"][1]["error"], "boom");
        let second = jobs_answer(&fields(&[("chat_id", json!("chat-a")), ("limit", json!(2)), ("cursor", json!("2"))]), &rows, &journal);
        assert_eq!(second["items"][0]["id"], "1");
        assert_eq!(second["items"][0]["state"], "done");
        assert_eq!(second["next_cursor"], Value::Null);
        // No chat named: every chat's jobs, newest first; chat-c has no row (S9.23: an agent's
        // failed create never reached the tab), and its job is listed and found.
        let all = jobs_answer(&Fields::new(), &rows, &journal);
        assert_eq!(all["items"][0]["id"], "9", "{all}");
        assert_eq!(all["items"].as_array().unwrap().len(), 5);
        assert!(all["items"].as_array().unwrap().iter().all(|j| j["chat"].as_str().is_some_and(|c| c.starts_with("chat-"))), "each job names its chat: {all}");
        let failed = job_answer(&fields(&[("job_id", json!("5"))]), &rows, &journal);
        assert_eq!((&failed["job"]["state"], &failed["job"]["error"]), (&json!("failed"), &json!("VM operation not available: run")), "{failed}");
        // The dispatch hands the tab every chat's jobs for `""`.
        assert!(include_str!("panel.rs").contains("if chat.is_empty() { ops.list_all() } else { ops.list(chat) }"));
    }

    #[test]
    fn the_tabs_own_start_and_stop_are_listed_first() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let web = &rows[0].id;
        let tab = [
            json!({"id": "tab-sandbox_action-stop-stack:chat-a/shop-7", "state": "done", "started": 100, "ended": 130, "error": null}),
            json!({"id": format!("tab-sandbox_action-start-{web}-8"), "state": "running", "started": 140, "ended": null, "error": null}),
            json!({"id": "tab-sandbox_action-restart-stack:chat-b/blog-9", "state": "failed", "started": 150, "ended": 160, "error": "no"}),
        ];
        let all = jobs_answer_with(&Fields::new(), &rows, &journal, &tab);
        let items = all["items"].as_array().unwrap();
        assert_eq!(items.len(), 8, "3 tab jobs and 5 journal jobs: {all}");
        assert_eq!((&items[0]["action"], &items[0]["resource"], &items[0]["state"]), (&json!("restart"), &json!("blog"), &json!("failed")));
        assert_eq!((&items[1]["action"], &items[1]["row_id"], &items[1]["started"]), (&json!("start"), &json!(web), &json!(140)));
        assert_eq!((&items[2]["row_id"], &items[2]["resource"], &items[2]["ended"]), (&json!("stack:chat-a/shop"), &json!("shop"), &json!(130)));
        assert_eq!(items[3]["id"], "9", "the journal follows");
        // A chat sees only its own tab jobs.
        let a = jobs_answer_with(&fields(&[("chat_id", json!("chat-a"))]), &rows, &journal, &tab);
        let actions: Vec<&str> = a["items"].as_array().unwrap().iter().take(2).filter_map(|j| j["action"].as_str()).collect();
        assert_eq!(actions, ["start", "stop"], "{a}");
        // Anything that isn't a tab action's job is left out.
        assert!(tab_job_item(&json!({"id": "tab-sandbox_image_remove--x-1"}), &rows, "").is_none());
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

    #[test]
    fn a_job_of_another_chat_is_not_shown_to_a_chat_caller() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let as_b = |extra: (&str, Value)| fields(&[("chat_id", json!("chat-b")), extra]);
        assert_eq!(job_answer(&as_b(("job_id", json!("1"))), &rows, &journal)["code"], "not_found");
        let listed = jobs_answer(&as_b(("limit", json!(100))), &rows, &journal);
        assert!(listed["items"].as_array().unwrap().iter().all(|j| j["id"] == "9"), "{listed}");
        let refused = cancel_job(&as_b(("job_id", json!("1"))), &rows, &journal, |_, _| panic!("another chat's job is never cancelled"));
        assert_eq!(refused["code"], "not_found", "{refused}");
        // The owner comes from the journal, whatever the arguments say.
        let mine = cancel_job(&fields(&[("job_id", json!("3"))]), &rows, &journal, |id, owner| {
            assert_eq!((id, owner.chat.as_str()), (3, "chat-a"));
            Ok(job(3, "chat-a", "web", JobState::Cancelled))
        });
        assert_eq!(mine["job"]["state"], "cancelled", "{mine}");
    }

    #[test]
    fn cancelling_an_ended_job_says_it_already_finished() {
        let rows = [container("web", "chat-a", "running")];
        // Succeeded, failed, and chat-c's failed create (S9.23 answered `ok:true, cancel_requested:true`).
        for id in ["1", "2", "5"] {
            let out = cancel_job(&fields(&[("job_id", json!(id))]), &rows, &journal, |_, _| panic!("an ended job is never cancelled"));
            assert_eq!((&out["ok"], &out["code"], &out["job"]["id"]), (&json!(false), &json!("already_done"), &json!(id)), "{out}");
            assert!(out.get("cancel_requested").is_none(), "{out}");
        }
    }

    #[test]
    fn an_unknown_job_is_not_found() {
        let rows = [container("web", "chat-a", "running")];
        let unknown = fields(&[("job_id", json!("99"))]);
        assert_eq!(job_answer(&unknown, &rows, &journal)["code"], "not_found");
        assert_eq!(timeline_answer(&unknown, &journal, &|_, _| panic!("no events read for an unknown job"))["code"], "not_found");
        assert_eq!(cancel_job(&unknown, &rows, &journal, |_, _| panic!("nothing cancelled"))["code"], "not_found");
        assert_eq!(utc_ms("1970-01-02T00:00:01Z"), 86_401_000);
    }

    /// chat-a: builds 1 (failed) and 2 (running); chat-b: build 1.
    fn build_book(chat: &str) -> History {
        let record = |id: u64, result: &str, started: f64| Record { id, chat: chat.into(), job: format!("image-build-{chat}-{id}"), target: format!("ducky-x/api:{id}"), result: result.into(), started, changes: vec!["Dockerfile".into()], ..Default::default() };
        match chat {
            "chat-a" => History { last_id: 2, records: vec![record(1, "failed", 10.0), record(2, "running", 20.0)] },
            "chat-b" => History { last_id: 1, records: vec![record(1, "succeeded", 30.0)] },
            _ => History::default(),
        }
    }

    #[test]
    fn the_build_history_is_the_chats_own() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let out = build_history_answer(&fields(&[("chat_id", json!("chat-a"))]), &rows, &build_book);
        let ids: Vec<&str> = out["items"].as_array().unwrap().iter().filter_map(|b| b["id"].as_str()).collect();
        assert_eq!(ids, ["image-build-chat-a-2", "image-build-chat-a-1"], "only chat-a's, newest first: {out}");
        assert_eq!(out["items"][1]["status"], "failed");
        assert_eq!(out["items"][1]["changed_inputs"], json!(["Dockerfile"]));
        assert_eq!(out["items"][0]["finished"], Value::Null, "a running build has no end");
        // chat-b can't watch chat-a's build.
        let foreign = build_watch_answer(&fields(&[("chat_id", json!("chat-b")), ("job_id", json!("image-build-chat-a-2"))]), &rows, &build_book);
        assert_eq!(foreign["code"], "not_found", "{foreign}");
        assert!(body_of("builtin").contains("builds::history(chat)"), "the panel reads builds.rs's history");
    }

    #[test]
    fn the_tab_lists_builds_of_chats_without_a_row() {
        // No chat asked and no row at all (no container left, VM asleep): the saved histories still list.
        let saved = || vec!["chat-b".to_string(), "chat-a".to_string()];
        assert_eq!(build_chats(&fields(&[]), &[], saved), ["chat-a", "chat-b"]);
        let rows = [container("web", "chat-a", "running")];
        assert_eq!(build_chats(&fields(&[]), &rows, saved), ["chat-a", "chat-b"], "a chat with a row and a history once");
        // An asking chat sees its own only.
        assert_eq!(build_chats(&fields(&[("chat_id", json!("chat-b"))]), &rows, || panic!("no other chat read")), ["chat-b"]);
        assert!(body_of("chat_builds").contains("build_chats(args, rows, crate::sandbox::builds::chats)"));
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

    #[test]
    fn a_build_cancel_without_a_vm_is_disconnected() {
        let rows = [container("web", "chat-a", "running")];
        let args = fields(&[("job_id", json!("image-build-chat-a-2"))]);
        let out = cancel_build(&args, &rows, &build_book, None::<fn(&str, u64) -> Result<(), String>>);
        assert_eq!(out["code"], no_engine()["code"], "{out}");
        // With a VM: the build's own chat and number, from the history.
        let ok = cancel_build(&args, &rows, &build_book, Some(|chat: &str, id: u64| {
            assert_eq!((chat, id), ("chat-a", 2));
            Ok(())
        }));
        assert_eq!(ok["cancel_requested"], true, "{ok}");
    }

    /// Podman volumes in memory; every import is recorded by volume.
    #[derive(Default)]
    struct FakeIo {
        data: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
        imports: std::sync::Mutex<Vec<String>>,
        writers: Vec<String>,
    }

    impl VolumeIo for FakeIo {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(self.writers.clone())
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(self.data.lock().unwrap().contains_key(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
            let bytes = self.data.lock().unwrap().get(engine).cloned().ok_or("no such volume")?;
            out.write_all(&bytes).map_err(|e| e.to_string())
        }
        fn create(&self, engine: &str) -> Result<(), String> {
            self.data.lock().unwrap().insert(engine.into(), Vec::new());
            Ok(())
        }
        fn import(&self, engine: &str, input: &mut dyn std::io::Read) -> Result<(), String> {
            let mut bytes = Vec::new();
            input.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            self.imports.lock().unwrap().push(engine.into());
            self.data.lock().unwrap().insert(engine.into(), bytes);
            Ok(())
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            self.data.lock().unwrap().remove(engine);
            Ok(())
        }
    }

    /// chat-a's `shop_db` volume (an empty tar) and a FakeIo holding it.
    fn shop_db() -> (Volumes, FakeIo, String) {
        use crate::sandbox::volumes::Kind;
        let store = Volumes::in_memory();
        store.declare("chat-a", "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
        let engine = store.list("chat-a")[0].engine.clone();
        let io = FakeIo::default();
        io.data.lock().unwrap().insert(engine.clone(), vec![0u8; 1024]);
        (store, io, engine)
    }

    #[test]
    fn a_backup_lists_after_it_is_made() {
        let (store, io, engine) = shop_db();
        let base = scratch("backups");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        assert_eq!(made["job"]["state"], "done", "{made}");
        assert_eq!(made["job"]["integrity"], "pass");
        let listed = backups_answer(&vols, &[], &engine, "", &dir_of);
        assert_eq!(listed["items"].as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!(listed["items"][0]["verified"], true);
        assert_eq!((&listed["items"][0]["protected"], &listed["items"][0]["label"]), (&json!(false), &Value::Null));
        // A protected one: its manifest says so, the list says so, and it still verifies.
        let kept = backup_answer(&io, &vols, &engine, true, &dir_of, u64::MAX, &[], 101);
        let manifest: Value = serde_json::from_slice(&std::fs::read(kept["job"]["backup"]["manifest"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(manifest["protected"], true, "{manifest}");
        let listed = backups_answer(&vols, &[], &engine, "", &dir_of);
        assert_eq!((&listed["items"][0]["protected"], &listed["items"][0]["label"], &listed["items"][0]["verified"]), (&json!(true), &json!("protected"), &json!(true)), "newest first: {listed}");
        assert_eq!(listed["items"][1]["protected"], false);
        assert_eq!((&listed["items"][0]["id"], &listed["items"][1]["id"]), (&kept["job"]["id"], &made["job"]["id"]));
        assert!(include_str!("panel.rs").contains(&["backup::export_volume(io, &pf, ", "&id"].concat()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_backup_counts_the_volumes_measured_size_and_says_when_it_has_none() {
        let (store, io, engine) = shop_db();
        let base = scratch("backups-size");
        let dir_of = |chat: &str| base.join(chat);
        // Not measured: no size on the page, and the backup is made and says so.
        let vols = store.list("chat-a");
        assert_eq!(volume_info(&vols[0])["size_mb"], Value::Null, "never 0 MB");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        assert_eq!(made["job"]["state"], "done", "{made}");
        assert!(made["job"]["note"].as_str().unwrap().contains("couldn't be measured"), "{made}");
        // Measured: its size is shown and a disk without room for it is refused before anything is written.
        store.record_sizes(&std::collections::BTreeMap::from([(engine.clone(), 5 * 1024 * 1024)])).unwrap();
        let vols = store.list("chat-a");
        assert_eq!(volume_info(&vols[0])["size_mb"], 5);
        let full = backup_answer(&io, &vols, &engine, false, &dir_of, 1024 * 1024, &[], 200);
        assert_eq!(full["job"]["state"], "failed", "{full}");
        assert!(full["job"]["error"].as_str().unwrap().contains("not enough space") && full["job"]["note"].is_null(), "{full}");
        assert_eq!(backups_answer(&vols, &[], &engine, "", &dir_of)["items"].as_array().map(Vec::len), Some(1), "only the first");
        // The live backup measures a volume that has no size yet, before it checks the room.
        let source = include_str!("panel.rs");
        let live = &source[source.find("fn backups_live(").unwrap()..];
        let (measure, backup) = (live.find("storage::measure_sizes_into(ctx.volumes)").unwrap(), live.find("return backup_answer(").unwrap());
        assert!(measure < backup);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backups_list_from_disk_once_the_volume_is_listed_no_more_for_the_asking_chat_only() {
        let (store, io, engine) = shop_db();
        let base = scratch("backups-gone");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let kept = backup_answer(&io, &vols, &engine, true, &dir_of, u64::MAX, &[], 100);
        assert_eq!(kept["job"]["state"], "done", "{kept}");
        // Another chat's folder holds a backup claiming the same volume: never listed for chat-a.
        let theirs = backup_answer(&io, &vols, &engine, false, &|_: &str| base.join("chat-b"), u64::MAX, &[], 200);
        assert_eq!(theirs["job"]["state"], "done", "{theirs}");
        // The VM is gone: no engine and the store lists nothing.
        let listed = backups_answer(&[], &["chat-a".to_string()], &engine, "", &dir_of);
        assert_eq!(listed["items"].as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!((&listed["items"][0]["id"], &listed["items"][0]["protected"], &listed["items"][0]["verified"]), (&kept["job"]["id"], &json!(true), &json!(true)), "{listed}");
        // The panel route keeps the asking chat (it dropped it, so a removed VM's chat was unknown).
        let kept = crate::api::router::named("sandbox_backups", Some(&json!({"row_id": engine, "chat_id": "chat-a"}))).unwrap();
        assert_eq!(kept["chat_id"], "chat-a", "{kept:?}");
        // No asking chat: a volume the store doesn't list is not found.
        assert_eq!(backups_answer(&[], &[], &engine, "", &dir_of)["code"], "not_found");
        // Another chat asking finds nothing of chat-a's.
        assert_eq!(backups_answer(&[], &["chat-c".to_string()], &engine, "", &dir_of)["items"], json!([]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_apps_menus_stop_names_the_row_the_tab_would_stop() {
        use super::{stop_target, Row};
        use crate::sandbox::vm::logs::ContainerRow;
        let part = |chat: &str, kind: &str, name: &str, container: &str| ContainerRow { conv_id: chat.into(), kind: kind.into(), name: name.into(), container: container.into(), running: true, ..Default::default() };
        let rows = [
            part("c1", "stack", "shop", "shop-web-1"),
            part("c1", "container", "ducky-c1-redis", "ducky-c1-redis"),
            part("c1", "kube", "api-pod", "api-pod-web"),
            part("c1", "cluster", "demo", "demo-control-plane"),
            part("c2", "container", "theirs", "theirs"),
        ];
        let ids = [Row { id: "abc123".into(), kind: "service".into(), name: "ducky-c1-redis".into(), owner_chat: "c1".into(), ..Default::default() }];
        assert_eq!(stop_target("c1", "shop", &rows, &ids).unwrap(), "stack:c1/shop");
        assert_eq!(stop_target("c1", "ducky-c1-redis", &rows, &ids).unwrap(), "abc123");
        assert_eq!(stop_target("c1", "api-pod", &rows, &ids).unwrap(), "pod:c1/api-pod");
        assert_eq!(stop_target("c1", "demo", &rows, &ids).unwrap_err()["code"], "unsupported");
        for (chat, name) in [("c1", "theirs"), ("", "theirs"), ("c1", "gone")] {
            assert_eq!(stop_target(chat, name, &rows, &ids).unwrap_err()["code"], "not_found", "{chat}/{name}");
        }
    }

    #[test]
    fn a_rows_limits_reach_its_own_chat_and_name() {
        use super::set_limits_answer;
        let asked = std::cell::RefCell::new(Vec::new());
        let set = |chat: &str, name: &str, mb: u64, cpus: f64, force: bool| {
            asked.borrow_mut().push((chat.to_string(), name.to_string(), mb, cpus, force));
            json!({"ok": true})
        };
        let args = |v: serde_json::Value| v.as_object().cloned().unwrap().into_iter().collect::<super::Fields>();
        let ok = set_limits_answer(None, &args(json!({"row_id": "app:c1/ducky-ui-dev", "limits": {"memory_mb": 1024, "cpus": 1.5}, "force": true})), &set);
        assert_eq!(ok["ok"], true);
        assert_eq!(*asked.borrow(), [("c1".to_string(), "ducky-ui-dev".to_string(), 1024, 1.5, true)]);
        // An unknown row, and a call with nothing to change, reach nothing.
        assert_eq!(set_limits_answer(None, &args(json!({"row_id": "nope", "limits": {"memory_mb": 512}})), &set)["code"], "not_found");
        assert_eq!(set_limits_answer(None, &args(json!({"row_id": "app:c1/x", "limits": {}})), &set)["code"], "invalid");
        assert_eq!(asked.borrow().len(), 1);
    }

    #[test]
    fn metrics_and_stats_measure_the_chats_containers() {
        // `inventory::watched` turns each lone container, stack and cluster into a
        // `Measure::Containers` target (inventory's own test); both reads must ask for them.
        assert!(include_str!("panel.rs").contains(&["(watchdog::app_rows(), ", "inventory::watched())"].concat()));
        assert!(include_str!("panel.rs").contains(&["chain(watchdog::pid_rows())", ".chain(containers)"].concat()));
        assert!(include_str!("tools.rs").contains(&["rows.extend(super::super::inventory::", "watched());"].concat()));
    }

    #[test]
    fn a_stack_row_and_its_service_rows_get_their_figures_and_another_chats_dont() {
        use crate::sandbox::stats::{tests::Fake, Meter};
        let ps = json!([
            {"Id": "w1", "Names": ["ducky-aaaa1111-shop-web-1"], "State": "running", "Labels": {"ducky.chat": "chat-a", "com.docker.compose.project": "ducky-aaaa1111-shop"}},
            {"Id": "d1", "Names": ["ducky-aaaa1111-shop-db-1"], "State": "running", "Labels": {"ducky.chat": "chat-a", "com.docker.compose.project": "ducky-aaaa1111-shop"}},
            {"Id": "b1", "Names": ["ducky-bbbb2222-blog-web-1"], "State": "running", "Labels": {"ducky.chat": "chat-b", "com.docker.compose.project": "ducky-bbbb2222-blog"}},
        ])
        .to_string();
        let rows = crate::sandbox::rows::parse_ps(&ps).unwrap();
        let fake = Fake::default();
        fake.ready.set(true);
        let line = |name: &str, mb: u64| format!(r#"{{"Name":"{name}","CPUNano":0,"MemUsage":{},"MemLimit":0,"PIDs":1}}"#, mb * 1024 * 1024);
        *fake.podman.borrow_mut() = [line("ducky-aaaa1111-shop-web-1", 300), line("ducky-aaaa1111-shop-db-1", 200), line("ducky-bbbb2222-blog-web-1", 700)].join("\n");
        let meter = Meter::default();
        let stack_a = "stack:chat-a/ducky-aaaa1111-shop";
        let stack_b = "stack:chat-b/ducky-bbbb2222-blog";
        let ask = |chat: &str| {
            let mut args = vec![("row_ids", json!(["w1", "d1", "b1", stack_a, stack_b])), ("range", json!("10m"))];
            if !chat.is_empty() {
                args.push(("chat_id", json!(chat)));
            }
            metrics_answer(&meter, &fake, &[], &rows, &fields(&args))
        };
        let mb = |out: &Value, id: &str| out["series"][id].as_array().unwrap().iter().map(|p| p["memory_mb"].as_u64().unwrap()).collect::<Vec<_>>();
        let tab = ask("");
        assert_eq!((mb(&tab, "w1"), mb(&tab, "d1"), mb(&tab, stack_a), mb(&tab, stack_b)), (vec![300], vec![200], vec![500], vec![700]), "{tab}");
        assert!(tab["series"]["w1"][0]["at"].as_u64().unwrap() > 1_000_000_000, "unix seconds");
        // chat-a asking: its own rows only; chat-b's service and stack answer nothing.
        let a = ask("chat-a");
        assert_eq!((mb(&a, stack_a), mb(&a, "b1"), mb(&a, stack_b)), (vec![500], vec![], vec![]), "{a}");
        assert!(a["history"].get("b1").is_none() && a["rows"].as_array().unwrap().is_empty(), "{a}");
    }

    #[test]
    fn compose_files_are_listed_nested_without_heavy_folders_or_links_out() {
        let base = std::env::temp_dir().join(format!("ducky-compose-files-{}", crate::api::uuid4()));
        let (mine, other) = (base.join("chat-a"), base.join("chat-b"));
        let put = |path: PathBuf| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "services: {}\n").unwrap();
        };
        put(mine.join("work/page/compose.yaml"));
        put(mine.join("work/shop/docker-compose.yml"));
        put(mine.join("work/shop/Compose.override.YAML"));
        put(mine.join("work/shop/notes.yaml"));
        put(mine.join("work/app/node_modules/pkg/compose.yaml"));
        put(mine.join("work/.git/compose.yaml"));
        put(mine.join("work/app/target/compose.yml"));
        put(mine.join("a/b/c/d/e/f/compose.yaml")); // depth 7: past the limit
        put(other.join("work/secret/compose.yaml"));
        // A link (a junction on Windows) to another chat's folder is never followed.
        crate::sandbox::paths::tests::link_folder(&other.join("work"), &mine.join("work").join("out"));
        let out = compose_file_list(&mine);
        let paths: Vec<&str> = out["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_eq!(paths, vec!["work/page/compose.yaml", "work/shop/Compose.override.YAML", "work/shop/docker-compose.yml"], "{out}");
        assert_eq!(out["truncated"], false);
        assert!(!out.to_string().contains("secret"), "another chat's file: {out}");
        // No chat: an empty list and why.
        let none = compose_files_live(&fields(&[]));
        assert_eq!((&none["ok"], &none["files"]), (&json!(true), &json!([])), "{none}");
        assert!(none["reason"].as_str().is_some_and(|r| !r.is_empty()));
        #[cfg(windows)]
        let _ = std::fs::remove_dir(mine.join("work").join("out"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn compose_files_stop_at_their_count() {
        let base = std::env::temp_dir().join(format!("ducky-compose-many-{}", crate::api::uuid4()));
        for i in 0..=COMPOSE_FILES_MAX {
            let dir = base.join(format!("p{i:03}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("compose.yaml"), "").unwrap();
        }
        let out = compose_file_list(&base);
        assert_eq!((out["files"].as_array().unwrap().len(), &out["truncated"]), (COMPOSE_FILES_MAX, &json!(true)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn each_stack_service_gets_its_containers_meter_row() {
        use crate::sandbox::stats::{tests::Fake, Measure, Meter, Target};
        let fake = Fake::default();
        fake.ready.set(true);
        let line = |name: &str, mb: u64| format!(r#"{{"Name":"{name}","CPUNano":0,"MemUsage":{},"MemLimit":0,"PIDs":1}}"#, mb * 1024 * 1024);
        *fake.podman.borrow_mut() = [line("shop-web-1", 300), line("shop-db-1", 200), line("blog-web-1", 700)].join("\n");
        let stack = |name: &str, chat: &str, containers: &[&str]| Target {
            name: name.into(),
            kind: "stack".into(),
            sandbox: chat.into(),
            measure: Measure::Containers(containers.iter().map(|c| c.to_string()).collect()),
            limit_mb: None,
        };
        let targets = [stack("shop", "chat-a", &["shop-web-1", "shop-db-1"]), stack("blog", "chat-b", &["blog-web-1"])];
        let meter = Meter::default();
        let ask = |args: &[(&str, Value)]| metrics_answer(&meter, &fake, &targets, &[], &fields(args));
        let row = |out: &Value, name: &str| out["rows"].as_array().unwrap().iter().find(|r| r["name"] == name).cloned();
        let tab = ask(&[]);
        let web = row(&tab, "shop-web-1").unwrap_or_else(|| panic!("{tab}"));
        assert_eq!((&web["sandbox"], &web["memory_mb"], &web["peak_mb"], &web["kind"]), (&json!("chat-a"), &json!(300), &json!(300), &json!("service")), "{tab}");
        assert_eq!(row(&tab, "shop-db-1").unwrap()["memory_mb"], 200);
        assert_eq!(row(&tab, "shop").unwrap()["memory_mb"], 500, "the stack's own row stays");
        assert_eq!(tab["sandboxes"]["chat-a"]["memory_mb"], 500, "services aren't counted twice");
        let a = ask(&[("chat_id", json!("chat-a"))]);
        assert!(row(&a, "shop-web-1").is_some() && row(&a, "blog-web-1").is_none(), "{a}");
    }

    #[test]
    fn a_backups_job_id_is_found_by_sandbox_job() {
        let (store, io, engine) = shop_db();
        let base = scratch("backup-jobs");
        let dir_of = |chat: &str| base.join(chat);
        let made = backup_answer(&io, &store.list("chat-a"), &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        for asking in [vec![], vec![("chat_id", json!("chat-a"))]] {
            let mut args: Vec<(&str, Value)> = asking.clone();
            args.push(("job_id", json!(id)));
            let found = backup_job(&fields(&args), &base).unwrap_or_else(|| panic!("{id} for {asking:?}"));
            assert_eq!((&found["job"]["id"], &found["job"]["action"], &found["job"]["state"]), (&json!(id), &json!("backup"), &json!("done")), "{found}");
            assert_eq!(found["job"]["row_id"], json!(engine));
        }
        assert!(backup_job(&fields(&[("chat_id", json!("chat-b")), ("job_id", json!(id))]), &base).is_none(), "another chat's backup");
        assert!(backup_job(&fields(&[("job_id", json!("../chat-a"))]), &base).is_none());
        assert!(backup_job(&fields(&[("job_id", json!("nope-1"))]), &base).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_restore_never_writes_the_source_volume() {
        let (store, io, engine) = shop_db();
        let base = scratch("restore");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let current = volumes_generation(&vols);
        let stale = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current + 1))]), current, &dir_of, 101);
        assert_eq!(stale["code"], "stale_generation", "{stale}");
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current))]), current, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        let copy = out["job"]["copy_id"].as_str().unwrap();
        assert_ne!(copy, engine);
        assert_eq!(*io.imports.lock().unwrap(), [copy.to_string()], "only the new copy is written");
        assert_eq!(io.data.lock().unwrap()[&engine], vec![0u8; 1024], "the source is untouched");
        assert_eq!(store.link(copy).map(|l| l.role), Some(crate::sandbox::volumes::Role::Restored), "the copy is registered");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_restore_into_another_project_is_the_volume_its_stack_mounts() {
        use crate::sandbox::volumes::{engine_name, VolumeKey};
        let (store, io, engine) = shop_db();
        let base = scratch("restore-other");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let current = volumes_generation(&vols);
        let into = |project: &str, vols: &[Volume], current: u64| {
            restore_answer(&io, &store, vols, &fields(&[("backup_id", json!(id)), ("target_project", json!(project)), ("generation", json!(current))]), current, &dir_of, 101)
        };
        let out = into("shop-copy", &vols, current);
        assert_eq!(out["job"]["state"], "done", "{out}");
        // The name `shop-copy`'s stack mounts for `shop_db` (`stacks::attach_volumes`), declared for it.
        let mounted = engine_name(&VolumeKey { chat: "chat-a".into(), project: "shop-copy".into(), name: "shop_db".into() });
        assert_eq!(out["job"]["copy_id"], mounted.as_str());
        assert_eq!(store.access("chat-a", "shop-copy", "shop_db").map(|v| v.engine), Ok(mounted.clone()));
        assert_eq!(*io.imports.lock().unwrap(), std::slice::from_ref(&mounted), "only the new volume is written");
        assert_eq!(io.data.lock().unwrap()[&engine], vec![0u8; 1024], "the source's name and data are untouched");
        // Not fresh any more: a second restore into it is refused and writes nothing.
        let vols = store.list("chat-a");
        let again = into("shop-copy", &vols, volumes_generation(&vols));
        assert_eq!(again["job"]["state"], "failed", "{again}");
        assert_eq!(io.imports.lock().unwrap().len(), 1);
        // Another chat's view never finds chat-a's backup.
        let theirs = into("mine", &[], 0);
        assert_eq!(theirs["code"], "not_found", "{theirs}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_volumes_page_stops_waiting_for_the_engine_well_inside_its_own_call() {
        // The page's call ends after 30 s; the read holds the index lock, so two pages in a row must fit.
        assert!(LISTING_LIMIT.as_secs() * 2 < 30, "{LISTING_LIMIT:?}");
        // The look at the machine and the list together leave the page more than 10 s.
        assert!((crate::sandbox::vm::pod_stats::PAGE_LOOK + LISTING_LIMIT).as_secs() < 20);
        let store = Volumes::in_memory();
        let slow = || Err::<Vec<EngineVolume>, String>("timed out after 8s".into());
        assert!(adopt_for_tab(&store, "", slow, 5).is_empty(), "a slow engine adds nothing and the page goes on");
    }

    #[test]
    fn a_restore_takes_the_asking_chats_backup_when_another_chat_has_the_same_id() {
        let (store, io, engine) = shop_db();
        let base = scratch("restore-same-id");
        let dir_of = |chat: &str| base.join(chat);
        let mut vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        // Another chat, first by name, backed up a volume of the same name in the same second.
        std::fs::create_dir_all(dir_of("chat-0")).unwrap();
        std::fs::copy(dir_of("chat-a").join(format!("{id}.tar")), dir_of("chat-0").join(format!("{id}.tar"))).unwrap();
        let mut theirs: Value = serde_json::from_slice(&std::fs::read(dir_of("chat-a").join(format!("{id}.manifest.json"))).unwrap()).unwrap();
        theirs["source"]["chat"] = "chat-0".into();
        std::fs::write(dir_of("chat-0").join(format!("{id}.manifest.json")), theirs.to_string()).unwrap();
        // The person's tab lists both chats' volumes.
        let mut other = vols[0].clone();
        other.key.chat = "chat-0".into();
        other.engine = format!("{}-theirs", other.engine);
        vols.insert(0, other);
        let current = volumes_generation(&vols);
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop-copy")), ("generation", json!(current)), ("chat_id", json!("chat-a"))]), current, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        let copy = out["job"]["copy_id"].as_str().unwrap();
        assert!(copy.contains("chat-a") && !copy.contains("chat-0"), "restored into the other chat: {copy}");
        // The tab names no chat: nothing says which of the two is meant, so neither is restored.
        let written = io.imports.lock().unwrap().len();
        let tab = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop-tab")), ("generation", json!(current))]), current, &dir_of, 101);
        assert_eq!(tab["code"], "conflict", "{tab}");
        assert_eq!(io.imports.lock().unwrap().len(), written, "nothing was restored");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// walls fixtures-x64 (data_stale_confirmation_is_refused): two chats backed up their `data`
    /// volumes in the same second, and the tab's restore gave one chat the other's data.
    #[test]
    fn same_named_volumes_backed_up_in_the_same_second_restore_their_own_data() {
        use crate::sandbox::volumes::Kind;
        let (store, io, mine) = shop_db();
        store.declare("chat-0", "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
        store.declare("chat-a", "blog", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
        let vols: Vec<Volume> = ["chat-0", "chat-a"].iter().flat_map(|chat| store.list(chat)).collect();
        assert_eq!(vols.len(), 3);
        for v in &vols {
            io.data.lock().unwrap().insert(v.engine.clone(), vec![0u8; 1024]);
        }
        let base = scratch("restore-same-second");
        let dir_of = |chat: &str| base.join(chat);
        let ids: Vec<String> = vols
            .iter()
            .map(|v| {
                let made = backup_answer(&io, &vols, &v.engine, false, &dir_of, u64::MAX, &[], 100);
                assert_eq!(made["job"]["state"], "done", "{made}");
                made["job"]["id"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(ids.iter().collect::<std::collections::BTreeSet<_>>().len(), 3, "{ids:?}");
        // As the tab asks: the id and no chat.
        let at = vols.iter().position(|v| v.engine == mine).unwrap();
        let current = volumes_generation(&vols);
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(ids[at])), ("target_project", json!("shop-copy")), ("generation", json!(current))]), current, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        let own = crate::sandbox::volumes::engine_name(&crate::sandbox::volumes::VolumeKey { chat: "chat-a".into(), project: "shop-copy".into(), name: "shop_db".into() });
        assert_eq!(out["job"]["copy_id"], own.as_str());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_backup_is_found_in_the_asking_chats_folder_once_the_vm_and_its_record_are_gone() {
        let (store, io, engine) = shop_db();
        let base = scratch("restore-gone");
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, true, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        // The VM was removed: no volume in the engine, no record in a fresh index.
        io.data.lock().unwrap().remove(&engine);
        let fresh = Volumes::in_memory();
        let ask = |chat: &str| restore_answer(&io, &fresh, &[], &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(0)), ("chat_id", json!(chat))]), 0, &dir_of, 101);
        assert_eq!(ask("chat-b")["code"], "not_found", "another chat's folder is never searched");
        // Found through the asking chat's own folder (no volume lists it any more), and restored
        // into another project's fresh volume as ever; never into the source's own name.
        let out = restore_answer(&io, &fresh, &[], &fields(&[("backup_id", json!(id)), ("target_project", json!("shop-new")), ("generation", json!(0)), ("chat_id", json!("chat-a"))]), 0, &dir_of, 101);
        assert_eq!(out["job"]["state"], "done", "{out}");
        assert_ne!(out["job"]["copy_id"], engine.as_str());
        assert_eq!(ask("chat-a")["job"]["state"], "failed", "into its own project: a copy that can't be registered without its source is taken back");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// chat-a's `shop_db` backed up and restored to a copy: `(store, declared engine, copy engine)`.
    fn restored_shop_db(tag: &str) -> (Volumes, String, String) {
        let (store, io, engine) = shop_db();
        let base = scratch(tag);
        let dir_of = |chat: &str| base.join(chat);
        let vols = store.list("chat-a");
        let made = backup_answer(&io, &vols, &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let current = volumes_generation(&vols);
        let out = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current))]), current, &dir_of, 101);
        let copy = out["job"]["copy_id"].as_str().unwrap_or_else(|| panic!("{out}")).to_string();
        let _ = std::fs::remove_dir_all(&base);
        (store, engine, copy)
    }

    #[test]
    fn a_restore_then_cutover_switches_with_the_volumes_own_generation() {
        use crate::sandbox::volumes::Role;
        let (store, engine, copy) = restored_shop_db("cutover-own-gen");
        let vols = store.list("chat-a");
        let page = volumes_generation(&vols);
        let own = vols.iter().find(|v| v.engine == engine).unwrap().generation;
        assert_ne!(page, own, "the page's sum is not the volume's generation");
        let args = |volume: &str, copy: &str, generation: u64| fields(&[("volume_id", json!(volume)), ("copy_id", json!(copy)), ("generation", json!(generation))]);
        // A page that loaded before the restore: refused, nothing switched.
        let stale = cutover_answer(&vols, &args(&engine, &copy, page + 1), page, |_, _| panic!("a stale page switched a volume"));
        assert_eq!(stale["code"], "stale_generation", "{stale}");
        assert_eq!(store.link(&copy).map(|l| l.role), Some(Role::Restored), "nothing changed");
        let mut passed = None;
        let out = cutover_answer(&vols, &args(&engine, &copy, page), page, |v, copy| {
            passed = Some(v.generation);
            store.cut_over(&v.engine, copy, v.generation)
        });
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(passed, Some(own), "cut_over got the volume's own generation");
        assert_eq!(out["cutover"], json!({"service": "shop_db", "prior": engine, "restored": copy}));
        assert_eq!(store.link(&engine).map(|l| l.role), Some(Role::Rollback), "the old volume is kept as the rollback");
        // The undo: the rollback volume as `copy_id` switches back.
        let vols = store.list("chat-a");
        let page = volumes_generation(&vols);
        let back = cutover_answer(&vols, &args(&copy, &engine, page), page, |v, copy| store.cut_over(&v.engine, copy, v.generation));
        assert_eq!(back["ok"], true, "{back}");
        assert_eq!(store.link(&copy).map(|l| l.role), Some(Role::Rollback));
        // A copy nobody registered is cut_over's refusal, unchanged.
        let vols = store.list("chat-a");
        let page = volumes_generation(&vols);
        let stray = cutover_answer(&vols, &args(&engine, "ducky-vol-stray", page), page, |v, copy| store.cut_over(&v.engine, copy, v.generation));
        assert_eq!(stray["code"], "conflict", "{stray}");
        assert_eq!(stray["error"], "ducky-vol-stray is not a registered restored copy");
    }

    #[test]
    fn an_agent_caller_cannot_cut_over() {
        let out = local_only(false, "switch a volume to a restored copy", || panic!("an agent switched a volume"));
        assert_eq!(out["code"], "forbidden", "{out}");
        let live = body_of("backups_live");
        assert!(live.contains("local_only(true, \"switch a volume to a restored copy\", ||"), "the cutover is gated");
        assert!(live.contains("ctx.volumes.cut_over(&v.engine, copy, v.generation)"), "the volume's own generation, never the page's sum");
        assert!(live.contains("restore_answer(&io, ctx.volumes,"), "a restore registers its copy in the one store");
        assert!(SERVED.contains(&"sandbox_volume_cutover") && !UNSERVED.iter().any(|(name, _)| *name == "sandbox_volume_cutover"));
    }

    #[test]
    fn a_cutover_with_the_service_running_is_refused() {
        let (store, io, engine) = shop_db();
        let base = scratch("cutover");
        let dir_of = |chat: &str| base.join(chat);
        let made = backup_answer(&io, &store.list("chat-a"), &engine, false, &dir_of, u64::MAX, &[], 100);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        let vols = store.list("chat-a");
        let current = volumes_generation(&vols);
        let restored = restore_answer(&io, &store, &vols, &fields(&[("backup_id", json!(id)), ("target_project", json!("shop")), ("generation", json!(current))]), current, &dir_of, 101);
        let copy = restored["job"]["copy_id"].as_str().unwrap_or_else(|| panic!("{restored}")).to_string();
        store.mount("chat-a", "shop", "shop_db", "ducky-db", "shop", 102).unwrap();
        let running = store.list("chat-a");
        let gen = volumes_generation(&running);
        let args = fields(&[("volume_id", json!(engine)), ("copy_id", json!(copy)), ("generation", json!(gen))]);
        let out = cutover_answer(&running, &args, gen, |v, copy| store.cut_over(&v.engine, copy, v.generation));
        assert_eq!(out["code"], "conflict", "{out}");
        assert_eq!(store.link(&copy).map(|l| l.role), Some(crate::sandbox::volumes::Role::Restored), "the copy is still a copy");
        assert!(out["error"].as_str().unwrap_or_default().contains("stop"), "{out}");
        let _ = std::fs::remove_dir_all(&base);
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
        for name in ["sandbox_backup", "sandbox_backups", "sandbox_restore_copy", "sandbox_volume_cutover"] {
            let out = call_in(&services, api(), name, fields(&[("row_id", json!("v")), ("generation", json!(1))]), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A ready (or sleeping) engine holding leftovers; records each removal.
    struct FakeDisk {
        ready: bool,
        items: std::sync::Mutex<Vec<storage::Item>>,
        removed: std::sync::Mutex<Vec<String>>,
    }

    impl FakeDisk {
        fn with(ready: bool, ids: &[&str]) -> Self {
            let item = |id: &str| storage::Item { id: id.into(), name: format!("leftover-{id}"), piece: storage::Piece::Artifact, token: None, layers: vec![], bytes: Some(MIB), users: vec![], done: true };
            FakeDisk { ready, items: std::sync::Mutex::new(ids.iter().map(|id| item(id)).collect()), removed: Default::default() }
        }
    }

    impl Disk for FakeDisk {
        fn engine_id(&self) -> String {
            "vm-1".into()
        }
        fn state(&self) -> crate::sandbox::vm::EngineState {
            if self.ready { crate::sandbox::vm::EngineState::Ready } else { crate::sandbox::vm::EngineState::Sleeping }
        }
        fn ducky_machine(&self) -> bool {
            true
        }
        fn items(&self, _: usize) -> crate::sandbox::vm::VmResult<Vec<storage::Item>> {
            assert!(self.ready, "a sleeping engine is never listed");
            Ok(self.items.lock().unwrap().clone())
        }
        fn usage(&self) -> storage::Usage {
            storage::Usage { allocation: Some(64 * MIB), host: None, store: Some(self.items.lock().unwrap().len() as u64 * MIB) }
        }
        fn remove(&self, item: &storage::Item) -> crate::sandbox::vm::VmResult<()> {
            self.removed.lock().unwrap().push(item.id.clone());
            self.items.lock().unwrap().retain(|i| i.id != item.id);
            Ok(())
        }
    }

    #[test]
    fn usage_never_wakes_a_sleeping_vm() {
        let dir = scratch("storage-usage");
        let cache = dir.join("usage.json");
        std::fs::write(&cache, json!({"machine_allocation": 64 * MIB, "private_layers": 300 * MIB, "shared_layers": 100 * MIB, "volumes": 50 * MIB, "measured_at": 1.0}).to_string()).unwrap();
        // FakeDisk::items panics when asleep: the inventory must come from the cache.
        let inv = storage::inventory(&FakeDisk::with(false, &["a"]), &cache, None);
        let out = storage_usage_answer(inv, (10 * 1024 * MIB, 200 * 1024 * MIB));
        assert_eq!(out["live"], false, "{out}");
        assert_eq!(out["usage"]["image_layers_mb"], 400);
        assert_eq!(out["usage"]["shared_layers_mb"], 100);
        assert_eq!(out["usage"]["active_data_mb"], 50);
        assert_eq!(out["usage"]["host_free_mb"], 10 * 1024);
        // The disk's real size: never "of 0 MB".
        assert_eq!(out["usage"]["host_total_mb"], 200 * 1024);
        assert!(!out["unknown"].as_array().unwrap().contains(&json!("host_total_mb")), "{out}");
        assert!(out["unknown"].as_array().unwrap().contains(&json!("cache_mb")), "never-measured figures are named: {out}");
        assert!(body_of("builtin").contains("storage::inventory(&CachedOnly,"), "production reads the cache only");
        let none = storage_usage_answer(None, (u64::MAX, u64::MAX));
        assert!(none["unknown"].as_array().unwrap().contains(&json!("host_total_mb")), "an unread disk is named: {none}");
        assert!(none["note"].is_string(), "{none}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_removes_only_ids_from_its_preview() {
        let disk = FakeDisk::with(true, &["a", "b"]);
        let index = crate::sandbox::resources::Index::new();
        let kept = std::sync::Mutex::new(Vec::new());
        let preview = storage_preview_answer(&disk, &index, &kept);
        let id = preview["preview"]["preview_id"].as_str().unwrap_or_else(|| panic!("{preview}")).to_string();
        let offered: Vec<&str> = preview["preview"]["items"].as_array().unwrap().iter().filter(|i| i.get("protected").is_none()).filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(offered, ["a", "b"], "{preview}");
        assert_eq!(preview["preview"]["items"][0]["size_mb"], 1, "each leftover's own measured size, never 0: {preview}");
        assert_eq!(preview["preview"]["items"][0]["unique_mb"], 1, "{preview}");
        let out = storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["a"]))]), &disk, &index, &kept);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*disk.removed.lock().unwrap(), ["a"], "only the picked id goes");
        assert_eq!(out["result"]["outcomes"].as_array().unwrap().len(), 1, "{out}");
        // An id the preview never offered removes nothing.
        let again = storage_preview_answer(&disk, &index, &kept);
        let id = again["preview"]["preview_id"].as_str().unwrap().to_string();
        let stray = storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["zzz"]))]), &disk, &index, &kept);
        assert_eq!(stray["code"], "invalid", "{stray}");
        assert_eq!(disk.removed.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_stale_preview_removes_nothing() {
        let disk = FakeDisk::with(true, &["a"]);
        let index = crate::sandbox::resources::Index::new();
        let kept = std::sync::Mutex::new(Vec::new());
        let out = storage_apply_answer(&fields(&[("preview_id", json!("old")), ("ids", json!(["a"]))]), &disk, &index, &kept);
        assert_eq!(out["code"], "stale_generation", "{out}");
        let preview = storage_preview_answer(&disk, &index, &kept);
        let id = preview["preview"]["preview_id"].as_str().unwrap().to_string();
        assert_eq!(storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["a"]))]), &disk, &index, &kept)["ok"], true);
        let used = storage_apply_answer(&fields(&[("preview_id", json!(id)), ("ids", json!(["a"]))]), &disk, &index, &kept);
        assert_eq!(used["code"], "stale_generation", "a used preview removes nothing: {used}");
        assert_eq!(disk.removed.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_preview_with_the_engine_off_runs_nothing() {
        // FakeDisk::items panics when asleep: the off state lists nothing and loads no index.
        let kept = std::sync::Mutex::new(Vec::new());
        let out = storage_preview_live(&FakeDisk::with(false, &["a"]), Path::new("unused.json"), || panic!("the index was loaded with the engine off"), &kept);
        assert_eq!(out["code"], "disconnected", "{out}");
        assert_eq!(out, storage_off());
        assert!(kept.lock().unwrap().is_empty(), "no preview was kept");
        let live = body_of("storage_live");
        assert!(live.contains("let Some(disk) = storage::production_disk() else { return storage_off() };"), "no engine: the off state before anything else");
        assert!(body_of("builtin").contains("Some(disk) => storage::inventory(&disk, &cache, None),"), "usage measures a running engine");
    }

    #[test]
    fn a_preview_lists_before_it_loads_the_index() {
        let dir = scratch("storage-order");
        let cache = dir.join("usage.json");
        let disk = FakeDisk::with(true, &["a", "b"]);
        let kept = std::sync::Mutex::new(Vec::new());
        let out = storage_preview_live(
            &disk,
            &cache,
            || {
                // `storage::inventory` writes its cache after it listed the disk.
                assert!(cache.exists(), "the index was loaded before the disk was listed");
                Ok(crate::sandbox::resources::Index::new())
            },
            &kept,
        );
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["preview"]["items"].as_array().map(Vec::len), Some(2), "{out}");
        assert_eq!(kept.lock().unwrap().len(), 1);
        let failed = storage_preview_live(&disk, &cache, || Err("index unreadable".into()), &kept);
        assert_eq!(failed["error"], "index unreadable", "{failed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_caller_cannot_apply_a_cleanup() {
        let out = local_only(false, "free storage", || panic!("an agent freed storage"));
        assert_eq!(out["code"], "forbidden", "{out}");
        assert!(body_of("storage_live").contains("local_only(true, \"free storage\", || match load() {"), "apply is gated");
        // storage.rs refuses anyone but the person too.
        let disk = FakeDisk::with(true, &["a"]);
        let index = crate::sandbox::resources::Index::new();
        let preview = storage::preview_cleanup(&disk, &index, &Default::default()).unwrap();
        assert!(storage::apply_cleanup(storage::Actor::Agent, &preview.id, &disk, &index, &Default::default()).is_err());
        assert!(disk.removed.lock().unwrap().is_empty());
        for name in ["sandbox_storage_preview", "sandbox_storage_apply"] {
            assert!(SERVED.contains(&name) && !UNSERVED.iter().any(|(n, _)| *n == name), "{name}");
        }
    }

    #[test]
    fn a_slow_storage_measurement_never_holds_the_call() {
        use std::time::{Duration, Instant};
        let measured = Measured::new();
        let slow = |n: i64| move || {
            std::thread::sleep(Duration::from_millis(400));
            json!({"ok": true, "n": n})
        };
        // The first call can't wait out the measurement: it answers within its limit, empty.
        let started = Instant::now();
        assert_eq!(measured.answer(Duration::from_millis(50), slow(1)), None);
        assert!(started.elapsed() < Duration::from_millis(300), "{:?}", started.elapsed());
        // A call while it still runs starts no second one and answers at once.
        assert_eq!(measured.answer(Duration::from_millis(10), slow(99)), None);
        std::thread::sleep(Duration::from_millis(500));
        // The ended one is kept; a new one starts and this call answers from what it had.
        assert_eq!(measured.answer(Duration::from_millis(10), slow(2)), None);
        assert_eq!(measured.last(), Some(json!({"ok": true, "n": 1})), "the second call started no measurement");
        // A quick measurement answers fresh.
        let quick = Measured::new();
        assert_eq!(quick.answer(Duration::from_secs(5), || json!({"ok": true, "n": 3})), Some(json!({"ok": true, "n": 3})));
        assert_eq!(quick.last(), Some(json!({"ok": true, "n": 3})));
    }

    #[test]
    fn a_stale_cleanup_preview_is_offered_only_while_apply_takes_it() {
        let kept = std::sync::Mutex::new(vec![("p1".to_string(), vec!["a".to_string()])]);
        let last = json!({"ok": true, "preview": {"preview_id": "p1", "items": [{"id": "a"}], "stale": false}, "reclaimable_mb": 5});
        let out = last_preview(Some(last.clone()), &kept);
        assert_eq!((&out["preview"]["preview_id"], &out["preview"]["stale"], &out["stale"]), (&json!("p1"), &json!(true), &json!(true)));
        assert_eq!(out["preview"]["items"], json!([{"id": "a"}]));
        // Applied (or expired): its id can't be applied, so it is never shown again.
        kept.lock().unwrap().clear();
        let out = last_preview(Some(last), &kept);
        assert_eq!((&out["ok"], &out["preview"]["preview_id"], &out["preview"]["items"], &out["measuring"]), (&json!(true), &json!(""), &json!([]), &json!(true)));
        assert_eq!(last_preview(None, &kept)["preview"]["stale"], true);
        assert_eq!(stale(json!({"ok": true}))["stale"], true);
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

    fn vm_facts(running: bool, volumes: &[&str]) -> crate::cli::VmFacts {
        named_vm_facts("ducky-0123456789ab", running, volumes)
    }

    /// A test removal never touches this PC's volume index.
    fn no_forget(_: &crate::cli::VmFacts, _: &crate::sandbox::vm::uninstall::Removed) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn named_vm_facts(machine: &str, running: bool, volumes: &[&str]) -> crate::cli::VmFacts {
        let dir = std::env::temp_dir().join("ducky-panel-vm-remove");
        crate::cli::VmFacts {
            os: crate::sandbox::vm::uninstall::Os::Windows,
            tools_root: dir.join("tools"),
            podman: Some(dir.join("podman.exe")),
            app_data: dir.join("data"),
            lima_home: dir.join("lima"),
            machine: Ok(Some(crate::cli::VmState { name: machine.into(), running, containers: 0, volumes: volumes.iter().map(|v| v.to_string()).collect(), no_disk: false, noted: false })),
            k8s_machine: Ok(None),
            backups: Vec::new(),
        }
    }

    #[tokio::test]
    async fn an_agent_or_remote_caller_cannot_allow_apparmor() {
        let out = apparmor_answer(false, || panic!("the admin call ran for an agent"));
        assert_eq!(out["code"], "forbidden", "{out}");
        assert_eq!(out["ok"], false);
        let out = call_in(&Services::builtin(), api(), "walls_allow_apparmor", Fields::new(), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden", "{out}");
        assert!(methods()["walls_allow_apparmor"].reach == Reach::ThisPc);
        assert_eq!(apparmor_answer(true, || Ok("installed".into())), json!({"ok": true, "message": "installed"}));
        assert_eq!(apparmor_answer(true, || Err("dismissed".into())), json!({"ok": false, "error": "dismissed"}));
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn allowing_apparmor_off_linux_is_the_linux_only_error() {
        let out = call_in(&Services::builtin(), api(), "walls_allow_apparmor", Fields::new(), Caller::Local).await;
        assert_eq!(out["ok"], false, "{out}");
        assert!(out["error"].as_str().is_some_and(|e| e.contains("Linux only")), "{out}");
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_set_the_os() {
        let out = call(api(), "sandbox_os_set", fields(&[("os", json!("ubuntu")), ("chat_id", json!("c1"))]), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden", "{out}");
        assert!(methods()["sandbox_os_set"].reach == Reach::ThisPc);
    }

    #[test]
    fn the_os_choice_round_trips_through_the_panel() {
        let saved = std::cell::RefCell::new(HashMap::<String, String>::new());
        let set = |os: &str| {
            os_set_answer(&fields(&[("os", json!(os)), ("chat_id", json!("c1"))]), |chat, id| {
                saved.borrow_mut().insert(chat.into(), id.into());
                Ok(())
            })
        };
        assert_eq!(set("ubuntu"), json!({"ok": true, "os": "ubuntu"}));
        let got = os_get_answer(saved.borrow()["c1"].clone(), false);
        assert_eq!(got["os"], "ubuntu");
        assert_eq!(set(""), json!({"ok": true, "os": ""}));
        assert_eq!(saved.borrow()["c1"], "");
        let no_chat = os_set_answer(&fields(&[("os", json!("ubuntu"))]), |_, _| panic!("saved without a chat"));
        assert_eq!(no_chat["code"], "invalid");
    }

    #[tokio::test]
    async fn the_kube_overview_is_served_and_a_chat_without_a_cluster_gets_an_empty_one() {
        assert!(SERVED.contains(&"sandbox_kube_overview") && !UNSERVED.iter().any(|(n, _)| *n == "sandbox_kube_overview"));
        assert_eq!(find("sandbox_kube_overview").map(|m| m.access), Some(Access::Read));
        let none = call(api(), "sandbox_kube_overview", Fields::new(), Caller::Local).await;
        assert_eq!(none["code"], "invalid", "no chat: {none}");
        let out = call(api(), "sandbox_kube_overview", fields(&[("chat_id", json!("panel-kube-overview-chat"))]), Caller::Local).await;
        assert_eq!((&out["ok"], &out["workloads"]), (&json!(true), &json!([])), "{out}");
        let want = if crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster).is_some() { "unsupported" } else { "none" };
        assert_eq!(out["state"], want, "{out}");
    }

    #[tokio::test]
    async fn only_the_box_os_is_left_out_and_stacks_and_the_cluster_reach_their_handlers() {
        use crate::sandbox::vm::{NO_BOX_OS, SAVED_BOX_OS};
        // Stacks and the cluster are in this version: nothing refuses them before their handler.
        for name in ["sandbox_compose_preview", "sandbox_compose_apply", "sandbox_kube_action"] {
            assert_eq!(later_method(name), None, "{name}");
            let out = call(api(), name, fields(&[("chat_id", json!("c1")), ("action", json!("start"))]), Caller::Local).await;
            assert!(!out["error"].as_str().unwrap_or_default().contains("not in this version"), "{name}: {out}");
        }
        for name in ["sandbox_image_preview", "sandbox_build_start", "sandbox_vm_start", "sandbox_os_set", "sandbox_container_create"] {
            assert_eq!(later_method(name), None, "{name}");
        }
        // The OS choice: nothing offered; a Linux box is refused where it is saved, back to this PC is not.
        let none = os_get_now(os_get_answer(String::new(), true));
        assert_eq!((&none["choices"], &none["note"]), (&json!([]), &json!(NO_BOX_OS)));
        // The tab's map of what it shows a sentence for: the OS choice alone.
        assert_eq!(none["not_in_this_version"], json!({"os": NO_BOX_OS}));
        assert_eq!(os_get_now(os_get_answer("ubuntu".into(), true))["note"], SAVED_BOX_OS);
        let set = os_set_answer(&fields(&[("os", json!("ubuntu")), ("chat_id", json!("panel-later-chat"))]), level::choose_os);
        assert_eq!((&set["ok"], &set["error"]), (&json!(false), &json!(NO_BOX_OS)));
        assert_eq!(os_set_answer(&fields(&[("os", json!("")), ("chat_id", json!("panel-later-chat"))]), level::choose_os)["ok"], true);
    }

    #[test]
    fn an_unknown_os_is_refused_with_the_choices() {
        let out = os_set_answer(&fields(&[("os", json!("windows95")), ("chat_id", json!("c1"))]), |_, _| panic!("saved an unknown OS"));
        assert_eq!(out["code"], "invalid");
        let error = out["error"].as_str().unwrap_or_default();
        for os in crate::sandbox::vm::image::BOX_OSES {
            assert!(error.contains(os.id), "{error} doesn't name {}", os.id);
        }
    }

    #[test]
    fn get_lists_the_box_oses() {
        let out = os_get_answer(String::new(), true);
        assert_eq!(out["os"], "");
        assert_eq!(out["vm_ready"], true);
        assert!(["windows", "macos", "linux"].contains(&out["pc"].as_str().unwrap_or_default()));
        let ids: Vec<&str> = out["choices"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
        let want: Vec<&str> = crate::sandbox::vm::image::BOX_OSES.iter().map(|o| o.id).collect();
        assert_eq!(ids, want);
        assert!(out["choices"][0]["label"].is_string());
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
    fn removal_with_kept_volumes_needs_the_confirmation() {
        let out = vm_remove_answer(&vm_facts(true, &["shop_db"]), |_, _, _| panic!("nothing runs while data would be lost"), |_| panic!("no folder is deleted"), no_forget);
        assert_eq!(out["code"], "conflict", "{out}");
        assert_eq!(out["error"], "1 volume with data would be lost: shop_db");
        assert_eq!(out["would_lose"], json!(["shop_db"]));
        // A stopped machine's data counts as unrecovered too: it isn't started to check.
        let stopped = vm_remove_answer(&vm_facts(false, &[]), |_, _, _| panic!("nothing runs"), |_| panic!("nothing deleted"), no_forget);
        assert_eq!(stopped["code"], "conflict", "{stopped}");
        // No data and nothing running: the removal's own steps run.
        let mut ran = 0;
        let out = vm_remove_answer(&vm_facts(true, &[]), |_, _, _| {
            ran += 1;
            Ok(())
        }, |_| Ok(()), |_, removed| {
            assert!(removed.ok(), "forgotten only after the removal: {removed:?}");
            Ok(Vec::new())
        });
        assert!(ran > 0 && out["ok"] == true, "{out}");
        // A machine whose name isn't one Ducky makes is never removed, with or without data.
        for volumes in [&[][..], &["shop_db"][..]] {
            let out = vm_remove_answer(&named_vm_facts("ducky-1", true, volumes), |_, _, _| panic!("not Ducky's machine"), |_| panic!("nothing deleted"), no_forget);
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("conflict")), "{out}");
        }
        let out = vm_remove_answer(&named_vm_facts("ducky-1", true, &[]), |_, _, _| panic!("not Ducky's machine"), |_| panic!("nothing deleted"), no_forget);
        assert_eq!(out["error"], "ducky-1 is not Ducky's machine");
    }

    #[tokio::test]
    async fn an_agent_or_remote_caller_cannot_remove_the_vm() {
        let out = local_only(false, "remove the sandbox VM", || panic!("the removal ran for an agent"));
        assert_eq!(out["code"], "forbidden", "{out}");
        assert!(out["error"].as_str().is_some_and(|e| e.contains("remove the sandbox VM") && e.ends_with("nothing ran.")), "{out}");
        let out = call_in(&Services::builtin(), api(), "sandbox_vm_remove", Fields::new(), Caller::Remote).await;
        assert_eq!(out["code"], "forbidden", "{out}");
        // A local click reaches the removal with the facts the CLI reads; its refusals pass through.
        let arm = body_of("builtin");
        assert!(arm.contains("local_only(true, \"remove the sandbox VM\", || vm_remove_answer(&crate::cli::read_vm_facts(),"), "the arm is gated and reads the CLI's facts");
        let stayed = local_only(true, "remove the sandbox VM", || vm_remove_answer(&vm_facts(true, &["shop_db"]), |_, _, _| panic!("nothing runs"), |_| panic!("nothing deleted"), no_forget));
        assert_eq!(stayed["error"], "1 volume with data would be lost: shop_db", "{stayed}");
        assert!(SERVED.contains(&"sandbox_vm_remove") && !UNSERVED.iter().any(|(name, _)| *name == "sandbox_vm_remove"));
    }

    #[tokio::test]
    async fn past_checks_are_served_from_the_job_list() {
        assert_eq!(checks_from(&[]), json!({"ok": true, "checks": []}));
        let out = builtin(api(), "sandbox_checks", Fields::new()).await;
        assert_eq!(out["ok"], true, "{out}");
        assert!(out["checks"].is_array(), "{out}");
        let arm = body_of("builtin");
        let arm = &arm[arm.find("\"sandbox_checks\" =>").expect("the arm")..];
        let arm = &arm[..arm.find("\"sandbox_vm_remove\"").expect("the next arm")];
        assert!(arm.contains("check::recent()") && arm.contains("results.reverse()"), "newest-first ids are handed over oldest first");
        assert!(!arm.contains("sandbox_check("), "listing starts no check");
    }

    #[test]
    fn update_wsl_restarts_duckys_machine_onto_the_new_wsl() {
        let arm = body_of("builtin");
        let arm = &arm[arm.find("\"walls_update_wsl\" | \"wsl_open_settings\" =>").expect("the arm")..];
        let arm = &arm[..arm.find("\"walls_allow_apparmor\"").expect("the next arm")];
        assert!(arm.contains("vm::windows::update_wsl(&click)"), "{arm}");
        assert!(!arm.contains(" wsl::update_wsl("), "the bare update leaves the machine on the old WSL");
    }

    #[test]
    fn recovery_state_never_wakes_the_vm() {
        use crate::sandbox::vm;
        // The arm exists and reads through `vm::orphans`, which only asks a machine that is already up.
        assert!(body_of("builtin").contains("\"sandbox_recovery\" => tokio::task::spawn_blocking(|| recovery_answer(&crate::sandbox::vm::orphans()))"));
        for name in ["sandbox_recovery", "sandbox_recover"] {
            assert!(SERVED.contains(&name) && !UNSERVED.iter().any(|(n, _)| *n == name), "{name}");
        }
        // Engine off: the empty state, and no start was asked for.
        let engine = vm::FakeEngine::sleeping();
        let out = recovery_answer(&vm::orphans_with(Some(&engine as &dyn vm::Engine), &vm::RecoveryBook::default(), 100, 200));
        assert_eq!(engine.starts(), 0, "the read woke the VM");
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["recovery"]["needed"], false, "{out}");
        assert_eq!(out["recovery"]["orphans"], json!([]));
        assert_eq!(out["recovery"]["actions"], json!([]));
        assert_eq!(out["engine"], "stopped");
        assert!(out["note"].is_string() && out["generation"] == 0, "{out}");
        // No engine on this PC: the same empty state.
        let none = recovery_answer(&vm::orphans_with(None, &vm::RecoveryBook::default(), 100, 200));
        assert_eq!(none["recovery"]["needed"], false, "{none}");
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

    #[test]
    fn a_recover_click_is_checked_against_the_rows_generation() {
        use crate::sandbox::vm;
        let agent = local_only(false, "recover rows", || panic!("an agent recovered rows"));
        assert_eq!(agent["code"], "forbidden", "{agent}");
        let arm = body_of("builtin");
        assert!(arm.contains("local_only(true, \"recover rows\", || {"), "the click is gated");
        assert!(arm.contains("recover_answer(&args, rows_generation(inv.as_deref()), |action| vm::recover(action, vm::orphans().generation))"), "the book's own counter, never the tab's number");
        let click = |action: &str, generation: u64| fields(&[("action", json!(action)), ("generation", json!(generation))]);
        // The rows list is at 7; the recovery book is at its own 0.
        let book = vm::RecoveryBook::default();
        let recover = |action: &str| vm::recover_with(None, &book, &|_| true, action, 0, 300);
        let out = recover_answer(&click("forget", 7), 7, recover);
        assert_eq!(out["ok"], true, "a current rows generation is not refused as stale: {out}");
        assert_eq!(out["job"]["action"], "recover");
        assert_eq!(out["job"]["state"], "done");
        let old = recover_answer(&click("forget", 6), 7, |_| panic!("an old rows list recovered rows"));
        assert_eq!(old["code"], "stale_generation", "{old}");
        assert_eq!(old, stale_rows(), "the refusal sandbox_action gives");
        let unknown = recover_answer(&click("wipe", 7), 7, |_| panic!("an unknown action ran"));
        assert_eq!(unknown["code"], "invalid", "{unknown}");
        assert!(unknown["error"].as_str().is_some_and(|e| e.contains("'wipe' is not a recovery action")), "{unknown}");
        // vm.rs's own refusal passes through unchanged.
        let off = recover_answer(&click("stop_all", 7), 7, recover);
        assert_eq!(off["code"], "conflict", "{off}");
        assert_eq!(off["error"], "Ducky's Linux VM isn't running, so nothing in it is running either; nothing changed.");
    }

    #[test]
    fn past_checks_are_newest_first() {
        let old = json!({"id": "check-1", "done": true, "lines": [{"id": "walls", "ok": false, "text": "walls missing", "fix": "install them"}]});
        let new = json!({"id": "check-2", "done": true, "lines": [{"id": "walls", "ok": true, "text": "walls hold", "fix": ""}]});
        let out = checks_from(&[old, new]);
        assert_eq!(out["checks"][0]["check"], "check-2", "{out}");
        assert_eq!(out["checks"][0]["status"], "pass");
        assert_eq!(out["checks"][1]["status"], "fail");
        assert_eq!(out["checks"][1]["fix"], "install them");
    }

    #[test]
    fn a_row_says_its_chats_title_and_a_sandbox_its_size() {
        use crate::sandbox::rows;
        let native = rows::native_snapshots(vec![rows::sandbox_row("chat-a", "native"), rows::sandbox_row("chat-b", "off"), rows::app_row("chat-a", "vite", 7, 120.0, "native")]);
        let mut out = rows::rows_with(None, native, "", 100, "");
        assert_eq!(row_chats(&out), ["chat-a", "chat-b"], "one title read per chat");
        let titles = std::collections::HashMap::from([("chat-a".to_string(), "Build shop API".to_string()), ("chat-b".to_string(), String::new())]);
        name_rows(&mut out, &titles, &|chat| (chat == "chat-a").then_some(5 * 1024 * 1024));
        let row = |id: &str| out["items"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
        let shop = row("sandbox:chat-a");
        assert_eq!((&shop["name"], &shop["chat_title"], &shop["disk_mb"]), (&json!("Build shop API"), &json!("Build shop API"), &json!(5.0)));
        let untitled = row("sandbox:chat-b");
        assert!(untitled.get("chat_title").is_none() && untitled.get("disk_mb").is_none(), "nothing made up: {untitled}");
        let app = row("app:chat-a/vite");
        assert_eq!((&app["name"], &app["chat_title"]), (&json!("vite"), &json!("Build shop API")), "an app keeps its own name");
    }

    #[test]
    fn a_diagnostic_preview_writes_no_file() {
        use crate::sandbox::events::{Draft, Kind, Store};
        let store = Store::default();
        store.append("chat-a", "shop", Draft { service: "web".into(), kind: Kind::Lifecycle, action: "start".into(), ..Default::default() });
        let mut row = container("web", "chat-a", "running");
        row.detail = json!({"project": "shop"}).to_string();
        let out = diagnostic_answer(&store, &[row], "");
        assert!(out["text"].as_str().unwrap_or_default().contains("web"), "{out}");
        assert_eq!(out["versions"]["ducky"], env!("CARGO_PKG_VERSION"));
        let body = body_of("diagnostic_answer");
        for writer in ["fs::write", "File::create", "create_dir", "upload"] {
            assert!(!body.contains(writer), "the preview writes nothing ({writer})");
        }
    }

    #[test]
    fn a_row_preview_never_wakes_the_vm() {
        let mut web = container("web", "chat-a", "running");
        web.detail = json!({"image": "nginx:1", "ports": [8080]}).to_string();
        let out = row_preview_answer(&[web], "web");
        assert_eq!(out["preview"], json!({"row_id": "web", "url": "http://127.0.0.1:8080/", "picture": null}), "{out}");
        assert_eq!(row_preview_answer(&[], "web")["code"], "not_found");
        let body = body_of("row_preview_answer");
        assert!(!body.contains("vm::") && !body.contains("podman"), "no engine call");
    }

    #[test]
    fn a_running_containers_processes_are_listed() {
        let rows = [container("web", "chat-a", "running")];
        let page = processes_answer(&rows, false, "chat-a", "web", "", |name| top_reply(Ok(format!("PID COMMAND\n7 {name}\n").into_bytes())));
        assert_eq!(page["items"], json!([{"pid": 7, "name": "ducky-web"}]), "{page}");
        let source = include_str!("panel.rs");
        assert!(source.contains(&["podman_quiet_output(&[\"top\", container, \"pid\", \"comm\"]"].concat()), "production reads podman top");
    }

    #[test]
    fn processes_of_a_sleeping_machine_answer_empty() {
        let rows = [container("web", "chat-a", "running")];
        let page = processes_answer(&rows, false, "chat-a", "web", "", |_| top_reply(Err("Ducky's VM is asleep.".into())));
        assert_eq!((page["ok"].clone(), page["items"].clone()), (json!(true), json!([])), "{page}");
        assert_eq!(page["reason"], "Ducky's VM is asleep.");
    }

    #[test]
    fn a_clear_runs_for_the_rows_owner_only() {
        let mut shop = container("shop", "chat-1", "running");
        shop.kind = "project".into();
        shop.detail = json!({"project": "shop"}).to_string();
        let rows = [shop, container("blog", "chat-2", "running")];
        let ids = ["shop".to_string()];
        let mut ran = Vec::new();
        let out = clear_rows(&rows, "", &ids, Some(3), 3, |chat, project| {
            ran.push((chat.to_string(), project.to_string()));
            json!({"ok": true})
        });
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(ran, [("chat-1".to_string(), "shop".to_string())], "only the row's owner is cleared");
        let foreign = clear_rows(&rows, "chat-2", &ids, Some(3), 3, |_, _| panic!("another chat's project is never cleared"));
        assert_eq!(foreign["code"], "forbidden", "{foreign}");
        let stale = clear_rows(&rows, "", &ids, Some(2), 3, |_, _| panic!("a stale click clears nothing"));
        assert_eq!(stale["code"], "stale_generation", "{stale}");
    }

    #[test]
    fn a_clear_keeps_named_volumes() {
        use crate::sandbox::volumes::{Kind, State};
        let dir = scratch("clear");
        let stacks = crate::sandbox::vm::stacks::Stacks::open(dir.join("state")).unwrap();
        let volumes = Volumes::in_memory();
        volumes.declare("chat-a", "shop", Kind::Volume, &json!({"orders": null}), 1).unwrap();
        let row = Row { id: "shop".into(), kind: "project".into(), name: "shop".into(), owner_chat: "chat-a".into(), state: "running".into(), detail: "{}".into() };
        let out = clear_rows(&[row], "", &["shop".to_string()], Some(2), 2, |chat, _| crate::sandbox::vm::stacks::clear(chat, &stacks, &volumes, &NoCompose, 3));
        let out = &out["cleared"][0]["result"];
        assert!(out.get("volumes").is_some_and(|v| v.get("error").is_none()), "{out}");
        let kept = volumes.list("chat-a");
        assert_eq!(kept.len(), 1, "the named volume is kept");
        assert_eq!(kept[0].state, State::Retained);
        let _ = std::fs::remove_dir_all(&dir);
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

    // ── the Projects page ──

    fn roomy() -> compose_preview::Facts {
        compose_preview::Facts { arch: "amd64".into(), free_disk_mb: u64::MAX, free_memory_mb: u64::MAX, free_cpus: f64::MAX, ..Default::default() }
    }

    #[test]
    fn a_preview_then_apply_starts_only_changed_services() {
        let root = scratch("compose");
        let dir = scratch("compose-revisions");
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("work").join("compose.yaml"), "services:\n  web:\n    image: nginx:1.27\n  db:\n    image: postgres:16\n").unwrap();
        let resolved = json!({"name": "work", "services": {"web": {"image": "nginx:1.27"}, "db": {"image": "postgres:16"}}}).to_string();
        let inputs = json!({"files": ["work/compose.yaml"], "profiles": []});
        let store = KeptStore::default();
        // Nothing running: learn db's planned hash (not in the answer), then preview again with db running as planned.
        let model: Value = serde_json::from_str(&resolved).unwrap();
        let files = [root.join("work").join("compose.yaml")];
        let req = compose_preview::Request { owner: "chat-a", root: &root, files: &files, profiles: &[], env: &[], resolved: &model, joined: &[] };
        let first = compose_preview::preview(&req, &roomy(), &scratch("compose-first"), 100);
        let db = first.services.iter().find(|s| s.name == "db").unwrap_or_else(|| panic!("{first:?}"));
        let running = compose_preview::Facts {
            current: [("db".to_string(), compose_preview::Running { hash: db.hash.clone(), image_id: db.image_id.clone(), ports: vec![] })].into(),
            ..roomy()
        };
        let out = preview_with("chat-a", &root, &inputs, &dir, &store, 100, |_, _| Ok(resolved.clone()), |_| running.clone());
        let token = out["token"].as_str().unwrap_or_else(|| panic!("{out}")).to_string();
        let mut submitted = Vec::new();
        let applied = apply_with(&fields(&[("token", json!(token))]), &dir, &store, 101, |_| running.clone(), |_, _| Ok(Generation(0)), |change| {
            submitted.push((change.verb.word(), change.resource.clone(), matches!(change.input, Input::Compose { .. })));
            Ok(json!({"job": change.resource}))
        });
        assert_eq!(applied["ok"], true, "{applied}");
        assert_eq!(submitted, [("up", "web".to_string(), true)], "only the changed service starts");
        let again = apply_with(&fields(&[("token", json!(token))]), &dir, &store, 102, |_| running.clone(), |_, _| Ok(Generation(0)), |_| panic!("a used token starts nothing"));
        assert_eq!((again["stale"].clone(), again["fix"].clone()), (json!(true), json!("Preview again.")), "{again}");
        // The production apply takes the one checked path.
        assert!(include_str!("panel.rs").contains(&["|change| project_services::submit(project_services::operations(), ", "project_services::checks(), change)"].concat()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The field names of `interface <name> { … }` in ComposeProject.tsx.
    fn page_fields(name: &str) -> Vec<String> {
        let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/frontend/ui_web/web/src/views/sandbox/ComposeProject.tsx")).expect("ComposeProject.tsx");
        let start = source.find(&format!("export interface {name} {{")).unwrap_or_else(|| panic!("no interface {name}"));
        let body = &source[start..start + source[start..].find("\n}").unwrap()];
        body.lines()
            .skip(1)
            .map(str::trim)
            .filter(|l| !l.starts_with("/*") && !l.starts_with("*") && !l.starts_with("//"))
            .filter_map(|l| l.split(':').next())
            .map(|f| f.trim_end_matches('?').trim().to_string())
            .filter(|f| !f.is_empty())
            .collect()
    }

    #[test]
    fn the_preview_answer_has_the_pages_field_names() {
        use compose_preview::{Preview, Problem, ServicePlan};
        let plan = |name: &str, action: &'static str| ServicePlan { name: name.into(), action, mounts: vec!["data".into()], networks: vec![], depends_on: vec!["db".into()], image: Some(format!("shop/{name}:2")), hash: String::new(), image_id: None };
        let preview = Preview {
            id: Some("p1".into()),
            owner: "chat-a".into(),
            project: "shop".into(),
            expires_at: 9,
            ok: true,
            problems: vec![
                Problem { kind: "port", service: Some("web".into()), file: None, field: None, message: "8080 is taken".into(), line: None },
                Problem { kind: "invalid", service: Some("web".into()), file: Some("compose.yaml".into()), field: Some("image".into()), message: "no image and no build".into(), line: Some(7) },
            ],
            pending: vec![],
            services: vec![plan("web", "replace"), plan("old", "stop")],
            outage: vec![],
            volumes: vec!["retain data".into()],
            ports: vec!["127.0.0.1:8080 -> web:80".into()],
        };
        let out = page_preview(&preview);
        for field in page_fields("ComposePreview") {
            assert!(out.get(&field).is_some(), "ComposePreview.{field} missing: {out}");
        }
        for field in page_fields("ServicePreview") {
            assert!(out["services"][0].get(&field).is_some(), "ServicePreview.{field} missing: {out}");
        }
        assert_eq!(out["token"], "p1");
        assert_eq!(out["services"][0]["change"], "replace", "the page reads change, not action");
        assert_eq!(out["services"][0]["image"], json!({"to": "shop/web:2"}), "the image the service will run");
        assert_eq!(out["services"][1]["change"], "remove");
        assert_eq!(out["services"][0]["exposure"], json!(["127.0.0.1:8080 -> web:80"]));
        assert_eq!(out["services"][0]["retainedData"], json!(["data"]));
        assert_eq!(out["conflicts"], json!(["8080 is taken"]));
        assert_eq!((out["errors"][0]["file"].as_str(), out["errors"][0]["line"].as_u64()), (Some("compose.yaml"), Some(7)), "the problem's own line: {out}");
        assert!(out.get("action").is_none() && out["services"][0].get("action").is_none());
    }

    #[test]
    fn an_apply_failure_has_the_pages_shape() {
        let dir = scratch("compose-failure");
        let store = KeptStore::default();
        keep(&store, "t1", Kept { chat: "chat-a".into(), project: "shop".into(), root: dir.clone(), files: vec![dir.join("compose.yaml")], profiles: vec![], changed: vec![("web".into(), "create")], expires: 50 }, 1);
        // An unknown revision: confirm refuses, so the stale shape.
        let stale = apply_with(&fields(&[("token", json!("t1"))]), &dir, &store, 2, |_| roomy(), |_, _| Ok(Generation(0)), |_| panic!("nothing starts"));
        assert_eq!((stale["ok"].clone(), stale["stale"].clone()), (json!(false), json!(true)), "{stale}");
        // A failed submit: `{ok:false, stale:false, failure: ApplyFailure}` with every page field.
        let source = include_str!("panel.rs");
        let failure_line = source.lines().find(|l| l.contains(&["\"failure\": {\"service\""].concat()) && !l.contains("concat")).expect("the failure answer");
        for field in page_fields("ApplyFailure") {
            assert!(failure_line.contains(&format!("\"{field}\"")), "ApplyFailure.{field} missing: {failure_line}");
        }
        assert!(failure_line.contains("\"stale\": false"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_apply_with_an_unknown_token_is_stale() {
        let dir = scratch("compose-stale");
        let store = KeptStore::default();
        let old = Kept { chat: "chat-a".into(), project: "shop".into(), root: dir.clone(), files: vec![dir.join("compose.yaml")], profiles: vec![], changed: vec![("web".into(), "create")], expires: 5 };
        keep(&store, "old", old, 1);
        for token in ["unknown", "", "old"] {
            let out = apply_with(&fields(&[("token", json!(token))]), &dir, &store, 10, |_| roomy(), |_, _| Ok(Generation(0)), |_| panic!("a stale preview starts nothing"));
            assert_eq!(out["stale"], true, "{token}: {out}");
            assert_eq!(out["fix"], "Preview again.");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_preview_of_another_chats_file_is_refused() {
        let base = scratch("compose-chats");
        let (mine, theirs) = (base.join("chat-a"), base.join("chat-b"));
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("compose.yaml"), "services: {}\n").unwrap();
        let store = KeptStore::default();
        for file in [theirs.join("compose.yaml").to_string_lossy().into_owned(), "../chat-b/compose.yaml".to_string()] {
            let out = preview_with("chat-a", &mine, &json!({"files": [file]}), &base, &store, 1, |_, _| panic!("compose never reads another chat's file"), |_| panic!("no facts for a refused file"));
            assert_eq!(out["code"], "forbidden", "{file}: {out}");
        }
        assert!(store.lock().unwrap().is_empty(), "nothing is kept");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_files_own_name_is_its_project_else_its_folder() {
        let root = scratch("compose-name");
        let folder = root.join("work").join("page");
        std::fs::create_dir_all(&folder).unwrap();
        for (text, want) in [("name: page-7\nservices: {}\n", "page-7"), ("services: {}\n", "page")] {
            std::fs::write(folder.join("compose.yaml"), text).unwrap();
            let mut asked = String::new();
            preview_with("chat-a", &root, &json!({"files": ["work/page/compose.yaml"]}), &root, &KeptStore::default(), 1, |_, project| {
                asked = project.to_string();
                Err("stop here".into())
            }, |_| panic!("no facts after a failed resolve"));
            assert_eq!(asked, want, "{text}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_service_list_comes_from_the_cache() {
        use crate::sandbox::resource_control::Service as Cached;
        let list = vec![
            Cached { owner: "chat-a".into(), project: "shop".into(), service: "web".into(), running: true, healthy: Some(true), image: "sha256:1".into(), ..Default::default() },
            Cached { owner: "chat-a".into(), project: "shop".into(), service: "db".into(), ..Default::default() },
            Cached { owner: "chat-b".into(), project: "blog".into(), service: "api".into(), running: true, ..Default::default() },
        ];
        let out = services_answer(list.clone(), "chat-a");
        let names: Vec<&str> = out["services"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
        assert_eq!(names, ["web", "db"], "{out}");
        assert_eq!(out["services"][0]["status"], "ready");
        assert_eq!(out["services"][1]["status"], "stopped");
        assert_eq!(out["services"][0]["imageId"], "sha256:1");
        assert_eq!(services_answer(list, "")["services"].as_array().unwrap().len(), 3);
        // The served method reads `inventory::services()`, the cache only.
        assert!(body_of("builtin").contains("services_answer(inventory::services(),"));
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

    // ── the Volumes page ──

    /// The engine side of a delete: records each `volume rm`.
    #[derive(Default)]
    struct Removes(std::sync::Mutex<Vec<String>>);

    impl VolumeEngine for Removes {
        fn available(&self) -> bool {
            true
        }
        fn remove(&self, engine_name: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(engine_name.into());
            Ok(())
        }
    }

    /// `shop_db` for chat-a, `cache` for chat-b; answers chat-a's volume id.
    fn two_chats() -> (Volumes, String) {
        use crate::sandbox::volumes::Kind;
        let store = Volumes::in_memory();
        let id = store.declare("chat-a", "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap()["shop_db"].clone();
        store.declare("chat-b", "blog", Kind::Volume, &json!({"cache": null}), 1).unwrap();
        (store, id)
    }

    fn chat_a() -> Vec<String> {
        vec!["chat-a".to_string()]
    }

    fn remove_args(id: &str, identity: &str, generation: u64) -> Fields {
        fields(&[("volume_id", json!(id)), ("identity", json!(identity)), ("generation", json!(generation))])
    }

    #[test]
    fn the_volumes_page_lists_one_chats_volumes() {
        let (store, id) = two_chats();
        let page = volumes_page(&store, &chat_a(), true, 9);
        assert_eq!(page["ok"], true, "{page}");
        let vols = page["volumes"].as_array().unwrap();
        assert_eq!(vols.len(), 1, "only chat-a's: {page}");
        assert_eq!((vols[0]["id"].as_str(), vols[0]["name"].as_str(), vols[0]["identity"].as_str()), (Some(id.as_str()), Some("shop_db"), Some("shop_db")));
        assert_eq!(vols[0]["owner"]["conv_id"], "chat-a");
        assert_eq!(page["generation"], volumes_generation(&store.list("chat-a")));
        assert_eq!(page["online"], true);
    }

    #[test]
    fn a_remove_with_the_wrong_name_deletes_nothing() {
        let (store, id) = two_chats();
        let engine = Removes::default();
        let generation = volumes_generation(&store.list("chat-a"));
        let out = remove_volume(&store, &engine, &chat_a(), &remove_args(&id, "shop", generation), 5);
        assert_eq!(out["code"], "invalid", "{out}");
        assert_eq!(store.list("chat-a").len(), 1, "still there");
        assert!(engine.0.lock().unwrap().is_empty(), "no volume rm ran");
        let out = remove_volume(&store, &engine, &chat_a(), &remove_args(&id, "shop_db", generation), 5);
        assert_eq!(out["ok"], true, "{out}");
        assert!(store.list("chat-a").is_empty());
        assert_eq!(*engine.0.lock().unwrap(), vec![id]);
        assert_eq!(store.list("chat-b").len(), 1, "another chat's volume is untouched");
    }

    #[tokio::test]
    async fn a_remote_caller_cannot_remove_a_volume() {
        static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn spy(_: Arc<Api>, _: &'static str, _: Fields) -> Reply {
            RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { json!({"ok": true}) })
        }
        let mut services = Services::empty();
        services.set(Service::Storage, spy);
        services.set(Service::Backups, spy);
        for name in ["sandbox_volumes", "sandbox_volume_remove", "sandbox_delete_volumes", "sandbox_volume_cutover", "sandbox_volume_attach", "sandbox_volume_detach"] {
            let out = call_in(&services, api(), name, remove_args("ducky-vol-x", "shop_db", 0), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
        assert!(!RAN.load(std::sync::atomic::Ordering::SeqCst), "no handler ran for a remote caller");
    }

    #[test]
    fn an_old_pages_generation_never_comes_back() {
        let (store, _) = two_chats();
        let page = listed(&store, &store.chats());
        let old = volumes_generation(&page);
        assert!(old > 0 && old < 1 << 53, "{old}: a number the page's JavaScript reads exactly");
        assert_eq!(volumes_generation(&[]), 0);
        // One volume removed and another made with the same numbers: a sum came back to the
        // old page's number, so its stale confirmation was taken as current.
        let mut now = page.clone();
        now[0].engine = format!("{}-new", now[0].engine);
        assert_eq!(now.iter().map(|v| v.generation + v.revision).sum::<u64>(), page.iter().map(|v| v.generation + v.revision).sum::<u64>());
        assert_ne!(volumes_generation(&now), old);
        // Numbers moved between two volumes: also a change.
        let mut moved = page.clone();
        if moved.len() > 1 {
            moved[0].generation += 1;
            moved[1].generation -= 1;
            assert_ne!(volumes_generation(&moved), old);
        }
    }

    #[test]
    fn a_stale_generation_removes_nothing() {
        let (store, id) = two_chats();
        let engine = Removes::default();
        let stale = volumes_generation(&store.list("chat-a")) + 1;
        let out = remove_volume(&store, &engine, &chat_a(), &remove_args(&id, "shop_db", stale), 5);
        assert_eq!(out["code"], "stale_generation", "{out}");
        let rows = delete_row_volumes(&store, &engine, &chat_a(), &[("chat-a".into(), "shop".into())], Some(stale), 5);
        assert_eq!(rows["code"], "stale_generation", "{rows}");
        assert_eq!(store.list("chat-a").len(), 1);
        assert!(engine.0.lock().unwrap().is_empty());
    }

    #[test]
    fn an_engine_volume_with_no_record_is_listed_for_the_tab_only_and_removed_as_any() {
        let (store, _) = two_chats();
        let stray = "ducky-vol-ducky-fx-504624-0-d1e1650.shop.data";
        let engine = || crate::sandbox::volumes::engine_volumes(&json!([{"Name": stray, "Labels": null}]).to_string());
        // An agent of another chat: nothing adopted, nothing more listed.
        assert!(adopt_for_tab(&store, "chat-b", engine, 5).is_empty());
        assert_eq!(volumes_page(&store, &store.chats(), true, 5)["volumes"].as_array().unwrap().len(), 2);
        // The person's tab: listed, owner unknown, removed through the same name and generation.
        assert_eq!(adopt_for_tab(&store, "", engine, 5), [stray]);
        assert!(adopt_for_tab(&store, "", || Err("engine down".into()), 6).is_empty(), "an unread engine changes nothing");
        let chats = store.chats();
        let page = volumes_page(&store, &chats, true, 6);
        let row = page["volumes"].as_array().unwrap().iter().find(|v| v["id"] == stray).cloned().unwrap_or_else(|| panic!("not listed: {page}"));
        assert_eq!((row["owner"]["known"].as_bool(), row["owner"]["conv_id"].as_str(), row["identity"].as_str()), (Some(false), Some("ducky-fx-504624-0-d1e1650"), Some("data")));
        assert_eq!(volumes_page(&store, &chat_a(), true, 6)["volumes"].as_array().unwrap().len(), 1, "chat-a's own page doesn't gain it");
        let removes = Removes::default();
        let out = remove_volume(&store, &removes, &chats, &remove_args(stray, "data", page["generation"].as_u64().unwrap()), 7);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(*removes.0.lock().unwrap(), vec![stray.to_string()]);
    }

    /// An engine that answers nothing; [`Operations`] only needs one to exist.
    ///
    /// [`Operations`]: crate::sandbox::operations::Operations
    struct Idle;
    impl crate::sandbox::vm::Commands for Idle {}
    impl crate::sandbox::vm::Health for Idle {
        fn state(&self) -> crate::sandbox::vm::EngineState {
            crate::sandbox::vm::EngineState::Ready
        }
    }
    impl crate::sandbox::vm::Storage for Idle {}
    impl crate::sandbox::vm::Capacity for Idle {}
    impl crate::sandbox::vm::Services for Idle {}
    impl crate::sandbox::vm::Recovery for Idle {}
    impl crate::sandbox::vm::Installer for Idle {}

    /// The service is at generation 2 now.
    struct MovedOn;
    impl crate::sandbox::project_services::Checks for MovedOn {
        fn generation(&self, _owner: &crate::sandbox::vm::OwnerKey, _resource: &str) -> Result<crate::sandbox::vm::Generation, String> {
            Ok(crate::sandbox::vm::Generation(2))
        }
        fn grant(&self, _owner: &crate::sandbox::vm::OwnerKey, _grant: &str) -> bool {
            false
        }
        fn cluster(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn the_compose_pages_remove_deletes_that_services_row_of_its_own_chat() {
        let row = |id: &str, chat: &str, project: &str, service: &str| Row {
            id: id.into(),
            kind: "service".into(),
            name: format!("{project}-{service}-1"),
            owner_chat: chat.into(),
            state: "running".into(),
            detail: json!({"project": project, "service": service}).to_string(),
        };
        let rows = [row("w1", "chat-a", "ducky-aaaa-shop", "web"), row("d1", "chat-a", "ducky-aaaa-shop", "db"), row("x1", "chat-b", "ducky-bbbb-shop", "db")];
        let ask = |pairs: &[(&str, Value)]| service_row(&fields(pairs), &rows);
        assert_eq!(ask(&[("service", json!("db")), ("chat_id", json!("chat-a"))]), Ok("d1".to_string()));
        assert_eq!(ask(&[("service", json!("db")), ("conv_id", json!("chat-b"))]), Ok("x1".to_string()));
        assert_eq!(ask(&[("service", json!("ducky-aaaa-shop-web-1")), ("chat_id", json!("chat-a"))]), Ok("w1".to_string()), "by its container name too");
        assert_eq!(ask(&[("service", json!("web")), ("chat_id", json!("chat-b"))]).unwrap_err()["code"], "not_found", "never another chat's");
        assert_eq!(ask(&[("service", json!("db")), ("chat_id", json!("chat-a")), ("project", json!("other"))]).unwrap_err()["code"], "not_found");
        assert_eq!(ask(&[("service", json!("db"))]).unwrap_err()["code"], "invalid");
        // The same code as the row's Delete: `remove_container` (container gone, volume kept).
        let builtin = body_of("builtin");
        assert!(builtin.contains("click.insert(\"action\".into(), json!(\"delete\"));") && builtin.contains("row_action(\"sandbox_action\", click)"), "remove is the row's delete");
        assert!(include_str!("mod.rs").contains("actions::remove_container(&ctx, &click, &row.owner_chat, &row.name"));
    }

    #[test]
    fn a_stop_names_the_project_the_page_sent_and_matches_only_its_own_service() {
        use crate::sandbox::vm::stacks::project_name;
        // The panel route keeps the project (and request id, generation): it dropped them, so a
        // stop of main's db fell back to the ledger's first stack running db, the copy's.
        let sent = json!({"service": "db", "action": "stop", "project": "fx-main", "request_id": "r1", "generation": 3, "chat_id": "chat-a"});
        let kept = crate::api::router::named("sandbox_service_action", Some(&sent)).unwrap();
        assert_eq!((&kept["project"], &kept["request_id"], &kept["generation"]), (&json!("fx-main"), &json!("r1"), &json!(3)), "{kept:?}");
        // The stack name and its compose project name the same stack.
        let ask = |project: &str| service_change("sandbox_service_action", &fields(&[("service", json!("db")), ("action", json!("stop")), ("chat_id", json!("chat-a")), ("project", json!(project))])).unwrap();
        assert_eq!(ask("fx-main").owner.sandbox, "fx-main");
        assert_eq!(ask(&project_name("chat-a", "fx-main")).owner.sandbox, "fx-main");
        assert_eq!(ask("fx-copy").owner.sandbox, "fx-copy");
        // Two stacks of one chat run db: a stop matches only its own project's.
        let row = |chat: &str, stack: &str| Row {
            id: format!("{stack}-db"),
            kind: "service".into(),
            name: format!("{}-db-1", project_name(chat, stack)),
            owner_chat: chat.into(),
            state: "running".into(),
            detail: json!({"project": project_name(chat, stack), "service": "db"}).to_string(),
        };
        let rows = [row("chat-a", "fx-main"), row("chat-a", "fx-copy"), row("chat-b", "fx-gone")];
        assert!(service_missing(&ask("fx-main"), &rows).is_none());
        assert!(service_missing(&ask("fx-copy"), &rows).is_none());
        let gone = service_missing(&ask("fx-gone"), &rows).expect("another chat's db is not this chat's");
        assert_eq!(gone["code"], "not_found", "{gone}");
        assert!(gone["error"].as_str().unwrap().contains("'fx-gone'"), "{gone}");
        assert!(service_missing(&ask("fx-other"), &rows).is_some(), "a project with no db: refused, never \"succeeded\"");
        // The route checks stop and restart before submit, the cache first and then one relist.
        assert!(body_of("builtin").contains("service_present(change, &cached, ||") && body_of("builtin").contains("inv.refresh(\"service\")"));
        // A service the cached listing doesn't hold yet (just started): one relist finds it.
        let web = |chat: &str, stack: &str| Row {
            id: format!("{stack}-web"),
            kind: "service".into(),
            name: format!("{}-web-1", project_name(chat, stack)),
            owner_chat: chat.into(),
            state: "running".into(),
            detail: json!({"project": project_name(chat, stack), "service": "web"}).to_string(),
        };
        let stop_web = || service_change("sandbox_service_action", &fields(&[("service", json!("web")), ("action", json!("stop")), ("chat_id", json!("chat-a")), ("project", json!("fx-main"))])).unwrap();
        let stale = [row("chat-a", "fx-main")];
        assert!(service_present(stop_web(), &stale, || Some(vec![row("chat-a", "fx-main"), web("chat-a", "fx-main")])).is_ok(), "the relist holds web");
        assert!(service_present(stop_web(), &[web("chat-a", "fx-main")], || panic!("a hit never relists")).is_ok());
        let still = service_present(stop_web(), &stale, || Some(stale.to_vec())).unwrap_err();
        assert_eq!(still["code"], "not_found", "still missing after the relist: refused");
        assert_eq!(service_present(stop_web(), &stale, || None).unwrap_err()["code"], "not_found", "no listing: refused");
        assert!(service_present(stop_web(), &[web("chat-b", "fx-main")], || Some(vec![web("chat-b", "fx-main")])).is_err(), "another chat's web never counts");
    }

    #[test]
    fn a_service_click_answers_within_its_cap_with_the_running_job() {
        use std::time::{Duration, Instant};
        let args = fields(&[("service", json!("db")), ("action", json!("stop")), ("chat_id", json!("chat-a")), ("request_id", json!("r9"))]);
        let change = || service_change("sandbox_service_action", &args).expect("a change");
        // A stop past the cap: the click answers the job as it stands, still running.
        let asked = Instant::now();
        let slow = submit_within(Duration::from_millis(100), change(), |_| { std::thread::sleep(Duration::from_secs(2)); json!({"ok": true, "job": {"state": "succeeded"}}) }, |chat, request| {
            assert_eq!((chat, request), ("chat-a", "r9"), "the request's own job");
            vec![json!({"job": {"id": 7, "resource": "db", "state": "running"}, "fallback": null})]
        });
        assert!(asked.elapsed() < Duration::from_secs(1), "waited for the job");
        assert_eq!((&slow["ok"], &slow["running"], &slow["job"]["id"], &slow["job"]["state"]), (&json!(true), &json!(true), &json!(7), &json!("running")), "{slow}");
        // Before the job is listed: still ok, no job yet.
        let early = submit_within(Duration::from_millis(50), change(), |_| { std::thread::sleep(Duration::from_secs(1)); json!({}) }, |_, _| Vec::new());
        assert_eq!((&early["ok"], &early["job"]), (&json!(true), &Value::Null), "{early}");
        // Within the cap: the job's own answer.
        let fast = submit_within(Duration::from_secs(5), change(), |_| json!({"ok": true, "job": {"state": "succeeded"}}), |_, _| panic!("not asked"));
        assert_eq!(fast["job"]["state"], "succeeded");
    }

    #[test]
    fn the_compose_pages_stop_keeps_the_container() {
        use crate::sandbox::project_services::Verb;
        let args = fields(&[("service", json!("db")), ("action", json!("stop")), ("chat_id", json!("chat-a"))]);
        let change = service_change("sandbox_service_action", &args).expect("a change");
        // `stop` is the job word `project_services` runs as compose `stop` (its own test), never `rm`.
        assert_eq!((change.verb, change.verb.word()), (Verb::Stop, "stop"));
        assert!(include_str!("project_services.rs").contains(r#"("stop", vec!["stop", "web"])"#));
    }

    #[test]
    fn the_compose_pages_restart_is_a_restart_job_for_the_chat_it_names() {
        use crate::sandbox::project_services::Verb;
        let args = fields(&[("service", json!("web")), ("action", json!("restart")), ("chat_id", json!("chat-a"))]);
        let change = service_change("sandbox_service_action", &args).expect("a change");
        assert_eq!((change.verb, change.verb.word()), (Verb::Restart, "restart"));
        assert_eq!((change.owner.chat.as_str(), change.resource.as_str()), ("chat-a", "web"));
        // `conv_id` names the chat too; with neither the click is refused before any job.
        let by_conv = fields(&[("service", json!("web")), ("action", json!("stop")), ("conv_id", json!("chat-b"))]);
        assert_eq!(service_change("sandbox_service_action", &by_conv).expect("a change").owner.chat, "chat-b");
        assert_eq!(service_change("sandbox_service_action", &fields(&[("service", json!("web")), ("action", json!("restart"))])).unwrap_err()["code"], "invalid");
    }

    #[tokio::test]
    async fn the_clusters_page_names_its_chat_and_an_action_the_page_sends() {
        // The tab's own arguments, positional as the router binds them: `chat_id` is the fourth.
        assert_eq!(find("sandbox_kube_action").map(|m| m.params), Some(&["action", "args", "generation", "chat_id=''"][..]));
        for name in ["sandbox_kube_overview", "sandbox_service_action", "sandbox_processes"] {
            assert!(find(name).is_some_and(|m| m.params.contains(&"chat_id=''")), "{name} takes chat_id");
        }
        let no_chat = call_in(&Services::builtin(), api(), "sandbox_kube_action", fields(&[("action", json!("apply")), ("args", json!({"manifest": "work/a.yaml"}))]), Caller::Local).await;
        assert_eq!(no_chat["code"], "invalid", "{no_chat}");
        let out = call_in(&Services::builtin(), api(), "sandbox_kube_action", fields(&[("action", json!("explode")), ("args", json!({"chat_id": "chat-a"}))]), Caller::Local).await;
        assert_eq!(out["code"], "unsupported", "the chat may ride in the page's args: {out}");
        assert!(service_change("sandbox_kube_action", &fields(&[("action", json!("start")), ("chat_id", json!("chat-a"))])).is_err(), "kube actions no longer go through service_change");
    }

    #[test]
    fn a_job_with_no_row_yet_is_listed_when_the_tab_names_no_chat() {
        // chat-c's job has no row (a stack still building): the tab, naming no chat, still sees it.
        let listed = jobs_answer(&fields(&[("limit", json!(100))]), &[], &journal);
        let ids: Vec<&str> = listed["items"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert!(ids.contains(&"5") && ids.contains(&"9") && ids.contains(&"3"), "{listed}");
    }

    #[test]
    fn an_update_goes_through_the_checked_path() {
        use crate::sandbox::operations::{MemJournal, Operations};
        use crate::sandbox::project_services::{submit, Verb};
        let ops = Operations::open(Arc::new(Idle), Arc::new(MemJournal::default()), 1);
        // 'Update web' from a page that previewed generation 1.
        let args = fields(&[("service", json!("web")), ("action", json!("update")), ("chat_id", json!("chat-a")), ("generation", json!(1)), ("request_id", json!("r1"))]);
        let change = service_change("sandbox_service_action", &args).expect("a change");
        assert_eq!(change.verb, Verb::Update);
        assert_eq!((change.owner.chat.as_str(), change.resource.as_str(), change.seen.0), ("chat-a", "web", 1));
        let out = submit_answer(submit(&ops, &MovedOn, change));
        assert_eq!(out["code"], "stale_generation", "{out}");
        assert!(out["error"].as_str().unwrap_or_default().ends_with("preview again"), "{out}");
        assert!(ops.list("chat-a").is_empty(), "a stale preview queued a job");
        // A click with no verb and a click with no chat never reach submit.
        assert_eq!(service_change("sandbox_service_action", &fields(&[("service", json!("web")), ("action", json!("rollback")), ("chat_id", json!("chat-a"))])).unwrap_err()["code"], "unsupported");
        assert_eq!(service_change("sandbox_build_start", &fields(&[("request", json!({"service": "web"}))])).unwrap_err()["code"], "invalid");
    }

    /// The body of the top-level `fn <name>` (or `async fn`) in this file.
    fn body_of(name: &str) -> &'static str {
        let source = include_str!("panel.rs");
        let start = source.find(&format!("\nfn {name}(")).or_else(|| source.find(&format!("\nasync fn {name}("))).unwrap_or_else(|| panic!("fn {name}"));
        let rest = &source[start..];
        &rest[..rest.find("\n}\n").expect("end of fn")]
    }

    #[test]
    fn a_saved_budget_reaches_the_vm() {
        let body = body_of("budget_answer");
        assert!(body.contains("settings::set_budget("), "saves");
        assert!(!body.contains("apply_containers_budget"), "applied once, by the save, not a second time here");
        let settings = include_str!("settings.rs");
        let set = &settings[settings.find("pub async fn set_budget(").expect("set_budget")..];
        assert!(set[..set.find("\n}\n").expect("end of fn")].contains("take_effect(&saved)"), "the save applies the saved containers row");
        assert!(body_of("builtin").contains("budget_answer("), "sandbox_set_budget goes through budget_answer");
    }

    #[test]
    fn inspect_uses_the_shared_engine() {
        assert!(body_of("inspect_answer").contains("project_services::inspect_engine()"));
        assert!(body_of("inspect_answer").contains("\"sandbox_files\" => inspect::files("), "a clicked file is read, not listed as a folder");
        assert!(body_of("builtin").contains("project_services::submit(ops(), project_services::checks(), change)"), "service changes take the checked path");
        assert!(body_of("builtin").contains("submit_within(APPLY_WAIT, change,"), "and answer within the apply's cap");
        for name in ["sandbox_inspect", "sandbox_files", "sandbox_copy_out", "sandbox_service_action", "sandbox_kube_action"] {
            assert!(SERVED.contains(&name), "{name}");
        }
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
        // A name nothing serves yet: the registered method reaches the adapter as a local caller
        // (never `forbidden`) and gets its answer.
        let name = UNSERVED[0].0;
        let method = methods().remove(name).expect("registered");
        let out = (method.run)(api(), Fields::new()).await.expect("an answer, not an error");
        assert_eq!(out["code"], "unsupported", "{name}: {out}");
        // `sandbox_recover` is served: with no generation it changes nothing and says the list moved on.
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
