//! The agent tools for the person's project and UEFN's process
//! (`tools/panel/ducky_panel.py`, `frontend/ui_web/project_switch.py`,
//! `frontend/window_view.py`, `tools/core/uefn_windows.py`): status, the selected
//! project and its switch, launch / close / restart / wait for UEFN, and the private
//! version popup.
//!
//! An agent's launch, close or restart takes the editor lease and asks the person first
//! (`editor_gateway.call_editor_process`); each one is a line in the open project's
//! `crash-watch` memory.
//!
//! Under the tests (`DUCKY_TESTS_ISOLATED_APPDATA`) no process starts or stops: the
//! commands are recorded ([`super::os`]'s opener), and UEFN "runs" while the file
//! [`TEST_RUNNING`] is in the app data folder (its text `graceful`: it closes when asked).
//!
//! ponytail: the close is `taskkill` without `/F` (Windows posts WM_CLOSE to the
//! editor's windows, as Python does by hand), then `/F` after the wait.
//! ponytail: the stamp in `crash-watch` is UTC (Python writes local time).
//! Under Proton or Wine (Linux) the editor starts through its prefix (`verse_editor::proton`,
//! `tools/uefn/proton.py`), is found by its argv[0] in `/proc`, and closes on SIGTERM, then
//! SIGKILL.
//! ponytail: Linux has no window-manager close first (Python's X11 close), so a close there
//! never presses Save.
//! ponytail: no `uefn_memory`, plugin rows or linked-PC device list in the answers.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::api::project_paths::{has_uefnproject, normalize, project_root_path, project_slug, Known, FOLDER, UEFN};
use crate::api::Api;
use crate::bridge::listener::listener;
use crate::bridge::{deploy, gateway, island_host, save_first, status};
use crate::mcp::nested::EPIC_MCP_DEFAULT_URL;
use crate::store::pyjson::{pystr, repr, truthy};
use crate::tools::core::{arg_bool, arg_str, error, text, tool_json};
use crate::tools::panel::ask;
use crate::tools::panel::permission::{allows_everything, Kv};
use crate::tools::{Called, Run};
use crate::verse_editor::{island_watch, proton};

type Out = Result<Value, String>;
type Fields = Map<String, Value>;

pub const TEST_RUNNING: &str = "test_uefn_running";
const EDITOR_EXE: &str = "UnrealEditorFortnite.exe";
const SHIPPING_EXE: &str = "UnrealEditorFortnite-Win64-Shipping.exe";
const NOT_FOUND: &str = "Unreal Editor for Fortnite not found. Install UEFN from the Epic Games Launcher.";
const UEFN_ON_PC: &str = "UEFN runs on Windows. Open your PC’s Ducky (Duckies → your PC) and run it there.";
const CLOSE_WAIT_S: f64 = 30.0;
const READY_CAP_S: f64 = 300.0;
const RESERVED_MOUNTS: [&str; 3] = ["temp", "game", "engine"];
const CRASH_WATCH: &str = "crash-watch";
const SUCCESS_TITLE: &str = "Private version has been created";
const CLICK_CACHE: &str = "uefn_publish_clicks.json";

fn testing() -> bool {
    std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some()
}

/// Epic's MCP; a test's own dead port instead, never a running UEFN's.
fn epic_url() -> String {
    let test = std::env::var("DUCKY_TESTS_EPIC_MCP_URL").ok().filter(|_| testing());
    test.unwrap_or_else(|| EPIC_MCP_DEFAULT_URL.to_string())
}

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

fn answered(tool: &str, args: &Value, out: Out) -> Value {
    match out {
        Ok(value) => text(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            })
        }) as Run)
    };
}

/// Register: these tools, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    let mut table = HashMap::from([
        tool!("ducky_get_status", get_status),
        tool!("ducky_get_local_project", get_local_project),
        tool!("ducky_set_project", set_project),
        tool!("ducky_sync_project_to_uefn", sync_project_to_uefn),
        tool!("ducky_launch_uefn", launch_tool),
        tool!("ducky_close_uefn", close_tool),
        tool!("ducky_restart_uefn", restart_tool),
        tool!("ducky_wait_uefn_ready", wait_tool),
    ]);
    // Its answer carries the popup's picture, so it shapes its own result.
    table.insert("ducky_publish_private_version", |args: Value, _who: Value| -> Called { Box::pin(publish_private_version(args)) });
    table
}

/// A float argument as pydantic takes it, else `default`.
fn arg_f64(args: &Value, name: &str, default: f64) -> f64 {
    match args.get(name) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => default,
    }
}

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

async fn settings_of(api: &Api) -> Fields {
    match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Fields::new(),
    }
}

fn selected(settings: &Fields) -> String {
    settings.get("uefn_project_root").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

// ------------------------------------------------------------------ island names
// ponytail: copies of `project_paths::island_mount_name` and `chats::tools::flavor`,
// private there (see the hand-off).

#[allow(clippy::disallowed_methods)] // reads a few files: called inside spawn_blocking
fn read_uefnproject(root: &Path) -> Value {
    let mut found: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("uefnproject"))).collect();
    found.sort();
    let bytes = found.first().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).unwrap_or_default()
}

#[allow(clippy::disallowed_methods)]
fn uplugin_stems(root: &Path) -> Vec<String> {
    let stems = |dir: &Path| {
        let mut out: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("uplugin"))).collect();
        out.sort();
        out.into_iter().filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned())).collect::<Vec<_>>()
    };
    let mut plugins: Vec<PathBuf> = std::fs::read_dir(root.join("Plugins")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    plugins.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    let mut out = stems(root);
    out.extend(plugins.iter().flat_map(|dir| stems(dir)));
    out
}

fn base_of(root: &str) -> PathBuf {
    project_root_path(root).unwrap_or_else(|_| PathBuf::from(root))
}

/// `island_mount_name`: the root plugin, else the first `.uplugin`, else the folder.
pub fn mount_name(root: &str) -> String {
    if root.trim().is_empty() {
        return String::new();
    }
    let base = base_of(root.trim());
    let project = read_uefnproject(&base);
    let plugins: Vec<&Value> = project["plugins"].as_array().into_iter().flatten().filter(|p| truthy(&p["name"])).collect();
    let plugin = plugins.iter().find(|p| truthy(&p["bIsRoot"])).or(plugins.first()).map(|p| pystr(&p["name"]).trim().to_string());
    plugin.or_else(|| uplugin_stems(&base).into_iter().next()).unwrap_or_else(|| base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

/// `is_island_identity` on a project row's path (resolved to its island folder).
fn is_identity(root: &str, mount: &str) -> bool {
    !root.trim().is_empty() && status::is_island_identity(&base_of(root.trim()), mount)
}

#[allow(clippy::disallowed_methods)]
fn flavor(known: &Known, root: &str) -> &'static str {
    if root.trim().is_empty() {
        return "";
    }
    if known.kind(root) == UEFN {
        return UEFN;
    }
    let path = Path::new(root);
    let names: Vec<String> = std::fs::read_dir(path).into_iter().flatten().flatten().filter(|e| e.path().is_file()).map(|e| e.file_name().to_string_lossy().to_lowercase()).collect();
    let ends = |suffix: &str| names.iter().any(|name| name.ends_with(suffix));
    let markers = ["default.project.json", "wally.toml", "aftman.toml", "rokit.toml", "foreman.toml"];
    if markers.iter().any(|m| path.join(m).is_file()) || ends(".rbxl") || ends(".rbxlx") {
        "roblox"
    } else if ends(".uproject") {
        "unreal"
    } else if path.join("Assets").is_dir() && path.join("ProjectSettings").is_dir() {
        "unity"
    } else if path.join("project.godot").is_file() {
        "godot"
    } else {
        "folder"
    }
}

fn display_name(root: &str) -> String {
    let raw = root.trim();
    if raw.is_empty() {
        return "No project".into();
    }
    Path::new(raw).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| raw.to_string())
}

/// `get_panel_project_info` for `root` (already normalized).
fn info_for(known: &Known, root: &str) -> Value {
    let kind = known.kind(root);
    json!({
        "path": root,
        "name": display_name(root),
        "slug": project_slug(root),
        "kind": kind,
        "content_root": if kind == FOLDER { "." } else { "Content" },
        "mount": if root.is_empty() || kind != UEFN { String::new() } else { mount_name(root) },
        "flavor": flavor(known, root),
    })
}

/// The panel's project info and every known project's row, read off the runtime.
async fn projects(api: &Api) -> Result<(Value, Vec<Value>), String> {
    // ponytail: `project_files::known` is private to `api`; this is its read.
    use crate::store::projects as rows;
    let current = selected(&settings_of(api).await);
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let mut known = Known {
        kinds: rows::kinds(store).await.map_err(|e| e.0)?.into_iter().collect(),
        opened: rows::opened_rows(store).await.map_err(|e| e.0)?.into_iter().map(|(path, _opened)| path).collect(),
        removed: rows::removed_paths(store).await.map_err(|e| e.0)?,
        ..Known::default()
    };
    tokio::task::spawn_blocking(move || {
        known.documents = crate::api::project_paths::documents_dir();
        let current = normalize(&current);
        let mut seen: Vec<String> = Vec::new();
        let mut rows = Vec::new();
        for path in known.roots() {
            let norm = normalize(&path);
            if norm.is_empty() || seen.contains(&norm) {
                continue;
            }
            rows.push(info_for(&known, &norm));
            seen.push(norm);
        }
        if !current.is_empty() && !seen.contains(&current) {
            rows.insert(0, info_for(&known, &current));
        }
        (info_for(&known, &current), rows)
    })
    .await
    .map_err(|stopped| stopped.to_string())
}

// ------------------------------------------------------------------ status and project

async fn get_status(_args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let root = selected(&settings_of(&api).await);
    // The plugins' rows as the header has them (`ducky_panel.py` attached them too).
    let mut result = status::with_plugin_rows(status::fetch(&root, &epic_url()).await);
    result["next_step"] = status::next_step(&result).into();
    let updates = island_watch::for_agents(&api).await;
    if truthy(&updates) {
        result["island_updates"] = updates;
    }
    let locks = island_watch::locks_for_agents(&api, 20).await;
    if truthy(&locks) {
        result["island_locks"] = locks;
    }
    Ok(result)
}

async fn get_local_project(_args: &Value, _who: &Value) -> Out {
    let api = app()?;
    Ok(projects(&api).await?.0)
}

/// `resolve_panel_project_ref`.
fn resolve_ref(rows: &[Value], path: &str, name: &str) -> Result<String, String> {
    if !path.trim().is_empty() {
        let norm = normalize(path.trim());
        return if norm.is_empty() { Err(format!("Invalid project path: {}", repr(&json!(path)))) } else { Ok(norm) };
    }
    let key = name.trim().to_lowercase();
    if key.is_empty() {
        return Err("Provide path or name".into());
    }
    let file = |c: &str| Path::new(c).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    for row in rows {
        for candidate in ["path", "name", "slug"].map(|k| pystr(&row[k])) {
            if !candidate.is_empty() && (candidate.to_lowercase() == key || file(&candidate) == key) {
                return Ok(pystr(&row["path"]));
            }
        }
    }
    rows.iter()
        .find(|row| row["kind"] == UEFN && is_identity(&pystr(&row["path"]), name.trim()))
        .map(|row| pystr(&row["path"]))
        .ok_or_else(|| format!("Unknown project {} — call ducky_list_projects for recent paths", repr(&json!(name))))
}

/// Islands whose one-time deploy ran in this process (`_deployed_roots`).
static DEPLOYED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// `switch_panel_project(path=…, push_ui=True)`: the selected project becomes `resolved`
/// ("" clears it), the windows hear it, and an island gets its one-time deploy.
async fn switch_to(api: &Api, resolved: &str) -> Out {
    let (root, kind) = if resolved.is_empty() {
        (String::new(), String::new())
    } else {
        let root = project_root_path(resolved)?;
        let kind = if has_uefnproject(&root) { UEFN } else { FOLDER };
        (root.to_string_lossy().into_owned(), kind.to_string())
    };
    let settings = api.repos.settings().await.map_err(|e| e.0)?;
    settings.save_fields(Fields::from_iter([("uefn_project_root".to_string(), json!(root))]), Fields::new(), None).await.map_err(|e| e.0)?;
    if !root.is_empty() {
        let store = api.repos.store().await.map_err(|e| e.0)?;
        let open = crate::store::projects::Open { slug: project_slug(&normalize(&root)), path: normalize(&root), name: String::new(), when: None, kind: kind.clone() };
        let _ = crate::store::projects::touch(store, open).await;
    }
    status::forget_project();
    let info = projects(api).await?.0;
    api.publish(vec![json!({"type": "project_changed", "project": info})]);
    let path = pystr(&info["path"]);
    let first = !path.is_empty() && has_uefnproject(Path::new(&path)) && DEPLOYED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(path.clone());
    if first {
        let known = deploy::known_roots(api).await;
        let island = deploy::resolve_root(Path::new(&path))?;
        let port = listener().port();
        let done = tokio::task::spawn_blocking(move || deploy::deploy_listener(&island, port, true, &known)).await.map_err(|e| e.to_string())?;
        if let Err(failed) = done {
            DEPLOYED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).remove(&path);
            crate::api::reports::record_error(api, "deploy", &format!("Deploy failed for {path}: {failed}")).await;
        }
    }
    Ok(info)
}

async fn set_project(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let (path, name) = (arg_str(args, "path"), arg_str(args, "name"));
    let resolved = if path.trim().is_empty() && name.trim().is_empty() { String::new() } else { resolve_ref(&projects(&api).await?.1, &path, &name)? };
    switch_to(&api, &resolved).await
}

async fn sync_project_to_uefn(_args: &Value, who: &Value) -> Out {
    let api = app()?;
    let chat = who["conv_id"].as_str().unwrap_or_default();
    let info = listener().send(chat, "get_project_info", &json!({}), 5.0).await.unwrap_or(Value::Null);
    let mut live = info["project_name"].as_str().unwrap_or_default().trim().to_string();
    if RESERVED_MOUNTS.contains(&live.to_lowercase().as_str()) {
        live.clear();
    }
    if live.is_empty() {
        return Err("Could not read the live UEFN project — is an island map open in UEFN? Ask the user to open the island (ducky_ask_user), then end the turn.".into());
    }
    let island_dir = info["island_dir"].as_str().map(normalize).unwrap_or_default();
    let (current, rows) = projects(&api).await?;
    let (dir, name) = (island_dir.clone(), live.clone());
    let is_live = move |path: &str| !path.is_empty() && ((!dir.is_empty() && status::same_or_nested(&dir, &normalize(path))) || is_identity(path, &name));
    if current["kind"] == UEFN && is_live(&pystr(&current["path"])) {
        return Ok(json!({"status": "already_synced", "project": current, "uefn_project": live}));
    }
    if let Some(row) = rows.iter().find(|row| row["kind"] == UEFN && is_live(&pystr(&row["path"]))) {
        let info = switch_to(&api, &pystr(&row["path"])).await?;
        return Ok(json!({"status": "switched", "project": info, "uefn_project": live}));
    }
    let checked: Vec<String> = rows
        .iter()
        .filter(|row| row["kind"] == UEFN)
        .map(|row| format!("{} (mount {})", pystr(&row["name"]), Some(pystr(&row["mount"])).filter(|m| !m.is_empty()).unwrap_or_else(|| pystr(&row["name"]))))
        .collect();
    let checked = if checked.is_empty() { "none".to_string() } else { checked.join(", ") };
    let panel = Some(pystr(&current["name"])).filter(|n| !n.is_empty()).unwrap_or_else(|| "the panel project".into());
    Err(format!(
        "UEFN has island mount {} open. None of the panel's recent islands declares that mount in its .uefnproject (checked: {checked}). Needs the user: \
         call ducky_ask_user once with two options — open {panel} in UEFN, or add the island folder UEFN has open via Add project… in the header dropdown — then end the \
         turn. Do not call ducky_sync_project_to_uefn, ducky_set_project, ducky_list_projects or ducky_get_status again this turn; nothing changes until the user acts.",
        repr(&json!(live))
    ))
}

// ------------------------------------------------------------------ UEFN's process

/// `uefn_on_pc`: None where UEFN can run here.
pub fn uefn_on_pc() -> Option<Value> {
    cfg!(target_os = "macos").then(|| json!({"ok": false, "error": UEFN_ON_PC, "open_remote": []}))
}

/// `shlex.split(posix=False)`: words split on blanks, a quoted part kept with its quotes.
fn split_words(line: &str) -> Vec<String> {
    let (mut out, mut word, mut quote) = (Vec::new(), String::new(), None::<char>);
    for c in line.chars() {
        match quote {
            Some(q) if c == q => {
                word.push(c);
                quote = None;
            }
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => {
                word.push(c);
                quote = Some(c);
            }
            None if c.is_whitespace() => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            None => word.push(c),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// `fortnite_studio_launch_from_item`: Fortnite Studio's exe and arguments from one Epic
/// `.item`, never the game client's.
pub fn studio_from_item(raw: &str) -> Option<(String, Vec<String>)> {
    let data: Value = serde_json::from_str(raw).ok().filter(Value::is_object)?;
    let app = pystr(&data["AppName"]);
    let display = pystr(&data["DisplayName"]).to_lowercase();
    if app != "Fortnite_Studio" && !display.contains("unreal editor for fortnite") {
        return None;
    }
    let loc = data["InstallLocation"].as_str().unwrap_or_default().trim().to_string();
    let rel = data["LaunchExecutable"].as_str().unwrap_or_default().replace('/', std::path::MAIN_SEPARATOR_STR).trim().to_string();
    if loc.is_empty() || rel.is_empty() {
        return None;
    }
    let extra = split_words(data["LaunchCommand"].as_str().unwrap_or_default());
    // `str(Path(loc) / rel)`: Windows paths print with backslashes only.
    let full = Path::new(&loc).join(rel).to_string_lossy().into_owned();
    Some((if cfg!(windows) { full.replace('/', "\\") } else { full }, extra))
}

/// `fortnite_roots_from_launcher_dat`.
pub fn roots_from_launcher_dat(raw: &str) -> Vec<String> {
    let data: Value = serde_json::from_str(raw).unwrap_or_default();
    data["InstallationList"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.is_object())
        .filter_map(|item| {
            let loc = item["InstallLocation"].as_str().unwrap_or_default().trim().to_string();
            let blob = format!("{} {} {loc}", pystr(&item["AppName"]), pystr(&item["ArtifactId"])).to_lowercase();
            (!loc.is_empty() && blob.contains("fortnite")).then_some(loc)
        })
        .collect()
}

fn env_dir(name: &str, default: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).filter(|v| !v.is_empty()).map(|v| v.to_string_lossy().into_owned()).unwrap_or_else(|| default.into()))
}

/// `uefn_editor_launch`: Studio's shipping exe and Epic's arguments, else the editor exe
/// of a Fortnite install.
#[allow(clippy::disallowed_methods)] // reads a few launcher files: runs inside spawn_blocking
pub fn editor_launch() -> Result<(String, Vec<String>), String> {
    editor_launch_in(&env_dir("PROGRAMDATA", r"C:\ProgramData"), &env_dir("PROGRAMFILES", r"C:\Program Files"))
}

/// [`editor_launch`] with `ProgramData` and `Program Files` at `data` and `files`.
#[allow(clippy::disallowed_methods)]
pub fn editor_launch_in(data: &Path, files: &Path) -> Result<(String, Vec<String>), String> {
    let manifests = data.join("Epic").join("EpicGamesLauncher").join("Data").join("Manifests");
    let mut items: Vec<PathBuf> = std::fs::read_dir(&manifests).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "item")).collect();
    items.sort();
    for item in items {
        let Ok(raw) = std::fs::read_to_string(&item) else { continue };
        if let Some((exe, extra)) = studio_from_item(&raw).filter(|(exe, _)| Path::new(exe).is_file()) {
            return Ok((exe, extra));
        }
    }
    let mut roots = vec![files.join("Epic Games").join("Fortnite").to_string_lossy().into_owned()];
    for dat in [data.join("Epic").join("UnrealEngineLauncher").join("LauncherInstalled.dat"), data.join("Epic").join("EpicGamesLauncher").join("Data").join("LauncherInstalled.dat")] {
        if let Ok(raw) = std::fs::read_to_string(dat) {
            roots.extend(roots_from_launcher_dat(&raw));
        }
    }
    let mut seen = HashSet::new();
    for loc in roots {
        if !seen.insert(loc.to_lowercase()) {
            continue;
        }
        let root = Path::new(&loc);
        for rel in [root.join("FortniteGame").join("Binaries").join("Win64").join(SHIPPING_EXE), root.join("Engine").join("Binaries").join("Win64").join(EDITOR_EXE)] {
            if rel.is_file() {
                return Ok((rel.to_string_lossy().into_owned(), Vec::new()));
            }
        }
    }
    Err(NOT_FOUND.into())
}

/// `uefnproject_path`: the island's `.uefnproject` (`root` a folder or the file itself).
#[allow(clippy::disallowed_methods)]
pub fn uefnproject_path(root: &str) -> Result<PathBuf, String> {
    if root.trim().is_empty() {
        return Err("No project selected".into());
    }
    let p = PathBuf::from(root.trim());
    if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("uefnproject")) {
        return Ok(p);
    }
    if p.is_dir() {
        let mut found: Vec<PathBuf> = std::fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()).filter(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("uefnproject"))).collect();
        found.sort();
        if let Some(first) = found.into_iter().next() {
            return Ok(first);
        }
    }
    Err(format!("No .uefnproject in {}", p.display()))
}

/// `launch_uefn_cmd`.
pub fn launch_argv(exe: &str, project: Option<&Path>, extra: &[String]) -> Vec<String> {
    let mut argv = vec![exe.to_string()];
    argv.extend(extra.iter().filter(|a| !a.trim().is_empty()).cloned());
    if let Some(project) = project {
        argv.push(format!("-ValkyrieProject={}", project.display()));
    }
    argv
}

fn test_marker() -> PathBuf {
    crate::app_data_dir().join(TEST_RUNNING)
}

/// Start `argv` detached from Ducky, in the exe's folder.
fn start(argv: Vec<String>) -> bool {
    if testing() {
        return super::os::launch(argv, None);
    }
    let Some((exe, rest)) = argv.split_first() else { return false };
    let mut command = std::process::Command::new(exe);
    command.args(rest).current_dir(Path::new(exe).parent().unwrap_or(Path::new(".")));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[allow(clippy::disallowed_methods)] // a spawn that is never waited on
    let started = command.spawn().is_ok();
    started
}

/// A Windows tool run to its end with no window; its output.
fn quiet(argv: &[&str]) -> String {
    if testing() {
        super::os::launch(argv.iter().map(|a| a.to_string()).collect(), None);
        return String::new();
    }
    let mut command = std::process::Command::new(argv[0]);
    command.args(&argv[1..]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[allow(clippy::disallowed_methods)] // tasklist / taskkill: short; runs inside spawn_blocking
    let out = command.output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// `_uefn_running`: either editor image is in the process list.
#[allow(clippy::disallowed_methods)]
pub fn uefn_running() -> bool {
    if testing() {
        return test_marker().is_file();
    }
    if cfg!(target_os = "linux") {
        return !proton::uefn_pids(Path::new("/proc")).is_empty();
    }
    if !cfg!(windows) {
        return false;
    }
    [SHIPPING_EXE, EDITOR_EXE].iter().any(|image| {
        let filter = format!("IMAGENAME eq {image}");
        quiet(&["tasklist", "/FI", filter.as_str(), "/NH", "/FO", "CSV"]).to_lowercase().contains(&image.to_lowercase())
    })
}

/// Ask UEFN to close (its windows get WM_CLOSE); false when it is not running.
#[allow(clippy::disallowed_methods)]
fn request_close() -> bool {
    if !uefn_running() || (cfg!(target_os = "linux") && !testing()) {
        return false;
    }
    quiet(&["taskkill", "/IM", SHIPPING_EXE, "/IM", EDITOR_EXE]);
    if testing() && std::fs::read_to_string(test_marker()).is_ok_and(|said| said.trim() == "graceful") {
        let _ = std::fs::remove_file(test_marker());
    }
    true
}

/// `_kill_uefn_editor`: true when a running UEFN is gone after `taskkill /F`.
#[allow(clippy::disallowed_methods)]
fn kill() -> bool {
    if cfg!(target_os = "linux") && !testing() {
        return kill_in_prefix();
    }
    if !cfg!(windows) && !testing() {
        return false;
    }
    let was = uefn_running();
    quiet(&["taskkill", "/IM", SHIPPING_EXE, "/IM", EDITOR_EXE, "/F"]);
    if testing() {
        let _ = std::fs::remove_file(test_marker());
    }
    was && !uefn_running()
}

/// `proton._kill`: SIGTERM to the editor, SIGKILL after 5 s; true when it is gone.
#[allow(clippy::disallowed_methods)] // waits on kill's blocking thread, never on an async worker
fn kill_in_prefix() -> bool {
    if !uefn_running() {
        return false;
    }
    let gone_within = |limit: Duration| {
        let begun = Instant::now();
        while begun.elapsed() < limit {
            if !uefn_running() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        !uefn_running()
    };
    signal_editor(SIGTERM);
    if gone_within(Duration::from_secs(5)) {
        return true;
    }
    signal_editor(SIGKILL);
    gone_within(Duration::from_secs(5))
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

#[cfg(unix)]
fn signal_editor(signum: i32) {
    extern "C" {
        #[link_name = "kill"]
        fn send_signal(pid: i32, signum: i32) -> i32;
    }
    for pid in proton::uefn_pids(Path::new("/proc")) {
        unsafe {
            let _ = send_signal(pid, signum);
        }
    }
}

#[cfg(not(unix))]
fn signal_editor(_signum: i32) {}

/// `proton.launch_uefn_project`'s start line for `root` under `home`'s prefix: the command,
/// its extra environment, the folder it runs in (the editor's), and the answer.
#[allow(clippy::disallowed_methods)] // reads the prefix's files: runs inside spawn_blocking
fn proton_launch(home: &Path, root: &str) -> Result<(Vec<String>, Vec<(String, String)>, PathBuf, Value), String> {
    let pre = proton::find_prefix(home)?;
    let path = uefnproject_path(root)?;
    let (command, env) = proton::launch_command(&pre, Some(&path));
    let answer = json!({"ok": true, "exe": pre.exe.to_string_lossy(), "path": path.to_string_lossy(), "prefix": pre.pfx.to_string_lossy(), "command": command});
    Ok((command, env, pre.exe.parent().map(Path::to_path_buf).unwrap_or_default(), answer))
}

/// Start `command` in the prefix, detached in its own session as Python's
/// `start_new_session`, so closing Ducky never takes UEFN with it.
fn start_in_prefix(command: Vec<String>, env: Vec<(String, String)>, cwd: &Path) -> bool {
    if testing() {
        return super::os::launch(command, None);
    }
    let Some((program, rest)) = command.split_first() else { return false };
    let mut process = std::process::Command::new(program);
    process.args(rest).envs(env).current_dir(cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.process_group(0);
    }
    #[allow(clippy::disallowed_methods)] // a spawn that is never waited on
    let started = process.spawn().is_ok();
    started
}

fn close_wait() -> f64 {
    let test = std::env::var("DUCKY_TESTS_UEFN_CLOSE_WAIT_S").ok().filter(|_| testing()).and_then(|s| s.parse().ok());
    test.unwrap_or(CLOSE_WAIT_S)
}

/// `close_uefn`: WM_CLOSE and Save pressed while it closes; `taskkill /F` if it is still
/// up after the wait.
pub async fn close_uefn() -> Value {
    if let Some(away) = uefn_on_pc() {
        return away;
    }
    let asked = tokio::task::spawn_blocking(request_close).await.unwrap_or(false);
    if asked {
        let limit = Duration::from_secs_f64(close_wait());
        let gone = save_first::with_save_watchdog(async {
            let begun = Instant::now();
            loop {
                if !tokio::task::spawn_blocking(uefn_running).await.unwrap_or(true) {
                    return true;
                }
                if begun.elapsed() >= limit {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        })
        .await;
        if gone {
            return json!({"ok": true, "graceful": true, "killed": false});
        }
    }
    json!({"ok": true, "graceful": false, "killed": tokio::task::spawn_blocking(kill).await.unwrap_or(false)})
}

/// `launch_uefn_project`: UEFN opened on `root`'s island (the selected one for None).
pub async fn launch_uefn_project(api: &Api, root: Option<String>) -> Out {
    if let Some(away) = uefn_on_pc() {
        return Ok(away);
    }
    let root = match root {
        Some(root) => root,
        None => selected(&settings_of(api).await),
    };
    if cfg!(target_os = "linux") && !testing() {
        return tokio::task::spawn_blocking(move || {
            let (command, env, cwd, answer) = proton_launch(&proton::home(), &root)?;
            start_in_prefix(command, env, &cwd);
            Ok(answer)
        })
        .await
        .map_err(|e| e.to_string())?;
    }
    tokio::task::spawn_blocking(move || {
        let (exe, extra) = editor_launch()?;
        let path = uefnproject_path(&root)?;
        start(launch_argv(&exe, Some(&path), &extra));
        Ok(json!({"ok": true, "exe": exe, "path": path.to_string_lossy()}))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `wait_uefn_ready`: the listener answers health and the open island matches.
pub async fn wait_uefn_ready(api: &Api, timeout: f64, root: Option<&str>) -> Value {
    if let Some(mut away) = uefn_on_pc() {
        away["seconds"] = json!(0.0);
        away["project_name"] = json!("");
        away["project_match"] = json!(false);
        return away;
    }
    let cap = timeout.clamp(1.0, READY_CAP_S);
    let started = Instant::now();
    let selected_root = match root.filter(|r| !r.trim().is_empty()) {
        Some(root) => match uefnproject_path(root) {
            Ok(file) => file.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            Err(exc) => return json!({"ok": false, "error": format!("Not a UEFN island: {exc}"), "seconds": 0.0, "project_name": "", "project_match": false}),
        },
        None => selected(&settings_of(api).await),
    };
    let seconds = |at: Instant| (at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    let mut last = String::new();
    while started.elapsed().as_secs_f64() < cap {
        let now = status::fetch(&selected_root, &epic_url()).await;
        if now["online"] == true {
            let name = pystr(&now["uefn_project_name"]);
            last = name.clone();
            if now["project_match"] != false && (!name.is_empty() || selected_root.is_empty()) {
                return json!({"ok": true, "seconds": seconds(started), "project_name": name, "project_match": true});
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let mut error = "timed out waiting for UEFN".to_string();
    if !last.is_empty() && !selected_root.is_empty() {
        let folder = Path::new(&selected_root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let expected = Some(mount_name(&selected_root)).filter(|m| !m.is_empty()).unwrap_or_else(|| folder.clone());
        error = format!("timed out waiting for UEFN: it reports island {} open, but the panel project {folder} is mounted as {}", repr(&json!(last)), repr(&json!(expected)));
    }
    json!({"ok": false, "error": error, "seconds": seconds(started), "project_name": last, "project_match": false})
}

/// `restart_uefn_project(root, wait=True, timeout)`.
pub async fn restart_uefn_project(api: &Api, root: Option<String>, timeout: f64) -> Out {
    if let Some(away) = uefn_on_pc() {
        return Ok(away);
    }
    let closed = close_uefn().await;
    let mut out = launch_uefn_project(api, root.clone()).await?;
    out["killed"] = json!(closed["killed"] == true);
    out["graceful"] = json!(closed["graceful"] == true);
    let ready = wait_uefn_ready(api, timeout, root.as_deref()).await;
    out["ready"] = ready.clone();
    if ready["ok"] != true {
        out["ok"] = json!(false);
        out["error"] = Some(ready["error"].clone()).filter(truthy).unwrap_or_else(|| json!("UEFN did not come online"));
    }
    Ok(out)
}

// ------------------------------------------------------------------ the gateway

fn verb(op: &str) -> &str {
    match op {
        "ducky_restart_uefn" => "restart",
        "ducky_launch_uefn" => "launch",
        "ducky_close_uefn" => "close",
        other => other,
    }
}

/// `_ask_person`: the person's yes on a card in the agent's chat; a chat that allows
/// everything already said yes. The card goes through the windows' question broker, the
/// one the panel answers (a card kept anywhere else is never answered).
async fn ask_person(api: &Api, chat: &str, verb: &str, reason: &str) -> bool {
    let (kv, conv) = (Kv::open().await, chat.to_string());
    if tokio::task::spawn_blocking(move || allows_everything(&kv, &conv)).await.unwrap_or(false) {
        return true;
    }
    let why = if reason.is_empty() { " (no reason given)".to_string() } else { format!(": {reason}") };
    let mut title: Vec<char> = verb.chars().collect();
    if let Some(first) = title.first_mut() {
        *first = first.to_ascii_uppercase();
    }
    let question = json!({
        "id": "editor_process",
        "prompt": format!("{chat} wants to {verb} UEFN{why}. Allow it?"),
        "options": [{"id": "yes", "label": format!("Yes, {verb} UEFN")}, {"id": "no", "label": "No, leave UEFN as it is"}],
        "allow_multiple": false, "allow_free_text": false, "required": true,
    });
    let title = format!("{} UEFN?", title.into_iter().collect::<String>());
    let said = ask::ask(api, ask::normalize(&json!([question])).unwrap_or_default(), &title, chat).await;
    !truthy(&said["error"]) && !truthy(&said["skipped_all"]) && said["answers"]["editor_process"]["selected"].as_array().is_some_and(|p| p.iter().any(|id| id == "yes"))
}

async fn crash_watch(api: &Api, line: &str) {
    if let Ok(store) = api.repos.store().await {
        let _ = crate::skills::memory::append_entry(store, CRASH_WATCH, line, "editor gateway", "", "").await;
    }
}

/// `call_editor_process`: an agent's call takes the lease and waits for the person's yes;
/// the person's own call runs at once. Refused: `{ok: false, cancelled: true, error}`.
async fn through_gateway(api: &Api, who: &Value, op: &str, reason: &str) -> Result<Option<Value>, String> {
    let chat = who["conv_id"].as_str().unwrap_or_default();
    let verb = verb(op);
    let day = now_s() as u64 % 86_400;
    let stamp = format!("{:02}:{:02}", day / 3600, day % 3600 / 60);
    let by = if chat.is_empty() { "the person".to_string() } else { chat.chars().take(8).collect() };
    let head = if reason.is_empty() { format!("{stamp} {verb} asked by {by}") } else { format!("{stamp} {verb} asked by {by}: {}", repr(&json!(reason))) };
    if chat.is_empty() {
        crash_watch(api, &format!("{head} -> by the person")).await;
        return Ok(None);
    }
    gateway::take_lease(chat, op).await?;
    if !ask_person(api, chat, verb, reason).await {
        crash_watch(api, &format!("{head} -> person said no (or did not answer)")).await;
        let error = format!("`{op}` cancelled: the person did not allow it. UEFN was left as it is. Do not ask again for the same reason; carry on with work that does not need it.");
        return Ok(Some(json!({"ok": false, "cancelled": true, "error": error})));
    }
    crash_watch(api, &format!("{head} -> person said yes")).await;
    Ok(None)
}

/// `_island_arg`: None for the selected island, a path as given, else a known project's
/// root by its name, slug, path or content mount.
async fn island_arg(api: &Api, project: &str) -> Result<Option<String>, String> {
    let key = project.trim();
    if key.is_empty() {
        return Ok(None);
    }
    if Path::new(key).exists() {
        return Ok(Some(key.to_string()));
    }
    resolve_root_arg(api, key).await.map(Some)
}

/// `_resolve_project_root_arg`.
async fn resolve_root_arg(api: &Api, key: &str) -> Result<String, String> {
    let rows = projects(api).await?.1;
    let (low, norm) = (key.to_lowercase(), normalize(key).to_lowercase());
    for row in &rows {
        let path = pystr(&row["path"]);
        if (!norm.is_empty() && path.to_lowercase() == norm) || pystr(&row["name"]).trim().to_lowercase() == low || pystr(&row["slug"]).to_lowercase() == low {
            return Ok(path);
        }
    }
    if let Some(row) = rows.iter().find(|row| row["kind"] == UEFN && is_identity(&pystr(&row["path"]), key)) {
        return Ok(pystr(&row["path"]));
    }
    let names: Vec<String> = rows.iter().map(|row| pystr(&row["name"])).collect();
    let names = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
    Err(format!("Unknown project {}. Known projects: {names} — see ducky_list_projects.", repr(&json!(key))))
}

async fn launch_tool(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let island = island_arg(&api, &arg_str(args, "project")).await?;
    if let Some(refused) = through_gateway(&api, who, "ducky_launch_uefn", &arg_str(args, "reason")).await? {
        return Ok(refused);
    }
    launch_uefn_project(&api, island).await
}

async fn close_tool(args: &Value, who: &Value) -> Out {
    let api = app()?;
    if let Some(refused) = through_gateway(&api, who, "ducky_close_uefn", &arg_str(args, "reason")).await? {
        return Ok(refused);
    }
    Ok(close_uefn().await)
}

async fn restart_tool(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let island = island_arg(&api, &arg_str(args, "project")).await?;
    if let Some(refused) = through_gateway(&api, who, "ducky_restart_uefn", &arg_str(args, "reason")).await? {
        return Ok(refused);
    }
    restart_uefn_project(&api, island, arg_f64(args, "timeout", 180.0)).await
}

async fn wait_tool(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let mut root = arg_str(args, "project").trim().to_string();
    if !root.is_empty() && !Path::new(&root).exists() {
        root = resolve_root_arg(&api, &root).await?;
    }
    Ok(wait_uefn_ready(&api, arg_f64(args, "timeout", 180.0), Some(root.as_str()).filter(|r| !r.is_empty())).await)
}

// ------------------------------------------------------------------ the private version popup

/// `island_code_in`: `1234-5678-9012`, with its `?v=N` when there is one.
pub fn island_code_in(said: &str) -> String {
    let chars: Vec<char> = said.chars().collect();
    let digits = |at: usize, n: usize| at + n <= chars.len() && chars[at..at + n].iter().all(char::is_ascii_digit);
    for start in 0..chars.len() {
        if digits(start, 4) && chars.get(start + 4) == Some(&'-') && digits(start + 5, 4) && chars.get(start + 9) == Some(&'-') && digits(start + 10, 4) {
            let mut end = start + 14;
            if chars.get(end..end + 3).is_some_and(|v| v == ['?', 'v', '=']) {
                let more = chars[end + 3..].iter().take_while(|c| c.is_ascii_digit()).count();
                if more > 0 {
                    end += 3 + more;
                }
            }
            return chars[start..end].iter().collect();
        }
    }
    String::new()
}

fn same_size(rect: &Value, cached: &Value) -> bool {
    let n = |v: &Value| v.as_f64().unwrap_or(0.0) as i64;
    (n(&rect["width"]) - n(&cached["w"])).abs() <= 8 && (n(&rect["height"]) - n(&cached["h"])).abs() <= 8
}

fn pair(raw: &Value) -> Option<(f64, f64)> {
    let items = raw.as_array().filter(|a| a.len() == 2)?;
    Some((items[0].as_f64()?, items[1].as_f64()?))
}

/// `_pick_copy` / `_pick_done`: the spot passed, else the cached one for a dialog of the
/// same size.
pub fn pick(rect: &Value, cached: &Value, key: &str, given: Option<(f64, f64)>) -> Option<(f64, f64)> {
    given.or_else(|| if same_size(rect, cached) { pair(&cached[key]) } else { None })
}

/// Another tool's answer as JSON, and its picture parts.
async fn call_tool(name: &str, args: Value) -> (Value, Vec<Value>) {
    let Some(called) = crate::tools::run(name, &args, &json!({})) else {
        return (json!({"ok": false, "error": format!("Ducky has no tool named {name} on this system.")}), Vec::new());
    };
    let out = called.await;
    let parts = out["content"].as_array().cloned().unwrap_or_default();
    let said = parts.iter().find_map(|p| p["text"].as_str()).unwrap_or_default();
    let data = serde_json::from_str(said).unwrap_or_else(|_| json!({"ok": out["isError"] != true, "text": said}));
    (data, parts.into_iter().filter(|p| p["type"] == "image").collect())
}

async fn publish_private_version(args: Value) -> Value {
    let given = |x: &str, y: &str| {
        let (nx, ny) = (arg_f64(&args, x, -1.0), arg_f64(&args, y, -1.0));
        (nx >= 0.0 && ny >= 0.0).then_some((nx, ny))
    };
    let (copy, done) = (given("copy_nx", "copy_ny"), given("done_nx", "done_ny"));
    let (out, pictures) = publish(arg_f64(&args, "timeout", 180.0), copy, done).await;
    let mut content = vec![json!({"type": "text", "text": tool_json(&out, arg_bool(&args, "pretty"))})];
    content.extend(pictures);
    json!({"content": content, "isError": false})
}

/// `publish_private_version`: wait for the popup, capture it, press Copy (and OK) when
/// its spots are known, and keep the code on the clipboard.
async fn publish(timeout: f64, copy: Option<(f64, f64)>, done: Option<(f64, f64)>) -> (Value, Vec<Value>) {
    let (found, _) = call_tool("uefn_wait_window", json!({"title_regex": SUCCESS_TITLE, "timeout": timeout})).await;
    if found["ok"] != true {
        return (found, Vec::new());
    }
    let hwnd = found["hwnd"].clone();
    let (shot, pictures) = call_tool("uefn_window_capture", json!({"hwnd": hwnd})).await;
    let rect = if truthy(&found["rect"]) { found["rect"].clone() } else { Some(shot["rect"].clone()).filter(truthy).unwrap_or(json!({})) };
    let mut out = json!({
        "ok": true, "hwnd": hwnd, "title": Some(&found["title"]).filter(|t| truthy(t)).map(pystr).unwrap_or_default(), "rect": rect,
        "path": Some(&shot["path"]).filter(|p| truthy(p)).map(pystr).unwrap_or_default(),
        "media_url": Some(&shot["media_url"]).filter(|p| truthy(p)).map(pystr).unwrap_or_default(), "code": "", "clicked_copy": false,
    });
    if shot["ok"] == false {
        out["capture_error"] = Some(shot["error"].clone()).filter(truthy).unwrap_or_else(|| json!("capture failed"));
    }
    let rect = if out["rect"].is_object() { out["rect"].clone() } else { json!({}) };
    let cache = crate::app_data_dir().join(CLICK_CACHE);
    let cached: Value = tokio::fs::read_to_string(&cache).await.ok().and_then(|raw| serde_json::from_str(&raw).ok()).filter(Value::is_object).unwrap_or(json!({}));
    let Some((nx, ny)) = pick(&rect, &cached, "copy", copy) else {
        out["text"] = json!("Private version popup is up. No cached Copy position yet.");
        return (out, pictures);
    };
    super::os::set_clipboard_text("");
    call_tool("uefn_window_click", json!({"hwnd": hwnd, "nx": nx, "ny": ny})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (clip, _) = call_tool("clipboard_get_text", json!({})).await;
    let code = island_code_in(clip["text"].as_str().unwrap_or_default());
    if code.is_empty() {
        out["text"] = json!("Clicked Copy but the clipboard had no island code.");
        return (out, pictures);
    }
    super::os::set_clipboard_text(&code);
    let ok = pick(&rect, &cached, "done", done);
    if let Some((x, y)) = ok {
        call_tool("uefn_window_click", json!({"hwnd": hwnd, "nx": x, "ny": y})).await;
    }
    if let Some((x, y)) = copy {
        let n = |v: &Value| v.as_f64().unwrap_or(0.0) as i64;
        let mut row = json!({"w": n(&rect["width"]), "h": n(&rect["height"]), "copy": [x, y]});
        if let Some((dx, dy)) = ok {
            row["done"] = json!([dx, dy]);
        }
        let _ = tokio::fs::write(&cache, row.to_string()).await;
    }
    out["code"] = json!(code);
    out["clicked_copy"] = json!(true);
    out["text"] = json!(format!("Private version code: {code}"));
    (out, pictures)
}

/// Parity probe (`POST /__rs/editor_tools/{what}`): the launcher's own parsers.
pub fn probe(what: &str, body: &Value) -> Value {
    let raw = body["raw"].as_str().unwrap_or_default();
    match what {
        "item" => studio_from_item(raw).map_or(Value::Null, |(exe, extra)| json!([exe, extra])),
        "dat" => json!(roots_from_launcher_dat(raw)),
        "words" => json!(split_words(raw)),
        "code" => json!(island_code_in(raw)),
        "mount" => json!(mount_name(raw)),
        "identity" => json!(is_identity(raw, body["name"].as_str().unwrap_or_default())),
        "uefnproject" => match uefnproject_path(raw) {
            Ok(path) => json!(path.to_string_lossy()),
            Err(error) => json!({"error": error}),
        },
        "editor_launch" => match editor_launch_in(Path::new(body["programdata"].as_str().unwrap_or_default()), Path::new(body["programfiles"].as_str().unwrap_or_default())) {
            Ok((exe, extra)) => json!([exe, extra]),
            Err(error) => json!({"error": error}),
        },
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn island_codes_and_words_read_as_python_reads_them() {
        assert_eq!(island_code_in("code 1234-5678-9012?v=3 ok"), "1234-5678-9012?v=3");
        assert_eq!(island_code_in("x1234-5678-9012?v="), "1234-5678-9012");
        assert_eq!(island_code_in("12-34"), "");
        assert_eq!(split_words(r#"-a "b c" d"#), ["-a", r#""b c""#, "d"]);
    }

    #[test]
    fn a_cached_spot_needs_a_dialog_of_the_same_size() {
        let cached = json!({"w": 400, "h": 200, "copy": [0.5, 0.6]});
        assert_eq!(pick(&json!({"width": 405, "height": 196}), &cached, "copy", None), Some((0.5, 0.6)));
        assert_eq!(pick(&json!({"width": 420, "height": 200}), &cached, "copy", None), None);
        assert_eq!(pick(&json!({}), &cached, "copy", Some((0.1, 0.2))), Some((0.1, 0.2)));
    }

    #[test]
    fn the_launch_line_names_the_island() {
        let argv = launch_argv("C:/F/x.exe", Some(Path::new("C:/I/I.uefnproject")), &["-a".into(), " ".into()]);
        assert_eq!(argv, ["C:/F/x.exe", "-a", "-ValkyrieProject=C:/I/I.uefnproject"]);
    }

    #[test]
    fn a_linux_launch_starts_the_editor_in_its_prefix_on_the_island() {
        let home = std::env::temp_dir().join(format!("editor-proton-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        // No Heroic or Steam prefix: the answer says what to install.
        std::fs::create_dir_all(&home).unwrap();
        let missing = proton_launch(&home, "/nowhere").unwrap_err();
        assert!(missing.starts_with("Unreal Editor for Fortnite not found in a Heroic or Steam/Proton prefix."), "{missing}");

        // Heroic's Flatpak folder: under `home` whatever `XDG_CONFIG_HOME` the runner sets.
        let heroic = home.join(".var/app/com.heroicgameslauncher.hgl/config/heroic");
        let install = home.join("Games").join("Fortnite");
        let editor = install.join("Engine").join("Binaries").join("Win64").join("UnrealEditorFortnite.exe");
        std::fs::create_dir_all(editor.parent().unwrap()).unwrap();
        std::fs::write(&editor, "").unwrap();
        std::fs::create_dir_all(heroic.join("legendaryConfig/legendary")).unwrap();
        std::fs::write(heroic.join("legendaryConfig/legendary/installed.json"), json!({"Fortnite": {"install_path": install.to_string_lossy()}}).to_string()).unwrap();
        std::fs::write(heroic.join("config.json"), json!({"defaultSettings": {"wineVersion": {"bin": "/w/wine", "type": "wine"}, "winePrefix": "/w/pfx"}}).to_string()).unwrap();
        let island = home.join("Isle");
        std::fs::create_dir_all(&island).unwrap();
        std::fs::write(island.join("Isle.uefnproject"), "{}").unwrap();

        let (command, env, cwd, answer) = proton_launch(&home, &island.to_string_lossy()).unwrap();
        let project = island.join("Isle.uefnproject");
        let pre = proton::find_prefix(&home).unwrap();
        assert_eq!(command, proton::launch_command(&pre, Some(&project)).0, "the old app's line for this island");
        assert_eq!((command.len(), command[0].as_str()), (3, "/w/wine"));
        assert!(command[2].starts_with("-ValkyrieProject=Z:") && command[2].ends_with("Isle.uefnproject"), "{command:?}");
        assert_eq!(env, [("WINEPREFIX".to_string(), "/w/pfx".to_string())]);
        assert_eq!(cwd, editor.parent().unwrap());
        assert_eq!((answer["ok"].clone(), answer["prefix"].clone(), answer["path"].clone()), (json!(true), json!("/w/pfx"), json!(project.to_string_lossy())));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn linux_launch_and_close_go_through_the_prefix_not_a_refusal() {
        let src = include_str!("editor_tools.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(!code.contains("not in this build yet"), "the old refusal is gone");
        let launch = &code[code.find("pub async fn launch_uefn_project(").unwrap()..];
        let launch = &launch[..launch.find("\n}\n").unwrap()];
        assert!(launch.contains("proton_launch(&proton::home(), &root)") && launch.contains("start_in_prefix("), "{launch}");
        let kill = &code[code.find("fn kill() -> bool {").unwrap()..];
        assert!(kill[..kill.find("\n}\n").unwrap()].contains("return kill_in_prefix();"));
        let running = &code[code.find("pub fn uefn_running() -> bool {").unwrap()..];
        assert!(running[..running.find("\n}\n").unwrap()].contains("proton::uefn_pids("));
    }

    /// launch/close/launch_project/restart all start with this: only a Mac points at the PC.
    #[test]
    fn only_a_mac_sends_uefn_to_the_pc() {
        let away = uefn_on_pc();
        if cfg!(target_os = "macos") {
            assert_eq!(away.unwrap()["error"], json!(UEFN_ON_PC));
        } else {
            assert!(away.is_none(), "{away:?}");
        }
    }
}
