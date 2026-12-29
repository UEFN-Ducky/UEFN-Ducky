//! The tab's overview and Settings: budgets, checks, recovery, walls and rules, the sandbox's OS
//! choice, the diagnostic preview and removing the VM; the Settings page, cleanup and start
//! rules, network rules, local models, the slow VM, own distros and the engine's update.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use super::Fields;
use crate::api::Api;
use crate::sandbox::events::Reader;
use crate::sandbox::inventory::Row;
use crate::sandbox::panel::{arg, asking_chat, local_only, no_engine, ok, refusal, rows_generation, stale_rows, unsupported};
use crate::sandbox::walls::{self, level};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_overview",
    "sandbox_diagnostic_preview",
    "sandbox_set_budget",
    "sandbox_check",
    "sandbox_check_result",
    "sandbox_checks",
    "sandbox_recovery",
    "sandbox_recover",
    "sandbox_vm_remove",
    "sandbox_rules",
    "sandbox_os_get",
    "sandbox_os_set",
    "walls_enable_wsl",
    "walls_update_wsl",
    "wsl_open_settings",
    "walls_allow_apparmor",
    "sandbox_settings_get",
    "sandbox_settings_set",
    "sandbox_schedule",
    "sandbox_autostart",
    "sandbox_net_rules",
    "sandbox_models",
    "sandbox_slow_vm",
    "sandbox_own_distro",
    "sandbox_own_machine",
    "sandbox_vm_migrate",
];

/// How long Migrate waits for its end before it answers `running`: the panel's call ends at 30 s.
const MIGRATE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::{autostart, check, cleanup_schedule, inventory, models, net_rules, overview, own_distro, own_machine, slow_vm, wsl};
    match name {
        "sandbox_settings_get" | "sandbox_settings_set" => crate::sandbox::settings::tab(api, name, args).await,
        "sandbox_schedule" => cleanup_schedule::tab(api, name, args).await,
        "sandbox_autostart" => autostart::tab(api, name, args).await,
        "sandbox_net_rules" => net_rules::tab(api, name, args).await,
        "sandbox_models" => models::tab(api, name, args).await,
        "sandbox_slow_vm" => slow_vm::tab(api, name, args).await,
        "sandbox_own_distro" => own_distro::tab(api, name, args).await,
        "sandbox_own_machine" => own_machine::tab(api, name, args).await,
        // A stop, a start and the checks take minutes; past the wait the overview's `upgrading`
        // and then its result say how it goes.
        "sandbox_vm_migrate" => tokio::task::spawn_blocking(|| {
            local_only(true, "migrate the sandbox engine", || {
                let work = || crate::sandbox::vm::engine::migrate_now().map_or_else(|why| refusal("conflict", why, None), ok);
                crate::sandbox::project_services::within(MIGRATE_WAIT, work, || json!({"ok": true, "running": true}))
            })
        })
        .await
        .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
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
        "sandbox_diagnostic_preview" => {
            let rows: Vec<Row> = inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
            diagnostic_answer(crate::sandbox::events::store(), &rows, &asking_chat(&args))
        }
        "sandbox_set_budget" => {
            let answer = budget_answer(&api, args.get("patch").unwrap_or(&Value::Null)).await;
            crate::api::usage_events::sandbox_limits_set("budget", "person", &answer);
            answer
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
        // `stop_all` blocks. An area is only reached by a local caller, and the name is no agent tool.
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
        // An area is only reached by a local caller, and the name is no agent tool.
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
        // An area is only reached by a local caller, and the name is no agent tool.
        "walls_allow_apparmor" => tokio::task::spawn_blocking(|| {
            let out = apparmor_answer(true, crate::sandbox::apparmor::allow);
            if out["ok"] == true {
                level::recheck(); // the fix counts now, not when the back-off ends
            }
            out
        })
        .await
        .unwrap_or_else(|error| json!({"ok": false, "error": format!("'{name}' stopped: {error}")})),
        _ => unsupported(name),
    }
}

/// `sandbox_os_get`'s answer with what this version leaves out: today nothing, so the choices
/// stand as they are. Were the OS choice left out, none is offered and the note says why.
fn os_get_now(mut out: Value) -> Value {
    use crate::sandbox::vm::{not_in_this_version, Later};
    if let Some(why) = not_in_this_version(Later::BoxOs) {
        out["choices"] = json!([]);
        out["note"] = json!(why);
    }
    // What the tab shows a sentence for instead of its controls: only what is left out.
    let later: serde_json::Map<String, Value> = [("os", Later::BoxOs), ("stacks", Later::Stacks), ("kube", Later::KubeFiles), ("cluster", Later::Cluster)]
        .into_iter()
        .filter_map(|(key, what)| not_in_this_version(what).map(|why| (key.to_string(), json!(why))))
        .collect();
    out["not_in_this_version"] = Value::Object(later);
    out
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
/// aren't switched off and the VM is installed with its image. Never wakes the VM. The shared
/// machine says it for the PC: a chat's own one is set up by its first job.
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::api::Reach;
    use crate::sandbox::panel::tests::{api, body_in, container, fields};
    use crate::sandbox::panel::{call, call_in, later_method, methods, Caller, Services, UNSERVED};

    fn body_of(name: &str) -> &'static str {
        body_in(include_str!("settings.rs"), name)
    }

    #[test]
    fn the_rules_method_refuses_a_foreign_chat() {
        let args = Fields::from_iter([("conv_id".to_string(), json!("chat-a")), ("chat_id".to_string(), json!("chat-b"))]);
        let out = rules_answer(&args, &walls::Level::Off, "off", None);
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["code"], "forbidden");
        assert_eq!(out["error"], crate::sandbox::rules::NOT_YOURS, "the error passes through unchanged");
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
    async fn nothing_is_left_out_and_the_os_choice_stacks_and_the_cluster_reach_their_handlers() {
        // Stacks and the cluster are in this version: nothing refuses them before their handler.
        for name in ["sandbox_compose_preview", "sandbox_compose_apply", "sandbox_kube_action"] {
            assert_eq!(later_method(name), None, "{name}");
            let out = call(api(), name, fields(&[("chat_id", json!("c1")), ("action", json!("start"))]), Caller::Local).await;
            assert!(!out["error"].as_str().unwrap_or_default().contains("not in this version"), "{name}: {out}");
        }
        for name in ["sandbox_image_preview", "sandbox_build_start", "sandbox_vm_start", "sandbox_os_set", "sandbox_container_create"] {
            assert_eq!(later_method(name), None, "{name}");
        }
        // The OS choice is on: every system is offered, with no note, and a saved one is shown.
        let offered = os_get_now(os_get_answer(String::new(), true));
        assert_eq!(offered["choices"].as_array().map(Vec::len), Some(crate::sandbox::vm::image::BOX_OSES.len()), "{offered}");
        assert!(offered.get("note").is_none(), "{offered}");
        // The tab's map of what it shows a sentence for in place of its controls: nothing.
        assert_eq!(offered["not_in_this_version"], json!({}));
        assert_eq!(os_get_now(os_get_answer("ubuntu".into(), true))["os"], "ubuntu");
    }

    /// `sandbox_vm_migrate` is only read here: a call would switch this PC's engine.
    #[tokio::test]
    async fn each_connected_call_answers_for_itself() {
        for name in ["sandbox_settings_get", "sandbox_settings_set", "sandbox_schedule", "sandbox_autostart", "sandbox_net_rules", "sandbox_models", "sandbox_slow_vm", "sandbox_own_distro", "sandbox_own_machine"] {
            assert!(SERVED.contains(&name), "{name}");
            // No action a feature knows, no project, no switch and no generation: nothing is saved.
            let args = || fields(&[("action", json!("nope")), ("project", json!("")), ("settings", json!({}))]);
            let out = call(api(), name, args(), Caller::Local).await;
            assert!(crate::sandbox::platform_notice::on_this_pc::answered(&out), "{name}: {out}");
            assert_eq!(call(api(), name, args(), Caller::Remote).await["code"], "forbidden", "{name}");
        }
        assert_eq!(call(api(), "sandbox_vm_migrate", Fields::new(), Caller::Remote).await["code"], "forbidden");
        assert!(body_of("answer").contains("local_only(true, \"migrate the sandbox engine\", || {"), "the person's own click");
        assert!(body_of("answer").contains("project_services::within(MIGRATE_WAIT, work,"), "it answers before the panel's call ends");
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
        let arm = body_of("answer");
        assert!(arm.contains("local_only(true, \"remove the sandbox VM\", || vm_remove_answer(&crate::cli::read_vm_facts(),"), "the arm is gated and reads the CLI's facts");
        let stayed = local_only(true, "remove the sandbox VM", || vm_remove_answer(&vm_facts(true, &["shop_db"]), |_, _, _| panic!("nothing runs"), |_| panic!("nothing deleted"), no_forget));
        assert_eq!(stayed["error"], "1 volume with data would be lost: shop_db", "{stayed}");
        assert!(SERVED.contains(&"sandbox_vm_remove") && !UNSERVED.iter().any(|(name, _)| *name == "sandbox_vm_remove"));
    }

    #[tokio::test]
    async fn past_checks_are_served_from_the_job_list() {
        assert_eq!(checks_from(&[]), json!({"ok": true, "checks": []}));
        let out = answer(api(), "sandbox_checks", Fields::new()).await;
        assert_eq!(out["ok"], true, "{out}");
        assert!(out["checks"].is_array(), "{out}");
        let arm = body_of("answer");
        let arm = &arm[arm.find("\"sandbox_checks\" =>").expect("the arm")..];
        let arm = &arm[..arm.find("\"sandbox_vm_remove\"").expect("the next arm")];
        assert!(arm.contains("check::recent()") && arm.contains("results.reverse()"), "newest-first ids are handed over oldest first");
        assert!(!arm.contains("sandbox_check("), "listing starts no check");
    }

    #[test]
    fn update_wsl_restarts_duckys_machine_onto_the_new_wsl() {
        let arm = body_of("answer");
        let arm = &arm[arm.find("\"walls_update_wsl\" | \"wsl_open_settings\" =>").expect("the arm")..];
        let arm = &arm[..arm.find("\"walls_allow_apparmor\"").expect("the next arm")];
        assert!(arm.contains("vm::windows::update_wsl(&click)"), "{arm}");
        assert!(!arm.contains(" wsl::update_wsl("), "the bare update leaves the machine on the old WSL");
    }

    #[test]
    fn recovery_state_never_wakes_the_vm() {
        use crate::sandbox::vm;
        // The arm exists and reads through `vm::orphans`, which only asks a machine that is already up.
        assert!(body_of("answer").contains("\"sandbox_recovery\" => tokio::task::spawn_blocking(|| recovery_answer(&crate::sandbox::vm::orphans()))"));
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
    fn a_recover_click_is_checked_against_the_rows_generation() {
        use crate::sandbox::vm;
        let agent = local_only(false, "recover rows", || panic!("an agent recovered rows"));
        assert_eq!(agent["code"], "forbidden", "{agent}");
        let arm = body_of("answer");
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
    fn a_saved_budget_reaches_the_vm() {
        let body = body_of("budget_answer");
        assert!(body.contains("settings::set_budget("), "saves");
        assert!(!body.contains("apply_containers_budget"), "applied once, by the save, not a second time here");
        let settings = include_str!("../settings.rs");
        let set = &settings[settings.find("pub async fn set_budget(").expect("set_budget")..];
        assert!(set[..set.find("\n}\n").expect("end of fn")].contains("take_effect(&saved)"), "the save applies the saved containers row");
        assert!(body_of("answer").contains("budget_answer("), "sandbox_set_budget goes through budget_answer");
    }
}
