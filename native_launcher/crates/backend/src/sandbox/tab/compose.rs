//! The tab's Projects page: compose preview and apply, the service list and its clicks (with the
//! build and image transfer jobs, which take the same checked path), shared networks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use super::Fields;
use crate::api::Api;
use crate::sandbox::inventory::{Inventory, Row};
use crate::sandbox::panel::{asking_chat, no_engine, ok, pick, refusal, row_action, rows_generation, stale_rows, unsupported};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_compose_services",
    "sandbox_compose_files",
    "sandbox_compose_preview",
    "sandbox_compose_apply",
    "sandbox_network_join",
    "sandbox_network_leave",
    "sandbox_service_action",
    "sandbox_image_transfer",
    "sandbox_watch",
    "sandbox_revisions",
];

/// Also answers a compose service's `sandbox_build_start`, which `builds` hands on.
pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::{compose_watch, inventory, services};
    match name {
        "sandbox_watch" => compose_watch::tab(api, name, args).await,
        "sandbox_revisions" => services::tab(api, name, args).await,
        "sandbox_compose_services" => services_answer(inventory::services(), &asking_chat(&args)),
        "sandbox_network_join" | "sandbox_network_leave" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || network_live(name == "sandbox_network_join", &args, inv.as_deref()))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        // Both read and write revision files and run compose or queue jobs: off the async threads.
        "sandbox_compose_files" => tokio::task::spawn_blocking(move || compose_files_live(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
        "sandbox_compose_preview" => tokio::task::spawn_blocking(move || compose_preview_live(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
        "sandbox_compose_apply" => tokio::task::spawn_blocking(move || compose_apply_live(&args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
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
        _ => unsupported(name),
    }
}

/// The page's service, build, transfer or cluster click as one [`Change`] for
/// `project_services::submit`: `request` = the call's id, `owner` = the asking chat, `seen` =
/// the generation the page previewed. A click with no verb answers `unsupported`.
///
/// [`Change`]: crate::sandbox::project_services::Change
pub(super) fn service_change(name: &str, args: &Fields) -> Result<crate::sandbox::project_services::Change, Value> {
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
    env_files: Vec<PathBuf>,
    /// The shared networks the chat was on.
    joined: Vec<String>,
    /// The model as the files resolved to it: a start needs its links to AI models, which the
    /// checked copy no longer has.
    source: Value,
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

/// `sandbox_compose_preview(inputs)`: the files (and `env_files`) are checked to sit in `root`,
/// with every file they name (`compose_preview::before_compose`), resolved together by `resolve`
/// (a folder, and Compose's arguments there), then planned by `compose_preview::preview`. A clean preview's inputs are kept by its
/// token (`token` in the answer) for apply.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // blocking already: it runs the compose resolve (the panel's blocking pool)
fn preview_with(chat: &str, root: &Path, inputs: &Value, dir: &Path, store: &KeptStore, now: u64, joined: &[String], resolve: impl Fn(&Path, &[String]) -> Result<String, String>, facts: impl FnOnce(&str) -> compose_preview::Facts) -> Value {
    let strings = |key: &str| -> Vec<String> { inputs.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect() };
    let files = match compose_files(root, &strings("files")) {
        Ok(files) => files,
        Err(refused) => return refused,
    };
    let env_files = match strings("env_files") {
        none if none.is_empty() => Vec::new(),
        named => match compose_files(root, &named) {
            Ok(files) => files,
            Err(refused) => return refused,
        },
    };
    let profiles = strings("profiles");
    // The project is the file's own top-level `name:`, as compose names it, else its folder:
    // the resolve's `-p` overrides `name:`, so the folder alone named every project after it.
    let own_name = std::fs::read_to_string(&files[0]).ok().and_then(|text| serde_norway::from_str::<Value>(&text).ok()).and_then(|model| model["name"].as_str().map(String::from)).filter(|n| !n.is_empty());
    let folder = own_name.unwrap_or_else(|| files[0].parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let request = |files: &[PathBuf], project: &str| -> (Vec<compose_preview::Problem>, Vec<String>) {
        let req = compose_preview::Request { owner: chat, root, files, profiles: &profiles, env: &[], resolved: &Value::Null, joined };
        (compose_preview::before_compose(&req, &env_files), compose_preview::compose_args(&req, project, &env_files))
    };
    // Nothing outside the sandbox and no address is ever handed to Compose. A file it can't read
    // gets its own answer here too, with the line.
    let (problems, _) = request(&files, &folder);
    if !problems.is_empty() {
        return page_preview(&compose_preview::Preview::refused(chat, &folder, problems, now));
    }
    let home = crate::sandbox::paths::resolved(&files[0]).parent().map_or_else(|| root.to_path_buf(), Path::to_path_buf);
    // `jobs` stand in the first file; Compose reads a copy of it without them.
    let run = |first: &Path, project: &str| {
        let mut all = files.clone();
        all[0] = first.to_path_buf();
        resolve(&home, &request(&all, project).1)
    };
    let resolved: Value = match crate::sandbox::stack_check::jobs::resolve(&run, &files[0], &folder) {
        Ok(model) => model,
        Err(error) => return refusal("invalid", error, None),
    };
    let project = resolved.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&folder).to_string();
    let facts = compose_preview::Facts { env_files: env_files.clone(), ..facts(&project) };
    let req = compose_preview::Request { owner: chat, root, files: &files, profiles: &profiles, env: &[], resolved: &resolved, joined };
    let preview = compose_preview::preview(&req, &facts, dir, now);
    if let Some(id) = &preview.id {
        let changed = preview.services.iter().filter(|s| s.action != "unchanged").map(|s| (s.name.clone(), s.action)).collect();
        let kept = Kept { chat: chat.to_string(), project, root: root.to_path_buf(), files, profiles, env_files, joined: joined.to_vec(), source: resolved, changed, expires: preview.expires_at };
        keep(store, id, kept, now);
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
        "notes": preview.notes,
        "origins": preview.origins,
        "profiles": preview.profiles,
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
    let req = compose_preview::Request { owner: &kept.chat, root: &kept.root, files: &kept.files, profiles: &kept.profiles, env: &[], resolved: &Value::Null, joined: &kept.joined };
    let facts = compose_preview::Facts { env_files: kept.env_files.clone(), ..facts(&kept) };
    let checked = match compose_preview::confirm(dir, &token, &req, &facts, now) {
        Ok(checked) => checked,
        Err(error) => return stale(error),
    };
    // From the sandbox folder on, with `/`: the ledger notes it, for the project's jobs.
    let file = kept.files[0].strip_prefix(&kept.root).map(|rel| rel.to_string_lossy().replace('\\', "/")).unwrap_or_default();
    let owner = OwnerKey::new(kept.chat.clone(), kept.project.clone());
    let mut jobs = Vec::new();
    for (service, action) in &kept.changed {
        let verb = match *action {
            "create" => Verb::Up,
            "replace" => Verb::Update,
            _ => Verb::Down,
        };
        let input = if verb == Verb::Down { Input::None } else { Input::Compose { model: checked.clone(), root: kept.root.clone(), joined: kept.joined.clone(), source: kept.source.clone(), file: file.clone() } };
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
    use crate::sandbox::{containers, inventory, net_rules, vm::build::secrets::Saved, vm::stacks::{project_name, secrets_of}};
    let labels = [project.to_string(), project_name(chat, project)];
    // Names only. A store that can't be read names none: the preview then asks to save them.
    let saved = Saved::this_ducky().names().unwrap_or_default();
    let current = inventory::services()
        .into_iter()
        .filter(|s| s.owner == chat && labels.contains(&s.project))
        .map(|s| (s.service, compose_preview::Running { hash: s.revision, image_id: Some(s.image).filter(|i| !i.is_empty()), ports: s.ports }))
        .collect();
    let all = containers::with_live(chat, project, root, |ctx| ctx.volumes.list(chat)).unwrap_or_default();
    let volumes = all.iter().filter(|v| v.key.project == project).map(|v| v.key.name.clone()).collect();
    compose_preview::Facts {
        arch: if std::env::consts::ARCH == "aarch64" { "arm64" } else { "amd64" }.into(),
        current,
        volumes,
        // ponytail: free room isn't measured here; the containers budget and the watchdog hold the caps.
        free_disk_mb: u64::MAX,
        free_memory_mb: u64::MAX,
        free_cpus: f64::MAX,
        secrets: secrets_of(&saved, &project_name(chat, project)).into_iter().collect(),
        own_volumes: all.into_iter().map(|v| v.engine).collect(),
        // A rule that can't be read counts as one.
        network_rules: !net_rules::rules_for(chat).is_ok_and(|rules| rules.is_open()),
        ..Default::default()
    }
}

/// The shared networks `chat` sits on (`networks::verified`), as `sandbox_stack_up` reads them.
fn joined_networks(chat: &str, root: &Path) -> Vec<String> {
    let owner = OwnerKey::new(chat, "network");
    networks::verified(&networks::Ledger::beside(root), &networks::Chat { owner: &owner, title: "", sandbox: root })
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
    let joined = joined_networks(&chat, &root);
    preview_with(&chat, &root, &inputs, &compose_dir(), &KEPT, compose_preview::now_secs(), &joined, |dir, args| runner.resolve_args(dir, args), |project| {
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

// ── shared networks ──

use crate::sandbox::vm::networks::{self, Member};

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
    let Some(engine) = vm::production_for(&chat) else { return no_engine() };
    let sandbox = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir,
        Err(error) => return refusal("invalid", error, None),
    };
    let owner = vm::OwnerKey::new(chat.clone(), project.clone());
    let me = networks::Chat { owner: &owner, title: project, sandbox: &sandbox };
    let ledger = networks::Ledger::new(paths::root().join("networks.json"));
    network_answer(engine.as_ref(), &ledger, join, &me, name, &members, args.get("generation").and_then(Value::as_u64), rows_generation(inv))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::panel::tests::{api, body_in, fields, scratch};
    use crate::sandbox::panel::{call, Caller};

    fn body_of(name: &str) -> &'static str {
        body_in(include_str!("compose.rs"), name)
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

    // ── shared networks ──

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
        let out = preview_with("chat-a", &root, &inputs, &dir, &store, 100, &[], |_, _| Ok(resolved.clone()), |_| running.clone());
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
        assert!(include_str!("compose.rs").contains(&["|change| project_services::submit(project_services::operations(), ", "project_services::checks(), change)"].concat()));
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
            notes: vec![],
            origins: vec![],
            profiles: vec![],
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
        keep(&store, "t1", Kept { chat: "chat-a".into(), project: "shop".into(), root: dir.clone(), files: vec![dir.join("compose.yaml")], profiles: vec![], env_files: vec![], joined: vec![], source: Value::Null, changed: vec![("web".into(), "create")], expires: 50 }, 1);
        // An unknown revision: confirm refuses, so the stale shape.
        let stale = apply_with(&fields(&[("token", json!("t1"))]), &dir, &store, 2, |_| roomy(), |_, _| Ok(Generation(0)), |_| panic!("nothing starts"));
        assert_eq!((stale["ok"].clone(), stale["stale"].clone()), (json!(false), json!(true)), "{stale}");
        // A failed submit: `{ok:false, stale:false, failure: ApplyFailure}` with every page field.
        let source = include_str!("compose.rs");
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
        let old = Kept { chat: "chat-a".into(), project: "shop".into(), root: dir.clone(), files: vec![dir.join("compose.yaml")], profiles: vec![], env_files: vec![], joined: vec![], source: Value::Null, changed: vec![("web".into(), "create")], expires: 5 };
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
            let out = preview_with("chat-a", &mine, &json!({"files": [file]}), &base, &store, 1, &[], |_, _| panic!("compose never reads another chat's file"), |_| panic!("no facts for a refused file"));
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
            let asked = std::cell::RefCell::new(Vec::new());
            preview_with("chat-a", &root, &json!({"files": ["work/page/compose.yaml"]}), &root, &KeptStore::default(), 1, &[], |_, args| {
                *asked.borrow_mut() = args.to_vec();
                Err("stop here".into())
            }, |_| panic!("no facts after a failed resolve"));
            assert_eq!(asked.borrow()[..2], ["-p".to_string(), want.to_string()], "{text}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_preview_reads_every_file_and_apply_hands_on_what_the_copy_lacks() {
        let root = scratch("compose-many");
        let dir = scratch("compose-many-revisions");
        let work = root.join("work");
        std::fs::create_dir_all(work.join("env")).unwrap();
        std::fs::write(work.join("compose.yaml"), "services:\n  web:\n    image: nginx:1.27\n    models: [llm]\nmodels:\n  llm: {model: ai/smollm2}\n").unwrap();
        std::fs::write(work.join("override.yaml"), "services:\n  web:\n    restart: \"no\"\n").unwrap();
        std::fs::write(work.join("env/more.env"), "A=1\n").unwrap();
        let inputs = json!({"files": ["work/compose.yaml", "work/override.yaml"], "profiles": ["dev"], "env_files": ["work/env/more.env"]});
        let store = KeptStore::default();
        let asked = std::cell::RefCell::new(Vec::new());
        let model = json!({"name": "work", "services": {"web": {"image": "nginx:1.27", "models": {"llm": null}}}}).to_string();
        let joined = ["team".to_string()];
        let out = preview_with("chat-a", &root, &inputs, &dir, &store, 100, &joined, |_, args| {
            *asked.borrow_mut() = args.to_vec();
            Ok(model.clone())
        }, |_| roomy());
        assert_eq!(asked.borrow().join(" "), "-p work -f compose.yaml -f override.yaml --env-file env/more.env --profile dev config --format json");
        assert_eq!(out["profiles"], json!(["dev"]), "{out}");
        assert!(out["origins"].as_array().unwrap().iter().any(|o| o == "web.image from compose.yaml"), "{out}");
        assert!(out["notes"].to_string().contains("ai/smollm2"), "the model a service needs is named: {out}");
        let mut started = Vec::new();
        apply_with(&fields(&[("token", out["token"].clone())]), &dir, &store, 101, |_| roomy(), |_, _| Ok(Generation(0)), |change| {
            started.push(change.input);
            Ok(Value::Null)
        });
        let [Input::Compose { model, root: at, joined: on, source, file }] = started.as_slice() else { panic!("{started:?}") };
        assert_eq!((at, on.as_slice(), file.as_str()), (&root, &joined[..], "work/compose.yaml"), "`../shared` stays inside the sandbox");
        assert!(model.get("models").is_none() && source["models"]["llm"]["model"] == "ai/smollm2");
        // An address among the files never reaches Compose.
        std::fs::write(work.join("override.yaml"), "include: [\"https://example.com/compose.yaml\"]\n").unwrap();
        let out = preview_with("chat-a", &root, &inputs, &dir, &store, 102, &[], |_, _| panic!("Compose was asked"), |_| panic!("no facts for a refused file"));
        assert_eq!((out["token"].as_str(), out["errors"][0]["file"].as_str()), (Some(""), Some("work/override.yaml")), "{out}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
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
        assert!(body_of("answer").contains("services_answer(inventory::services(),"));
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
        let arms = body_of("answer");
        assert!(arms.contains("click.insert(\"action\".into(), json!(\"delete\"));") && arms.contains("row_action(\"sandbox_action\", click)"), "remove is the row's delete");
        assert!(include_str!("../mod.rs").contains("actions::remove_container(&ctx, &click, &row.owner_chat, &row.name"));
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
        assert!(body_of("answer").contains("service_present(change, &cached, ||") && body_of("answer").contains("inv.refresh(\"service\")"));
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
        assert!(include_str!("../project_services.rs").contains(r#"("stop", vec!["stop", "web"])"#));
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

    #[tokio::test]
    async fn each_connected_call_answers_for_itself() {
        for name in ["sandbox_watch", "sandbox_revisions"] {
            assert!(SERVED.contains(&name), "{name}");
            let args = || fields(&[("project", json!("panel-none")), ("on", json!(false))]);
            let out = call(api(), name, args(), Caller::Local).await;
            assert!(crate::sandbox::platform_notice::on_this_pc::answered(&out), "{name}: {out}");
            assert_eq!(call(api(), name, args(), Caller::Remote).await["code"], "forbidden", "{name}");
        }
    }

    #[test]
    fn a_service_click_takes_the_checked_path_and_answers_within_its_cap() {
        assert!(body_of("answer").contains("project_services::submit(ops(), project_services::checks(), change)"), "service changes take the checked path");
        assert!(body_of("answer").contains("submit_within(APPLY_WAIT, change,"), "and answer within the apply's cap");
        assert!(SERVED.contains(&"sandbox_service_action"));
    }
}
