//! The Verse editor's calls (`frontend/ui_web/verse_editor/api.py`): its switch, the
//! Problems list's cache, its verse-lsp, the project scan, UEFN's workflow server and
//! the source control pane's `urc.exe` calls.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::project_files::{given, known};
use super::project_paths::{normalize, project_slug, verse_workspace, FOLDER};
use super::settings::{failed, files_backend, load};
use super::Api;
use crate::store::misc;
use crate::store::pyjson::{int, pystr, truthy};
use crate::verse_editor::diagnostics::{self, Files};
use crate::verse_editor::{lsp, scan, urc, workflow};

type Fields = Map<String, Value>;

/// The project a call is about.
struct Place {
    /// Its root as the editor names it; empty when none is open.
    root: String,
    /// The id its rows are kept under.
    slug: String,
    /// A plain folder, not an island: no Verse tools.
    folder: bool,
}

/// The project named by the call, else the open one.
async fn place(api: &Api, args: &Fields) -> Result<Place, String> {
    if files_backend("diagnostics") {
        return Err("diagnostics are kept in files here (DUCKY_STORE_BACKEND)".into());
    }
    Ok(named(api, args).await?.0)
}

/// The project named by the call, else the open one; and whether the editor is on.
async fn named(api: &Api, args: &Fields) -> Result<(Place, bool), String> {
    let (settings, known) = known(api).await?;
    let enabled = truthy(settings.get("verse_editor_enabled"));
    let asked = given(args, "project_root").trim().to_string();
    let open = Some(settings.get("uefn_project_root")).filter(|root| truthy(root)).map(pystr).unwrap_or_default();
    let raw = if asked.is_empty() { open.trim().to_string() } else { asked };
    let found = move || {
        let root = normalize(&raw);
        Place { slug: project_slug(&root), folder: !root.is_empty() && known.kind(&root) == FOLDER, root }
    };
    Ok((tokio::task::spawn_blocking(found).await.map_err(|stopped| stopped.to_string())?, enabled))
}

/// `_with_workspace`: the island's workspace roots and watch files, added to a status.
async fn with_workspace(api: &Api, mut status: Fields, root: String) -> Result<Value, String> {
    if !root.is_empty() {
        let data_dir = api.repos.data_dir().to_path_buf();
        let found = move || verse_workspace(Path::new(&root), &data_dir, true);
        let found = tokio::task::spawn_blocking(found).await.map_err(|stopped| stopped.to_string())?;
        let folders: Vec<Value> = found.folders.iter().map(|folder| json!({"name": folder.name, "path": folder.path})).collect();
        status.insert("workspace_folders".into(), folders.into());
        status.insert("watch_files".into(), found.watch_files.into());
        status.insert("vproject_shadow".into(), found.vproject_shadow.into());
    }
    Ok(Value::Object(status))
}

pub async fn get_verse_lsp_status(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let enabled = truthy(load(&api).await?.get("verse_editor_enabled"));
    let mut status = lsp::session(&given(&args, "client_id")).await.status(api.repos.data_dir()).await?;
    status.insert("enabled".into(), enabled.into());
    let root = status["project_root"].as_str().unwrap_or_default().to_string();
    with_workspace(&api, status, root).await
}

/// Start (or find running) the window's verse-lsp for an island.
pub async fn start_verse_lsp(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (place, _) = named(&api, &args).await?;
    let session = lsp::session(&given(&args, "client_id")).await;
    if place.root.is_empty() || place.folder {
        let mut status = session.status(api.repos.data_dir()).await?;
        let off = if place.folder { "Verse tools are off for folder projects (no .uefnproject)." } else { "No project root set" };
        status.insert("error".into(), off.into());
        if place.folder {
            status.insert("folder_project".into(), true.into());
        }
        return Ok(Value::Object(status));
    }
    let status = session.start(&place.root, api.repos.data_dir()).await?;
    with_workspace(&api, status, place.root).await
}

pub async fn stop_verse_lsp(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    lsp::stop(&given(&args, "client_id")).await;
    Ok(Value::Null)
}

/// The project's cache rows; none when they can't be read (as Python treats it).
async fn stored(api: &Api, slug: &str) -> Result<Files, String> {
    let store = api.repos.store().await.map_err(failed)?;
    Ok(misc::diag_get(store, slug.to_string()).await.unwrap_or_default())
}

pub async fn is_verse_editor_enabled(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(json!(truthy(load(&api).await?.get("verse_editor_enabled"))))
}

/// What the Problems list shows before any scan: the cache, and how many files need one.
pub async fn load_verse_diagnostics_cache(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let place = place(&api, &args).await?;
    if place.root.is_empty() || place.folder {
        return Ok(json!({"files": [], "stale_count": 0, "from_cache": false}));
    }
    let files = stored(&api, &place.slug).await?;
    let clean_build_ns = last_clean_build_ns(&place.root);
    tokio::task::spawn_blocking(move || diagnostics::for_ui_with_build(Path::new(&place.root), files, clean_build_ns))
        .await
        .map_err(|stopped| stopped.to_string())
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|stopped| stopped.to_string())
}

/// The island's rows as the Problems list shows them, told to every window as the
/// whole truth (a file that was fixed, deleted or moved goes from their lists).
async fn sync(api: &Api, root: &str, slug: &str) -> Result<Vec<Value>, String> {
    let (files, at, clean_build_ns) = (stored(api, slug).await?, root.to_string(), last_clean_build_ns(root));
    let shown = blocking(move || diagnostics::for_ui_with_build(Path::new(&at), files, clean_build_ns)).await?;
    let files = shown["files"].as_array().cloned().unwrap_or_default();
    api.publish(vec![json!({"type": "verse_diagnostics_sync", "files": files, "replace": true, "project_root": root})]);
    Ok(files)
}

/// Check the island's Verse files that need it (all of them with `full`). The answer
/// comes at once; the windows hear the scan's steps and then its result.
pub async fn scan_verse_diagnostics(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let place = place(&api, &args).await?;
    if place.root.is_empty() {
        return Ok(json!({"error": "No project root set", "files": [], "scanned": 0}));
    }
    if place.folder {
        return Ok(json!({"ok": true, "pending": false, "files": [], "scanned": 0, "folder_project": true}));
    }
    let full = args.get("full").is_some_and(truthy);
    let clean_build_ns = last_clean_build_ns(&place.root);
    let (files, at) = (stored(&api, &place.slug).await?, place.root.clone());
    // Single filtered disk walk returning paths in the exact newest-first scan order.
    let paths = blocking(move || scan::plan_paths(Path::new(&at), &files, full, clean_build_ns)).await?;
    if !full && paths.is_empty() {
        let files = sync(&api, &place.root, &place.slug).await?;
        let with = |name: &str| files.iter().filter(|file| truthy(&file[name])).count();
        return Ok(json!({"ok": true, "pending": false, "scanned": 0, "with_errors": with("errors"), "with_warnings": with("warnings"), "files": files}));
    }
    let scan_id = scan::next_id();
    // Told at once only when this scan starts right away: behind a running one, that
    // one's events keep feeding the windows.
    let announced = !scan::is_active(&place.root);
    if announced {
        api.publish(vec![json!({"type": "verse_diagnostics_progress", "project_root": place.root, "phase": "started", "scan_id": scan_id, "total": paths.len(), "paths": paths, "index": 0, "path": ""})]);
    }
    tokio::spawn(async move {
        let ask = scan::Ask { root: place.root, slug: place.slug, full, announced, scan_id, clean_build_ns };
        if let Err(message) = scan::scan(&api, &ask).await {
            api.publish(vec![json!({"type": "verse_diagnostics_progress", "project_root": ask.root, "phase": "error", "scan_id": scan_id, "message": message})]);
        }
        let _ = sync(&api, &ask.root, &ask.slug).await;
    });
    Ok(json!({"ok": true, "pending": true, "files": [], "scanned": 0}))
}

/// The Stop button: end the running scan and tell the windows.
pub async fn stop_verse_diagnostics_scan(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let place = place(&api, &args).await?;
    let session = scan::unhook();
    if !place.root.is_empty() {
        api.publish(vec![json!({"type": "verse_diagnostics_progress", "project_root": place.root, "phase": "stopped", "message": "Scan stopped"})]);
        sync(&api, &place.root, &place.slug).await?;
    }
    // Last, as Python's stopped scan says its last words after these.
    if let Some(session) = session {
        session.stop();
    }
    Ok(json!({"ok": true}))
}

pub async fn connect_verse_workflow(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(workflow::connect(&api).await)
}

pub async fn disconnect_verse_workflow(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(workflow::disconnect(&api))
}

pub async fn get_verse_workflow_status(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(workflow::status())
}

/// Build Verse: the build's own answer (an agent's build of the island that is running is
/// joined), and the scan of the island started after it.
pub async fn compile_verse_project(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    if !workflow::connected() {
        return Err("Not connected to Verse Workflow Server — open project in UEFN".into());
    }
    let (place, _) = named(&api, &Fields::new()).await?;
    // UEFN's Save prompt is pressed only while the person waits here (as in `compile_verse_steps`).
    let waited = crate::bridge::save_first::with_save_watchdog(tokio::time::timeout(workflow::LIMIT, island_build(&api, &place, false)));
    let built = Box::pin(waited).await.unwrap_or_else(|_| Err("Verse workflow request timed out: compileProject".into()))?;
    let Value::Object(mut built) = built else {
        return Err("Unexpected compileProject result".into());
    };
    workflow::after_build().await;
    built.insert("diagnostics_scan".into(), scan_verse_diagnostics(Arc::clone(&api), Fields::new()).await?);
    Ok(Value::Object(built))
}

pub async fn push_verse_changes(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    if !workflow::connected() {
        return Err("Not connected to Verse Workflow Server".into());
    }
    let verse_only = args.get("verse_only").cloned().unwrap_or(Value::Bool(true));
    let message = workflow::request(&api, "pushChanges", verse_only, workflow::LIMIT).await?;
    Ok(json!({"message": pystr(&message), "status": workflow::status()}))
}

/// The island a revision control call is about, spelled as it was given: the one
/// named, else the open one.
async fn island(api: &Api, args: &Fields) -> Result<String, String> {
    let asked = given(args, "project_root").trim().to_string();
    if !asked.is_empty() {
        return Ok(asked);
    }
    let settings = load(api).await?;
    let open = settings.get("uefn_project_root");
    Ok(if truthy(open) { pystr(open).trim().to_string() } else { String::new() })
}

pub async fn get_urc_status(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    urc::get_status(&island(&api, &args).await?).await
}

pub async fn urc_commit(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    urc::commit(&island(&api, &args).await?, &given(&args, "message")).await
}

pub async fn urc_push(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(urc::push())
}

// ------------------------------------------------------------------ the agents' Verse tools
// (`backend/tools/verse/verse_diagnostics.py`)
//
// ponytail: a build answers when it ends or fails; Python also answers "a popup holds it".

const OFFLINE_SCAN_NOTE: &str = "Offline LSP scan. It does NOT detect effect (no_rollback/transacts), module-access, or ambiguous-identifier \
                                 errors. Run workspace_compile_verse before wire_*/set_verse_editable/set_npc_definition_behavior.";
const WORKFLOW_NOT_CONNECTED: &str = "UEFN Workflow Server not connected — open the project in UEFN, then retry once";
const AGENT_SCAN: std::time::Duration = std::time::Duration::from_secs(90);
/// `workspace_compile_verse` answers within this, whole (save, build, scan): its steps'
/// own limits added up to ~4.5 min and the agent read as stuck.
const COMPILE_BUDGET: std::time::Duration = std::time::Duration::from_secs(150);
/// The scan after a build gets what is left of [`COMPILE_BUDGET`] (at least 10 s), never
/// its own [`AGENT_SCAN`] on top.
fn scan_budget(elapsed: std::time::Duration) -> std::time::Duration {
    COMPILE_BUDGET.saturating_sub(elapsed).clamp(std::time::Duration::from_secs(10), AGENT_SCAN)
}

const STILL_BUILDING: &str = "UEFN is still building Verse (over 2 min). Do not build again now: wait about 30 s, then call \
                              workspace_list_verse_errors, or workspace_compile_verse once more (it waits for this build and gets its result).";
/// How long Ducky keeps waiting for UEFN's answer to a build it asked for, past the
/// caller's own [`workflow::LIMIT`]: a later call joins that build instead of starting one.
const FLIGHT_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

/// A build Ducky asked UEFN for, kept until UEFN answers.
struct Flight {
    id: u64,
    started: std::time::SystemTime,
    done: tokio::sync::watch::Receiver<Option<Out>>,
}

/// Island root to the build of it that is running.
static FLIGHTS: std::sync::Mutex<Option<HashMap<String, Flight>>> = std::sync::Mutex::new(None);
static FLIGHT_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The running build of `root`, with when it began; else (no time) a new one from `build`.
/// The build runs on its own: a caller that stops waiting leaves it running.
fn join_or_start<B, F>(root: &str, build: B) -> (Option<std::time::SystemTime>, tokio::sync::watch::Receiver<Option<Out>>)
where
    B: FnOnce() -> F,
    F: std::future::Future<Output = Out> + Send + 'static,
{
    let mut flights = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
    let flights = flights.get_or_insert_with(HashMap::new);
    // One whose task died has nobody left to answer: it is never joined.
    if let Some(flight) = flights.get(root).filter(|flight| flight.done.has_changed().is_ok()) {
        return (Some(flight.started), flight.done.clone());
    }
    let (told, done) = tokio::sync::watch::channel(None);
    let id = FLIGHT_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    flights.insert(root.to_string(), Flight { id, started: std::time::SystemTime::now(), done: done.clone() });
    let (key, work) = (root.to_string(), build());
    tokio::spawn(async move {
        let out = work.await;
        // Gone before its answer is told: a caller that wakes up for the next build starts it.
        let mut flights = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flights) = flights.as_mut().filter(|f| f.get(&key).is_some_and(|flight| flight.id == id)) {
            flights.remove(&key);
        }
        drop(flights);
        let _ = told.send(Some(out));
    });
    (None, done)
}

async fn answer_of(mut done: tokio::sync::watch::Receiver<Option<Out>>) -> Out {
    loop {
        let now = done.borrow().clone();
        if let Some(out) = now {
            return out;
        }
        if done.changed().await.is_err() {
            let last = done.borrow().clone();
            return last.unwrap_or_else(|| Err("the Verse build stopped without an answer".into()));
        }
    }
}

/// UEFN's answer to a build of `root`. A build of it that is already running is joined
/// (never refused, never started twice); a different island builds at once. A call whose
/// Verse files changed after the running build began (`changed`) waits for it to end and
/// gets the next build, one for all such calls.
async fn joined_build<B, F, C, G>(root: &str, build: B, changed: C) -> Out
where
    B: Fn() -> F,
    F: std::future::Future<Output = Out> + Send + 'static,
    C: FnOnce(std::time::SystemTime) -> G,
    G: std::future::Future<Output = bool>,
{
    let (running, done) = join_or_start(root, &build);
    let missed = match running {
        Some(began) => changed(began).await,
        None => false,
    };
    let out = answer_of(done).await;
    if !missed {
        return out;
    }
    let (_, next) = join_or_start(root, &build);
    answer_of(next).await
}

/// The Verse build of `place`'s island: the running one's answer, else a new one's.
/// `agent`: an agent asked for it (its builds are counted, the person's are not).
async fn island_build(api: &Arc<Api>, place: &Place, agent: bool) -> Out {
    let build = || build_verse(Arc::clone(api), place.root.clone(), agent);
    let changed = |since: std::time::SystemTime| {
        let (root, folder) = (place.root.clone(), place.folder);
        async move { !folder && blocking(move || verse_changed_since(Path::new(&root), since)).await.unwrap_or(false) }
    };
    joined_build(&place.root, build, changed).await
}

/// The build itself: UEFN's unsaved packages first (it would answer with a Save prompt
/// instead), then its answer, however long the callers wait. Counted and kept here, once:
/// several calls can wait for one build, and one can end with nobody waiting.
async fn build_verse(api: Arc<Api>, root: String, agent: bool) -> Out {
    let (began, clock) = (std::time::SystemTime::now(), std::time::Instant::now());
    let out = workflow::build(&api, FLIGHT_LIMIT).await;
    if let Ok(result) = &out {
        let errors = int(&result["numErrors"]);
        if agent {
            count_build(if errors != 0 { "errors" } else { "ok" }, clock.elapsed());
        }
        if !root.is_empty() && result.is_object() {
            record_compile(&root, began, errors);
        }
    }
    out
}

/// How long the running build of `root` has been going.
fn building_for(root: &str) -> Option<std::time::Duration> {
    let flights = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
    let started = flights.as_ref()?.get(root)?.started;
    started.elapsed().ok()
}

/// A Verse source of the island (never UEFN's own digests) written after `since`. Blocking.
#[allow(clippy::disallowed_methods)]
fn verse_changed_since(root: &Path, since: std::time::SystemTime) -> bool {
    const SKIP: [&str; 8] = ["intermediate", "saved", "digests", ".git", ".urc", "node_modules", "__externalactors__", "__externalobjects__"];
    if root.as_os_str().is_empty() {
        return false;
    }
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if !SKIP.contains(&name.as_str()) {
                    todo.push(entry.path());
                }
                continue;
            }
            let newer = || entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| at > since);
            if name.ends_with(".verse") && !name.ends_with(".digest.verse") && newer() {
                return true;
            }
        }
    }
    false
}

fn still_building(root: &str) -> Value {
    let mut said = json!({"status": "still_building", "next": STILL_BUILDING});
    if let Some(running) = building_for(root) {
        said["building_for_s"] = json!(running.as_secs());
    }
    said
}

/// The whole `workspace_compile_verse` call answers within this: its connect, the unsaved
/// packages' save, `after_build`, `sync` and `stale_now` had no bound of their own, and
/// Dec 11 2026 saw 7 builds run past 5 min. UEFN's own build goes on after it.
const COMPILE_WHOLE: std::time::Duration = std::time::Duration::from_secs(165);

fn at(step: &std::sync::Mutex<&'static str>, now: &'static str) {
    *step.lock().unwrap_or_else(|e| e.into_inner()) = now;
}

/// `work` within `limit`; past it, which step it was on and what to do next.
async fn within_limit<F: std::future::Future<Output = Out>>(limit: std::time::Duration, step: &std::sync::Mutex<&'static str>, work: F) -> Out {
    match tokio::time::timeout(limit, work).await {
        Ok(out) => out,
        Err(_) => {
            let now = *step.lock().unwrap_or_else(|e| e.into_inner());
            let next = if matches!(now, "connect" | "build") {
                STILL_BUILDING.to_string()
            } else {
                format!("The build answered, but its {now} step ran out of time. Do not build again now: read the result with workspace_list_verse_errors.")
            };
            Ok(json!({"status": "still_building", "step": now, "next": next}))
        }
    }
}

/// Island root to (when its last real UEFN build began, in seconds; its error count).
static LAST_COMPILE: std::sync::Mutex<Option<HashMap<String, (f64, i64)>>> = std::sync::Mutex::new(None);

/// From its start, not its end: a file saved while UEFN builds may not be in that build.
fn record_compile(root: &str, began: std::time::SystemTime, errors: i64) {
    let began = began.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
    LAST_COMPILE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(root.to_string(), (began, errors));
}

fn last_clean_build_ns(root: &str) -> Option<i64> {
    let (at, errors) = LAST_COMPILE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(root).copied()?;
    (errors == 0).then_some((at * 1e9) as i64)
}

type Out = Result<Value, String>;

fn agent_app() -> Result<Arc<Api>, String> {
    crate::bridge::island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

fn answered(tool: &str, args: &Value, out: Out) -> Value {
    use crate::tools::core::{arg_bool, error, text, tool_json};
    match out {
        Ok(value) => text(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> crate::tools::Called {
            Box::pin(async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            })
        }) as crate::tools::Run)
    };
}

/// Register: the agents' Verse tools, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, crate::tools::Run> {
    HashMap::from([
        tool!("workspace_list_verse_errors", list_verse_errors),
        tool!("workspace_open_verse_file", open_verse_file),
        tool!("workspace_compile_verse", compile_verse),
        tool!("workspace_push_verse_changes", push_verse_tool),
    ])
}

/// `_project_root`: the calling agent's project (the one its write tools write into),
/// else the open one; and whether the Verse editor is on.
async fn agent_place(api: &Api, who: &Value) -> Result<(Place, bool), String> {
    let folders: Vec<Value> = who["workspace_folders"].as_str().and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_default();
    let first = folders.iter().find(|f| truthy(f)).map(pystr);
    let asked = first.or_else(|| who["project_root"].as_str().map(str::trim).filter(|r| !r.is_empty()).map(String::from));
    let args = Fields::from_iter(asked.map(|root| ("project_root".to_string(), json!(root))));
    named(api, &args).await
}

/// `diagnostics_on_pc`: macOS checks Verse on the account's PC.
fn diagnostics_on_pc() -> Option<Value> {
    cfg!(target_os = "macos").then(|| {
        json!({"ok": true, "lsp": "remote", "files": [], "complete": false, "open_remote": [],
               "note": "Verse diagnostics run on your PC: open its Ducky (Duckies → your PC) and check or build Verse there. \
                        This Mac has no verse-lsp; never report Verse here as clean."})
    })
}

/// `_scan_within_limit`: the island's stale files (all with `full`) checked, at most
/// `limit`; true when the scan finished. One that runs over is stopped.
async fn scan_within_limit(api: &Arc<Api>, place: &Place, full: bool, limit: std::time::Duration) -> bool {
    let scan_id = scan::next_id();
    let clean_build_ns = last_clean_build_ns(&place.root);
    // Let scan::scan emit `started` with the exact newest-first `paths` list.
    let ask = scan::Ask { root: place.root.clone(), slug: place.slug.clone(), full, announced: false, scan_id, clean_build_ns };
    let app = Arc::clone(api);
    let mut job = tokio::spawn(async move { scan::scan(&app, &ask).await });
    if tokio::time::timeout(limit, &mut job).await.is_ok() {
        return true;
    }
    if let Some(session) = scan::unhook() {
        session.stop();
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), job).await;
    false
}

async fn stale_now(api: &Api, place: &Place) -> Result<Vec<String>, String> {
    let (files, at, clean_build_ns) = (stored(api, &place.slug).await?, place.root.clone(), last_clean_build_ns(&place.root));
    let mut stale = blocking(move || diagnostics::stale_keys_with_build(Path::new(&at), &files, clean_build_ns)).await?;
    stale.sort();
    Ok(stale)
}

/// `_defer_to_clean_build`: a clean UEFN build newer than every flagged file outranks
/// verse-lsp. ponytail: its time is said in UTC.
fn defer_to_clean_build(root: &str, payload: &mut Value) {
    let built = LAST_COMPILE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(root).copied());
    let files = payload["files"].as_array().cloned().unwrap_or_default();
    let (flagged, clean): (Vec<Value>, Vec<Value>) = files.into_iter().partition(|f| truthy(&f["errors"]));
    let Some((at, 0)) = built else { return };
    if flagged.is_empty() {
        return;
    }
    let stamp = |f: &Value| -> Option<f64> {
        let modified = std::fs::metadata(Path::new(root).join(f["path"].as_str()?)).ok()?.modified().ok()?;
        Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
    };
    let Some(newest) = flagged.iter().map(stamp).collect::<Option<Vec<f64>>>().and_then(|all| all.into_iter().reduce(f64::max)) else { return };
    if newest >= at {
        return;
    }
    let day = at as u64 % 86_400;
    let count = flagged.len();
    payload["files"] = clean.into();
    payload["lsp_only"] = flagged.into();
    payload["note"] = format!(
        "UEFN's last Verse build ({:02}:{:02}:{:02}) is newer than every flagged file and had 0 errors: the {count} file(s) in lsp_only are verse-lsp \
         disagreements, not errors. Do not edit code for them.",
        day / 3600,
        day % 3600 / 60,
        day % 60
    )
    .into();
}

async fn list_verse_errors(args: &Value, who: &Value) -> Out {
    let api = agent_app()?;
    let (place, enabled) = agent_place(&api, who).await?;
    if !enabled {
        return Err("Verse editor is disabled".into());
    }
    if !place.root.is_empty() && place.folder {
        return Ok(json!({"ok": true, "folder_project": true, "files": [], "note": "Folder project: no Verse to check."}));
    }
    if let Some(remote) = diagnostics_on_pc() {
        return Ok(remote);
    }
    if place.root.is_empty() {
        return Err("No UEFN project root configured in panel settings".into());
    }
    let on = |name: &str, default: bool| args.get(name).map_or(default, |_| crate::tools::core::arg_bool(args, name));
    let (full, rescan) = (on("full", false), on("rescan", true));
    let mut finished = true;
    if rescan && (full || !stale_now(&api, &place).await?.is_empty()) {
        finished = scan_within_limit(&api, &place, full, AGENT_SCAN).await;
    }
    let (files, at, clean_build_ns) = (stored(&api, &place.slug).await?, place.root.clone(), last_clean_build_ns(&place.root));
    let mut payload = blocking(move || diagnostics::for_ui_with_build(Path::new(&at), files, clean_build_ns)).await?;
    let shown = payload["files"].clone();
    api.publish(vec![json!({"type": "verse_diagnostics_sync", "files": shown, "replace": true, "project_root": place.root})]);
    payload["project_root"] = json!(place.root);
    payload["note"] = json!(OFFLINE_SCAN_NOTE);
    defer_to_clean_build(&place.root, &mut payload);
    if !finished {
        let unchecked = stale_now(&api, &place).await?;
        payload["complete"] = json!(false);
        payload["note"] = json!(format!(
            "The check stopped after {} s with {} file(s) not checked yet (listed in unchecked; recently changed files go first). A file in unchecked has NOT been \
             checked: call this once more to continue, and never report such a file as clean. {OFFLINE_SCAN_NOTE}",
            AGENT_SCAN.as_secs(),
            unchecked.len()
        ));
        payload["unchecked"] = json!(unchecked.into_iter().take(50).collect::<Vec<_>>());
    }
    Ok(payload)
}

/// `build_open_verse_file_batch`: open, scroll to, flash, clear.
fn open_batch(rel: &str, line: i64, column: i64) -> Value {
    let range = json!({"startLine": line, "startCol": column, "endLine": line, "endCol": column});
    json!({
        "actions": [
            {"type": "open_file", "path": rel, "activate": false},
            {"type": "scroll_to", "path": rel, "range": range, "durationMs": 200},
            {"type": "highlight", "path": rel, "range": range, "style": "agent_cursor", "durationMs": 600},
            {"type": "clear_decorations", "path": rel},
        ],
        "conv_id": "",
    })
}

async fn open_verse_file(args: &Value, who: &Value) -> Out {
    let api = agent_app()?;
    let (place, enabled) = agent_place(&api, who).await?;
    if !enabled {
        return Err("Verse editor is disabled".into());
    }
    let rel = crate::tools::core::arg_str(args, "relative_path").trim().replace('\\', "/");
    if !rel.to_lowercase().ends_with(".verse") {
        return Err("Only .verse files are supported".into());
    }
    // ponytail: the path is joined to the caller's root, not checked against its lanes.
    let absolute = Path::new(&place.root).join(rel.trim_start_matches('/')).to_string_lossy().into_owned();
    let at = |name: &str| args.get(name).filter(|v| !v.is_null()).map_or(1, int);
    let (line, column) = (at("line"), at("column"));
    api.publish(vec![json!({"type": "editor_batch", "editor_batch": open_batch(&rel, line.max(1), column.max(1))})]);
    Ok(json!({"path": rel, "absolute": absolute, "line": line, "column": column}))
}

/// Connect (1 s in Python) when not connected; the refusal's words when it fails.
async fn workflow_link(api: &Arc<Api>) -> Result<(), String> {
    if workflow::connected() {
        return Ok(());
    }
    let said = workflow::connect(api).await;
    if workflow::connected() {
        Ok(())
    } else {
        Err(Some(&said["error"]).filter(|e| truthy(e)).map(pystr).unwrap_or_else(|| "not connected".into()))
    }
}

async fn compile_verse(args: &Value, who: &Value) -> Out {
    let step = std::sync::Mutex::new("connect");
    let out = within_limit(COMPILE_WHOLE, &step, compile_verse_steps(args, who, &step)).await;
    // Cut off before the build answered: its steps did not count it.
    if out.as_ref().is_ok_and(|said| said["step"] == "build") {
        count_build("still_building", COMPILE_WHOLE);
    }
    out
}

/// `verse.build`: how one build of an agent's ended and how long it took.
fn count_build(result: &str, took: std::time::Duration) {
    use crate::app_services::uefn_events;
    uefn_events::send(uefn_events::verse_build(result, took.as_secs_f64()));
}

/// What a failed build says about itself: a fix for each error code (`compile_hints`), and
/// the codes and files `ducky_get_errors` sums up (`verse_stats`). Only a file an error names
/// counts: the answer lists the whole project.
fn build_errors(said: &str) -> (Vec<Value>, Value, Value) {
    static FILE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"([\w\-./\\]+\.verse)\([\d, ]+\)\s*:\s*Script error").expect("a fixed pattern"));
    let hints = crate::tools::verse::compile_hints::hints_for(said);
    let codes: Fields = hints.iter().map(|hint| (pystr(&hint["code"]), hint["count"].clone())).collect();
    let files: std::collections::BTreeSet<&str> = FILE.captures_iter(said).filter_map(|found| found.get(1)).map(|file| file.as_str()).filter(|file| !file.to_lowercase().contains("digest")).collect();
    (hints, codes.into(), json!(files))
}

async fn compile_verse_steps(_args: &Value, who: &Value, step: &std::sync::Mutex<&'static str>) -> Out {
    if let Some(away) = crate::panel_rest::editor_tools::uefn_on_pc() {
        return Ok(away);
    }
    let api = agent_app()?;
    if let Err(detail) = workflow_link(&api).await {
        count_build("offline", std::time::Duration::ZERO);
        return Err(format!(
            "Verse Workflow Server not connected (UEFN not open or Verse build unavailable). Do NOT retry compile. Use workspace_list_verse_errors for \
             Problems diagnostics (works offline). Detail: {detail}"
        ));
    }
    let started = std::time::Instant::now();
    let (place, _) = agent_place(&api, who).await?;
    at(step, "build");
    // UEFN's prompts are pressed only while an agent's call waits. The build goes on after
    // that, but what UEFN shows by then is the person's to answer.
    let waited = crate::bridge::save_first::with_save_watchdog(tokio::time::timeout(workflow::LIMIT, island_build(&api, &place, true)));
    let result = match Box::pin(waited).await {
        Ok(Ok(result)) => result,
        Ok(Err(failed)) if !failed.contains("timed out") => {
            return Err(format!("{failed}. UEFN may be behind a popup: call uefn_popups, press its button with uefn_popup_press(hwnd, n), then build again."))
        }
        _ => {
            count_build("still_building", started.elapsed());
            return Ok(still_building(&place.root));
        }
    };
    let errors = int(&result["numErrors"]);
    at(step, "after_build");
    workflow::after_build().await;
    let mut scan_said = json!({});
    if !place.root.is_empty() && !place.folder {
        at(step, "scan");
        let left = scan_budget(started.elapsed());
        let complete = if stale_now(&api, &place).await?.is_empty() { true } else { scan_within_limit(&api, &place, false, left).await };
        at(step, "sync");
        let shown = sync(&api, &place.root, &place.slug).await?;
        let with = |name: &str| shown.iter().filter(|f| truthy(&f[name])).count();
        let flagged: Vec<&Value> = shown.iter().filter(|f| truthy(&f["errors"]) || truthy(&f["warnings"])).collect();
        scan_said = json!({"files": flagged, "files_checked": shown.len(), "with_errors": with("errors"), "with_warnings": with("warnings")});
        if !complete {
            scan_said["complete"] = json!(false);
            scan_said["unchecked"] = json!(stale_now(&api, &place).await?.into_iter().take(50).collect::<Vec<_>>());
        }
    }
    let mut payload = json!({"compile": result, "diagnostics": scan_said});
    if errors != 0 {
        let (hints, codes, files) = build_errors(&format!("{payload}\n{}", pystr(&workflow::status()["last_log"])));
        crate::tools_ext::verse_stats::record_compile(&codes, &files).await;
        payload["hints"] = hints.into();
        payload["next"] = json!("Load skill_read_subskill('verse','compile_errors'), fix each reported line, rebuild.");
        return Ok(payload);
    }
    let chat = who["conv_id"].as_str().unwrap_or_default();
    at(step, "level reload");
    if let Some(reloaded) = crate::bridge::save_first::reload_level_after_clean_build(chat).await {
        payload["level_reloaded"] = reloaded;
    }
    let mount = if place.root.is_empty() { String::new() } else { crate::panel_rest::editor_tools::mount_name(&place.root) };
    let name = mount.trim().trim_matches(['/', '\\']).to_string();
    let directory = if name.is_empty() { "/_Verse".to_string() } else { format!("/{name}/_Verse") };
    let params = json!({"directory": directory, "recursive": true, "limit": 40, "fields": ["path"]});
    at(step, "classes");
    payload["verse_classes"] = match crate::bridge::listener::listener().send(chat, "search_assets", &params, 15.0).await {
        Ok(found) => Some(found["assets"].clone()).filter(truthy).unwrap_or(json!([])),
        Err(failed) => json!({"unavailable": failed.message().chars().take(160).collect::<String>(), "directory": directory}),
    };
    payload["verse_directory"] = json!(directory);
    payload["next"] = json!(format!(
        "Compile OK — Verse device classes are spawnable now. If you were placing a device, continue: pick the asset_path from verse_classes (or \
         search_assets(search='<class_name>', directory='{directory}')). Never search /_Verse or /Game for a project Verse class. Then \
         spawn_actor(asset_path=..., location=..., label=..., folder=...) → wire_verse_device_ref per field. Do not stop after compiling and do not ask the user to build."
    ));
    Ok(payload)
}

async fn push_verse_tool(args: &Value, _who: &Value) -> Out {
    if let Some(away) = crate::panel_rest::editor_tools::uefn_on_pc() {
        return Ok(away);
    }
    let api = agent_app()?;
    if workflow_link(&api).await.is_err() {
        return Ok(json!({"ok": false, "error": WORKFLOW_NOT_CONNECTED}));
    }
    if workflow::status()["can_push_verse_changes"] != true {
        return Err("UEFN is not ready to push Verse changes. If the Session menu's VerseVM toggle is On, Verse Reload is disabled (UEFN 42.40): build \
                    Verse and restart the session instead, or turn the toggle Off."
            .into());
    }
    let verse_only = args.get("verse_only").is_none_or(|_| crate::tools::core::arg_bool(args, "verse_only"));
    let message = workflow::request(&api, "pushChanges", json!(verse_only), workflow::LIMIT).await?;
    Ok(json!({"message": pystr(&message), "status": workflow::status()}))
}

/// The editor's own verse-lsp checked one file: keep its result, and tell every window
/// (the Problems badge showed different counts per window otherwise).
pub async fn save_verse_file_cache(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let place = place(&api, &args).await?;
    if place.root.is_empty() {
        return Ok(json!({"ok": false, "error": "No project root set"}));
    }
    let rel = given(&args, "relative_path").trim().replace('\\', "/").trim_start_matches('/').to_string();
    let key = rel.to_lowercase();
    let said = |name: &str| args.get(name).cloned().unwrap_or(Value::Null);
    let result = json!({"path": key, "errors": int(&said("errors")), "warnings": int(&said("warnings")), "items": said("items").as_array().cloned().unwrap_or_default()});
    let mut files = stored(&api, &place.slug).await?;
    let (root, checked) = (place.root.clone(), result.clone());
    let kept = move || {
        let root = Path::new(&root);
        let stamp = diagnostics::fingerprint(&root.join(&rel)).filter(|_| root.join(&rel).is_file())?;
        files.insert(diagnostics::norm_key(&rel), diagnostics::entry(stamp, &checked));
        diagnostics::prune(root, &mut files);
        Some(files)
    };
    let Some(files) = tokio::task::spawn_blocking(kept).await.map_err(|stopped| stopped.to_string())? else {
        return Ok(json!({"ok": false, "error": "File not found"}));
    };
    // A write that fails leaves the old rows: the next check of the file writes them again.
    let store = api.repos.store().await.map_err(failed)?;
    let _ = misc::diag_replace(store, place.slug, files).await;
    api.publish(vec![json!({"type": "verse_diagnostics_sync", "files": [result], "replace": false, "project_root": place.root, "live": true})]);
    Ok(json!({"ok": true, "path": key}))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // the tests lay out an island and let time pass
mod tests {
    use std::time::Duration;

    #[test]
    fn a_failed_build_names_the_fix_and_only_the_files_with_errors() {
        use serde_json::json;
        // As UEFN answers it, beside the scan's list of every file.
        let said = json!({
            "compile": {"numErrors": 3, "messages": ["Content/Verse/HUD/score.verse(12,4, 12,9) : Script error 3506: Unknown identifier",
                        "Content/Verse/HUD/score.verse(20,1, 20,2) : Script error 3506: Unknown identifier",
                        "Content/Assets.digest.verse(1,1, 1,2) : Script error 9002: missing"]},
            "diagnostics": {"files": [{"path": "content/verse/player.verse", "errors": 0}]},
        });
        let (hints, codes, files) = super::build_errors(&said.to_string());
        assert_eq!((codes, files), (json!({"3506": 2, "9002": 1}), json!(["Content/Verse/HUD/score.verse"])));
        assert!(hints[0]["hint"].as_str().unwrap().starts_with("Unknown identifier/member: search_verse_digest"), "{hints:?}");
    }

    #[test]
    fn a_compile_answers_within_its_budget() {
        // A build that used its 120 s leaves the scan 30 s, not 90 s more.
        assert_eq!(super::scan_budget(Duration::from_secs(120)), Duration::from_secs(30));
        assert_eq!(super::scan_budget(Duration::from_secs(5)), super::AGENT_SCAN);
        assert_eq!(super::scan_budget(Duration::from_secs(200)), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_build_past_its_limit_says_which_step_it_was_on() {
        use serde_json::json;
        use std::sync::Mutex;
        let step = Mutex::new("connect");
        let hung = async {
            super::at(&step, "build");
            std::future::pending::<super::Out>().await
        };
        let out = super::within_limit(Duration::from_millis(50), &step, hung).await.unwrap();
        assert_eq!((out["status"].clone(), out["step"].clone(), out["next"].clone()), (json!("still_building"), json!("build"), json!(super::STILL_BUILDING)));
        let step = Mutex::new("connect");
        let slow_sync = async {
            super::at(&step, "sync");
            std::future::pending::<super::Out>().await
        };
        let out = super::within_limit(Duration::from_millis(50), &step, slow_sync).await.unwrap();
        assert!(out["next"].as_str().unwrap().contains("workspace_list_verse_errors") && out["step"] == "sync");
        let quick = super::within_limit(Duration::from_secs(5), &Mutex::new("connect"), async { Ok(json!({"ok": true})) }).await.unwrap();
        assert_eq!(quick, json!({"ok": true}));
        // The tool's own answer comes first; the MCP limit is the backstop.
        assert!(super::COMPILE_WHOLE.as_secs_f64() < crate::mcp::limits::VERSE_CALL_LIMIT_S);
    }

    type Counter = std::sync::Arc<std::sync::atomic::AtomicUsize>;
    type Build = std::pin::Pin<Box<dyn std::future::Future<Output = super::Out> + Send>>;

    /// A stand-in for UEFN's build: counts each time it is asked, answers after `ms`.
    fn uefn(calls: &Counter, ms: u64) -> impl Fn() -> Build {
        let calls = std::sync::Arc::clone(calls);
        move || {
            let calls = std::sync::Arc::clone(&calls);
            Box::pin(async move {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(serde_json::json!({"build": n, "numErrors": 0}))
            })
        }
    }

    async fn never(_since: std::time::SystemTime) -> bool {
        false
    }

    #[tokio::test]
    async fn two_calls_during_one_build_reach_uefn_once_and_both_get_its_result() {
        use std::sync::atomic::Ordering::SeqCst;
        let calls = Counter::default();
        let build = uefn(&calls, 100);
        let (first, second) = tokio::join!(super::joined_build("join-two", &build, never), super::joined_build("join-two", &build, never));
        assert_eq!(calls.load(SeqCst), 1);
        assert_eq!(first.unwrap(), serde_json::json!({"build": 1, "numErrors": 0}));
        assert_eq!(second.unwrap(), serde_json::json!({"build": 1, "numErrors": 0}));
        assert!(super::building_for("join-two").is_none());

        // A caller that stops waiting leaves the build running: the next call joins it.
        let late = Counter::default();
        let build = uefn(&late, 150);
        assert!(tokio::time::timeout(Duration::from_millis(20), super::joined_build("join-late", &build, never)).await.is_err());
        assert!(super::building_for("join-late").is_some());
        assert_eq!(super::joined_build("join-late", &build, never).await.unwrap()["build"], 1);
        assert_eq!(late.load(SeqCst), 1);
    }

    #[tokio::test]
    async fn a_different_island_builds_at_once() {
        let calls = Counter::default();
        let build = uefn(&calls, 200);
        let started = std::time::Instant::now();
        let (one, two) = tokio::join!(super::joined_build("island-one", &build, never), super::joined_build("island-two", &build, never));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_ne!(one.unwrap()["build"], two.unwrap()["build"]);
        assert!(started.elapsed() < Duration::from_millis(390), "the second island waited for the first");
    }

    #[tokio::test]
    async fn an_edit_during_a_build_is_built_once_more_and_only_for_the_calls_after_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = std::env::temp_dir().join(format!("ducky-verse-join-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Content")).unwrap();
        std::fs::write(dir.join("Content/game.verse"), "a").unwrap();
        let root = dir.to_string_lossy().into_owned();
        let changed = |since: std::time::SystemTime| {
            let root = root.clone();
            async move { super::verse_changed_since(std::path::Path::new(&root), since) }
        };
        let calls = Counter::default();
        let build = uefn(&calls, 200);
        let (island, build) = (root.as_str(), &build);
        let call_after = |wait: u64| async move {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            super::joined_build(island, build, changed).await
        };
        let edit = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            std::fs::write(dir.join("Content/game.verse"), "b").unwrap();
        };
        let (first, second, third, ()) = tokio::join!(call_after(0), call_after(110), call_after(130), edit);
        assert_eq!(calls.load(SeqCst), 2, "the running build, then one for both later calls");
        assert_eq!(first.unwrap()["build"], 1, "its files were saved before the build began");
        assert_eq!(second.unwrap()["build"], 2);
        assert_eq!(third.unwrap()["build"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn died() -> super::Out {
        panic!("this build dies on purpose")
    }

    /// Joined for good, it would leave the island without a build until a restart.
    #[tokio::test]
    async fn a_build_that_died_is_not_joined_again() {
        assert!(super::joined_build("join-dead", died, never).await.is_err());
        let calls = Counter::default();
        assert_eq!(super::joined_build("join-dead", uefn(&calls, 1), never).await.unwrap()["build"], 1);
    }

    /// A file saved while UEFN builds may not be in that build: its clean result must not
    /// clear the file's errors.
    #[test]
    fn a_build_counts_from_its_start() {
        let began = std::time::SystemTime::now();
        super::record_compile("counts-from-start", began, 0);
        let began_ns = began.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
        // The time is kept in seconds as a float: right to a few hundred ns.
        assert!((super::last_clean_build_ns("counts-from-start").unwrap() - began_ns).abs() < 10_000);
        super::record_compile("counts-from-start", began, 2);
        assert_eq!(super::last_clean_build_ns("counts-from-start"), None);
    }

    #[test]
    fn only_verse_sources_written_after_the_start_count_as_changed() {
        let dir = std::env::temp_dir().join(format!("ducky-verse-changed-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Content")).unwrap();
        std::fs::create_dir_all(dir.join("Digests/BuiltIn/Fortnite")).unwrap();
        std::fs::write(dir.join("Content/old.verse"), "a").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let since = std::time::SystemTime::now();
        std::thread::sleep(Duration::from_millis(30));
        assert!(!super::verse_changed_since(&dir, since));
        // UEFN rewrites its digests on every build; those are not the person's edits.
        std::fs::write(dir.join("Content/Assets.digest.verse"), "d").unwrap();
        std::fs::write(dir.join("Digests/BuiltIn/Fortnite/Fortnite.digest.verse"), "d").unwrap();
        std::fs::write(dir.join("Content/notes.txt"), "n").unwrap();
        assert!(!super::verse_changed_since(&dir, since));
        std::fs::write(dir.join("Content/new.verse"), "b").unwrap();
        assert!(super::verse_changed_since(&dir, since));
        assert!(!super::verse_changed_since(std::path::Path::new(""), since));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
